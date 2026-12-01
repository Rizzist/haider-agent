//! Loss-aware presentation of Rust diagnostics and libtest failures.
//! For process captures, the complete secret-redacted output remains pageable through `task_output`.

use crate::provider_request_text_projection_bytes;
use crate::test_summary::parse_cargo;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

const WARNING_LOCATION_CAP: usize = 10;
const FAILURE_BODY_BYTES: usize = 4096;
const TEST_CARGO_CONTEXT_BYTES: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Error,
    Warning,
}

struct Diagnostic {
    level: Level,
    text: String,
}

fn headline(line: &str, source_location_follows: bool) -> Option<Level> {
    let line = line.trim();
    let cargo_error = [
        "error: could not compile",
        "error: aborting due to ",
        "error: test failed, to rerun pass",
        "error: doctest failed, to rerun pass",
    ]
    .iter()
    .any(|prefix| line.starts_with(*prefix))
        || cargo_targets_failed(line);
    let cargo_warning = line == "warning: build failed, waiting for other jobs to finish..."
        || cargo_warning_summary(line);
    if line.starts_with("error[")
        || (line.starts_with("error:") && (source_location_follows || !cargo_error))
    {
        Some(Level::Error)
    } else if line.starts_with("warning[")
        || (line.starts_with("warning:") && (source_location_follows || !cargo_warning))
    {
        Some(Level::Warning)
    } else {
        None
    }
}

fn diagnostic_spans(lines: &[&str]) -> Vec<bool> {
    let mut spans = vec![false; lines.len()];
    let mut span = false;
    for (index, line) in lines.iter().enumerate().rev() {
        spans[index] = span;
        let trimmed = line.trim_start();
        if trimmed.starts_with("-->") || trimmed.starts_with(":::") {
            span = true;
        } else if !line.trim().is_empty() && !line.starts_with(char::is_whitespace) {
            span = false;
        }
    }
    spans
}

/// Cargo's aggregate target failure is a test verdict, not a rustc error.
fn cargo_targets_failed(line: &str) -> bool {
    line.trim().strip_prefix("error: ").is_some_and(|rest| {
        let mut words = rest.split_whitespace();
        words.next().is_some_and(|count| {
            !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
        }) && matches!(words.next(), Some("targets" | "target"))
            && words.next() == Some("failed:")
            && words.next().is_none()
    })
}

/// Even when a body cannot fit, retain the repair identity that the old
/// reducer exposed: headline, primary span and primary caret label.
fn diagnostic_index(block: &str) -> String {
    let mut lines = block.lines();
    let mut index = vec![lines.next().unwrap_or_default()];
    if let Some(location) = block
        .lines()
        .find(|line| line.trim_start().starts_with("-->"))
    {
        index.push(location);
    }
    if let Some(label) = block
        .lines()
        .find(|line| line.contains('|') && line.contains('^'))
    {
        index.push(label);
    }
    index.join("\n")
}

fn shortened_diagnostic(block: &str, budget: usize) -> String {
    let mut remaining = budget
        .saturating_sub(provider_request_text_projection_bytes(&diagnostic_index(block)) + 100);
    let mut lines = Vec::new();
    for (number, line) in block.lines().enumerate() {
        let required = number == 0
            || ["-->", ":::"]
                .iter()
                .any(|prefix| line.trim_start().starts_with(*prefix))
            || (line.contains('|') && line.contains('^'));
        let cost = provider_request_text_projection_bytes(line) + 2;
        if required || cost <= remaining {
            lines.push(line.to_owned());
            if !required {
                remaining = remaining.saturating_sub(cost);
            }
        } else if remaining >= 256 {
            let preview = failure_line_excerpt(line, remaining.min(2048))
                .replace("failure body shortened", "diagnostic line shortened");
            remaining =
                remaining.saturating_sub(provider_request_text_projection_bytes(&preview) + 2);
            lines.push(preview);
        }
    }
    lines.push("[... diagnostic block shortened; complete block in capture ...]".to_owned());
    lines.join("\n")
}

// Costs include the escaped newline separator; the surrounding JSON quotes
// are accounted for once. Each block is measured once, not on every shrink.
fn joined_cost(text: &str) -> usize {
    // Use the same encoder as the provider projection, without allocating a
    // temporary encoded buffer for every body and identity.
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, text).map_or(usize::MAX, |()| counter.0)
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) const PAGE_HINT: &str =
    "call list_tools({\"filter\":\"task_output\"}) first, then task_output for the capture";

fn omitted_line(count: usize) -> String {
    format!("{count} more omitted; page with task_output")
}

struct BlockSelection {
    views: Vec<Option<String>>,
    complete: usize,
    shortened: usize,
    indexed: usize,
    omitted: usize,
    remaining: usize,
}

/// Whole bodies take priority over the compact identity index. The second
/// pass keeps a prefix of the remaining identities, never a partial identity.
/// Oversized individual bodies may be excerpted when their identity fits.
fn select_blocks(bodies: &[String], budget: usize, shorten_giant: bool) -> BlockSelection {
    let costs: Vec<_> = bodies.iter().map(|body| joined_cost(body)).collect();
    let mut selection = BlockSelection {
        views: vec![None; bodies.len()],
        complete: 0,
        shortened: 0,
        indexed: 0,
        omitted: 0,
        remaining: budget,
    };
    for (n, body) in bodies.iter().enumerate() {
        if costs[n] <= selection.remaining {
            selection.remaining -= costs[n];
            selection.views[n] = Some(body.clone());
            selection.complete += 1;
        }
    }
    let mut index_full = false;
    for (n, body) in bodies.iter().enumerate() {
        if selection.views[n].is_some() {
            continue;
        }
        if index_full {
            selection.omitted += 1;
            continue;
        }
        let index = diagnostic_index(body);
        let cost = joined_cost(&index);
        if cost > selection.remaining {
            index_full = true;
            selection.omitted += 1;
            continue;
        }
        let shortened = if shorten_giant && costs[n] > budget {
            shortened_diagnostic(body, selection.remaining.min(8192))
        } else {
            index.clone()
        };
        let shortened_cost = joined_cost(&shortened);
        if shortened != index && shortened_cost <= selection.remaining {
            selection.remaining -= shortened_cost;
            selection.views[n] = Some(shortened);
            selection.shortened += 1;
        } else {
            selection.remaining -= cost;
            selection.views[n] = Some(index);
            selection.indexed += 1;
        }
    }
    selection
}

// This is only a last resort for tiny caller budgets or enormous control
// headers. Normal selection has already reserved the header and paging lines.
fn bound_view(text: String, budget: usize) -> String {
    if provider_request_text_projection_bytes(&text) <= budget {
        return text;
    }
    // Intermediate selections keep whole source rows or a known line excerpt.
    // The outer presenter owns the one disclosure against the original source.
    let hint = if provider_request_text_projection_bytes(PAGE_HINT) + 2 <= budget {
        PAGE_HINT
    } else if provider_request_text_projection_bytes("task_output") <= budget {
        "task_output"
    } else {
        return String::new();
    };
    let note = "[... context shortened; page with task_output ...]";
    let prefix = if text.starts_with("cargo test:") {
        "cargo test: bounded failure details\n"
    } else {
        ""
    };
    let mut parts = vec![
        prefix.trim_end().to_owned(),
        note.to_owned(),
        hint.to_owned(),
    ];
    parts.retain(|part| !part.is_empty());
    let reserve = provider_request_text_projection_bytes(&parts.join("\n"));
    if reserve > budget {
        return hint.to_owned();
    }
    let rows = text.lines().collect::<Vec<_>>();
    let mut available = budget - reserve;
    let mut selected = vec![None; rows.len()];
    for priority in [true, false] {
        for (n, line) in rows.iter().enumerate() {
            if !prefix.is_empty() && n == 0 {
                continue;
            }
            let required = line.starts_with("test ") && line.ends_with(" ... FAILED")
                || line.contains("panicked at ")
                || line.trim_start().starts_with("-->");
            if required != priority {
                continue;
            }
            let cost = provider_request_text_projection_bytes(line);
            if cost <= available {
                selected[n] = Some((*line).to_owned());
                available -= cost;
            } else if available >= 128
                && !line.contains(" [... failure body shortened ...] ")
                && !line.contains(" [... diagnostic line shortened ...] ")
            {
                let excerpt = failure_line_excerpt(line, available);
                let cost = provider_request_text_projection_bytes(&excerpt);
                if cost <= available {
                    selected[n] = Some(excerpt);
                    available -= cost;
                }
            }
        }
    }
    let mut result = Vec::new();
    if !prefix.is_empty() {
        result.push(prefix.trim_end().to_owned());
    }
    result.extend(selected.into_iter().flatten());
    result.push(note.to_owned());
    result.push(hint.to_owned());
    result.join("\n")
}

fn cargo_warning_summary(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("warning: `")
        && line.contains(" generated ")
        && reported_count(line, "warnings").is_some()
}

pub(crate) fn progress(line: &str) -> bool {
    let line = line.trim();
    [
        "Compiling ",
        "Checking ",
        "Fresh ",
        "Running ",
        "Finished ",
        "Downloading ",
        "Downloaded ",
        "Updating ",
        "Locking ",
        "Blocking waiting for file lock",
    ]
    .iter()
    .any(|prefix| line.starts_with(*prefix))
        || line == "warning: build failed, waiting for other jobs to finish..."
}

fn trailer(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("Some errors have detailed explanations:")
        || line.starts_with("For more information about this error, try")
        || line.starts_with("For more information about an error, try")
}

fn boilerplate(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(
        "= help: for further information visit https://rust-lang.github.io/rust-clippy/",
    ) || (line.starts_with("= note: `-D ") && line.contains("implied by `-D warnings`"))
        || line.starts_with("= help: to override `-D warnings` add `#[allow(")
}

fn finish_block(block: &mut Vec<&str>, blocks: &mut Vec<Diagnostic>, level: Option<Level>) {
    let Some(level) = level else { return };
    while block.last().is_some_and(|line| line.trim().is_empty()) {
        block.pop();
    }
    if !block.is_empty() {
        blocks.push(Diagnostic {
            level,
            text: block.join("\n"),
        });
    }
    block.clear();
}

fn reported_count(line: &str, suffix: &str) -> Option<usize> {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|words| {
            let word = words[1].trim_end_matches([';', ',', '.'].as_slice());
            (word == suffix || (suffix == "warnings" && word == "warning"))
                .then(|| words[0].parse::<usize>().ok())
                .flatten()
        })
}

fn add_count(total: &mut usize, overflow: &mut bool, count: usize) {
    if let Some(sum) = total.checked_add(count) {
        *total = sum;
    } else {
        *overflow = true;
    }
}

fn warning_location(block: &str) -> String {
    let headline = block
        .lines()
        .next()
        .unwrap_or("warning: unknown")
        .trim_start();
    let location = block
        .lines()
        .find(|line| line.trim_start().starts_with("-->"));
    location.map_or_else(
        || headline.to_owned(),
        |line| format!("{headline} {}", line.trim_start()),
    )
}

/// Matches the process adapter's content route for Rust compiler output.
pub(crate) fn has_compiler_output(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.contains("error[")
        || lower.contains("could not compile")
        || (lower.contains("error:") && input.contains(" --> "))
        || (lower.contains("warning:") && input.contains(".rs:") && input.contains(" --> "))
}

/// Returns `None` when no Rust diagnostic was parsed, so content detection can
/// fall back to the previous generic or non-Rust route without losing output.
// Retained as the reducer hook shared with the dependent Rust diagnostic lanes.
// Shell presentation selects source text without generating these summaries.
#[allow(dead_code)]
pub(crate) fn reduce_compiler(input: &str, budget: usize) -> Option<String> {
    let mut blocks = Vec::new();
    let mut block = Vec::new();
    let mut level = None;
    let mut summaries = Vec::new();
    let mut reported_errors = 0;
    let mut reported_warnings = 0;
    let mut generated_warnings = 0;
    let mut errors_overflow = false;
    let mut warnings_overflow = false;
    let mut generated_overflow = false;
    let mut reported_error_lines = 0;
    let mut cargo_failed = false;
    let mut last_was_blank = false;
    let lines: Vec<_> = input.split('\n').collect();
    let spans = diagnostic_spans(&lines);
    let mut awaiting_span = false;
    for (index, line) in lines.iter().copied().enumerate() {
        let trimmed = line.trim_start();
        if awaiting_span {
            // Rustc indents every continuation before the source span. A
            // message may itself contain diagnostic or Cargo-control text.
            block.push(line);
            awaiting_span = !trimmed.starts_with("-->") && !trimmed.starts_with(":::");
            last_was_blank = line.trim().is_empty();
            continue;
        }
        // Multiline rustc messages can put indented continuation lines before
        // the span, including messages shaped exactly like Cargo totals.
        let source_location_follows = spans[index];
        if let Some(next) = headline(line, source_location_follows) {
            finish_block(&mut block, &mut blocks, level);
            level = Some(next);
            awaiting_span = source_location_follows;
            block.push(line);
            last_was_blank = false;
            continue;
        }
        if trimmed.starts_with("error: could not compile")
            || trimmed.starts_with("error: aborting due to ")
        {
            finish_block(&mut block, &mut blocks, level);
            level = None;
            cargo_failed = true;
            summaries.push(line.to_owned());
            if let Some(n) = reported_count(line, "previous") {
                add_count(&mut reported_errors, &mut errors_overflow, n);
                reported_error_lines += 1;
            }
            if let Some(n) = reported_count(line, "warnings") {
                add_count(&mut reported_warnings, &mut warnings_overflow, n);
            }
            continue;
        }
        if cargo_warning_summary(trimmed) {
            finish_block(&mut block, &mut blocks, level);
            level = None;
            summaries.push(line.to_owned());
            add_count(
                &mut generated_warnings,
                &mut generated_overflow,
                reported_count(line, "warnings").unwrap_or(0),
            );
            continue;
        }
        if progress(line) || trailer(line) {
            finish_block(&mut block, &mut blocks, level);
            level = None;
            continue;
        }
        if level.is_some() {
            // A blank line can occur within a suggestion. End only when the
            // following text is clearly outside rustc's indented block.
            if last_was_blank
                && !line.is_empty()
                && !line.chars().next().is_some_and(char::is_whitespace)
                && !matches!(trimmed.chars().next(), Some('|' | '=' | '+' | '-'))
                && !trimmed
                    .split_once(char::is_whitespace)
                    .is_some_and(|(number, rest)| {
                        !number.is_empty()
                            && number.bytes().all(|byte| byte.is_ascii_digit())
                            && rest.trim_start().starts_with(['|', '+', '-', '~'])
                    })
                && !["help:", "note:", "-->", ":::"]
                    .iter()
                    .any(|prefix| trimmed.starts_with(*prefix))
            {
                finish_block(&mut block, &mut blocks, level);
                level = None;
            } else {
                block.push(line);
            }
        }
        // Cargo can report a failed rustc process without an ordinary rustc
        // diagnostic (for example, a signal or linker exit). Its `Caused by:`
        // lines are the only explanation and must survive progress removal.
        if level.is_none() && !trimmed.is_empty() {
            summaries.push(line.to_owned());
        }
        last_was_blank = line.trim().is_empty();
    }
    finish_block(&mut block, &mut blocks, level);
    if reported_warnings == 0 {
        reported_warnings = generated_warnings;
        warnings_overflow |= generated_overflow;
    }
    // A capture can end with cargo's own total after the diagnostics were
    // truncated upstream. Keep that reported count instead of silently
    // degrading to a generic tail or claiming that zero errors occurred.
    if blocks.is_empty() && !cargo_failed && generated_warnings == 0 {
        return None;
    }
    let parsed_errors = blocks.iter().filter(|b| b.level == Level::Error).count();
    let parsed_warnings = blocks.len() - parsed_errors;
    let mut seen = HashSet::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut duplicates = 0;
    let mut seen_boilerplate: HashMap<String, HashSet<String>> = HashMap::new();
    for block in blocks {
        if !seen.insert(block.text.clone()) {
            duplicates += 1;
        } else {
            // Dedupe on the original whole block, before selectively removing
            // repeated Clippy policy boilerplate from the display. Ordinary
            // diagnostics need neither a policy table entry nor another copy.
            let text = if block.text.lines().any(boilerplate) {
                let lint = block
                    .text
                    .lines()
                    .find_map(|line| {
                        line.split_once("https://rust-lang.github.io/rust-clippy/")
                            .map(|(_, lint)| lint.to_owned())
                    })
                    .unwrap_or_else(|| block.text.lines().next().unwrap_or_default().to_owned());
                // Store the lint key once: cloning and hashing a huge headline
                // for every policy line would multiply their lengths.
                let policies = seen_boilerplate.entry(lint).or_default();
                block
                    .text
                    .split('\n')
                    .filter(|line| {
                        !boilerplate(line) || policies.insert(line.trim_start().to_owned())
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                block.text
            };
            if block.level == Level::Error {
                errors.push(text);
            } else {
                warnings.push(text);
            }
        }
    }
    let error_noun = if parsed_errors == 1 {
        "error"
    } else {
        "errors"
    };
    let warning_noun = if parsed_warnings == 1 {
        "warning"
    } else {
        "warnings"
    };
    let error_count = if errors_overflow {
        format!("parsed {parsed_errors} {error_noun}; rustc total unknown (count overflow)")
    } else if cargo_failed && reported_error_lines == 0 {
        format!("parsed {parsed_errors} {error_noun}; cargo total unknown")
    } else if reported_error_lines > 0 && reported_errors != parsed_errors {
        let reported_noun = if reported_errors == 1 {
            "error"
        } else {
            "errors"
        };
        format!(
            "parsed {parsed_errors} {error_noun}; rustc reported {reported_errors} {reported_noun}"
        )
    } else if reported_error_lines == 0 && parsed_errors > 0 {
        format!("{parsed_errors} {error_noun} (parsed; rustc total unknown)")
    } else {
        format!("{parsed_errors} {error_noun}")
    };
    let warning_count = if warnings_overflow {
        format!("parsed {parsed_warnings} {warning_noun}; rustc total unknown (count overflow)")
    } else if reported_warnings > 0 && reported_warnings != parsed_warnings {
        let reported_noun = if reported_warnings == 1 {
            "warning"
        } else {
            "warnings"
        };
        format!(
            "parsed {parsed_warnings} {warning_noun}; rustc reported {reported_warnings} {reported_noun}"
        )
    } else if reported_warnings == 0 && parsed_warnings > 0 {
        format!("{parsed_warnings} {warning_noun} (parsed; rustc total unknown)")
    } else {
        format!("{parsed_warnings} {warning_noun}")
    };
    let warning_views = if parsed_errors > 0 {
        warnings
            .iter()
            .take(WARNING_LOCATION_CAP)
            .map(|text| warning_location(text))
            .collect::<Vec<_>>()
    } else {
        warnings
    };
    // Reserve small control text before selecting bodies; pathological control
    // output is capped too. No mandatory index can raise this ceiling.
    let controls = summaries.join("\n");
    let controls_budget = budget / 4;
    let controls = if joined_cost(&controls) <= controls_budget {
        controls
    } else {
        bound_view(controls, controls_budget)
    };
    let suffix = format!(
        "{}\n{PAGE_HINT}",
        omitted_line(errors.len() + warning_views.len())
    );
    let mut header = format!(
        "rust: {error_count}, {warning_count}; shown {parsed_errors} of {parsed_errors} errors, {parsed_warnings} of {parsed_warnings} warnings"
    );
    if parsed_errors > 0 && parsed_warnings > 0 {
        header.push_str(&format!(" (warning cap {WARNING_LOCATION_CAP}: {parsed_warnings} listed by location, {parsed_warnings} counted)"));
    }
    if !errors.is_empty() {
        header.push_str(&format!("; {} blocks shortened; {} error bodies omitted (headline/location index retained for {})", errors.len(), errors.len(), errors.len()));
    }
    if !warning_views.is_empty() {
        header.push_str(&format!(
            "; {parsed_warnings} warning blocks shortened; {parsed_warnings} warning bodies omitted"
        ));
    }
    if duplicates > 0 {
        header.push_str(&format!(
            "; {duplicates} identical duplicate blocks removed"
        ));
    }
    // Covers the longer mixed errors/warnings success phrase as well as the
    // omission clauses. Do not reserve inapplicable warning/error clauses.
    header.push_str(" — all errors shown; warning locations shown");
    let mut available =
        budget.saturating_sub(joined_cost(&header) + joined_cost(&controls) + joined_cost(&suffix));
    let selected_errors = select_blocks(&errors, available, true);
    available = selected_errors.remaining;
    // Warnings follow errors. With errors present, retain at most ten warning
    // locations and count every other parsed warning in the header.
    let selected_warnings = select_blocks(&warning_views, available, parsed_errors == 0);
    let shown_errors = selected_errors.complete + selected_errors.shortened;
    let shown_warnings = selected_warnings.complete + selected_warnings.shortened;
    let mut summary = format!(
        "rust: {error_count}, {warning_count}; shown {shown_errors} of {parsed_errors} errors, {shown_warnings} of {parsed_warnings} warnings"
    );
    if parsed_errors > 0 && parsed_warnings > 0 {
        summary.push_str(&format!(" (warning cap {WARNING_LOCATION_CAP}: {shown_warnings} listed by location, {} counted)", parsed_warnings.saturating_sub(shown_warnings)));
    }
    if selected_errors.shortened > 0 || selected_errors.indexed > 0 || selected_errors.omitted > 0 {
        summary.push_str(&format!("; {} blocks shortened; {} error bodies omitted (headline/location index retained for {})", selected_errors.shortened, errors.len().saturating_sub(shown_errors), selected_errors.indexed));
    }
    if selected_warnings.shortened > 0
        || selected_warnings.indexed > 0
        || selected_warnings.omitted > 0
    {
        summary.push_str(&format!(
            "; {} warning blocks shortened; {} warning bodies omitted",
            selected_warnings.shortened,
            parsed_warnings.saturating_sub(shown_warnings)
        ));
    }
    if duplicates > 0 {
        summary.push_str(&format!(
            "; {duplicates} identical duplicate blocks removed"
        ));
    }
    if shown_errors == parsed_errors
        && shown_warnings == parsed_warnings
        && selected_errors.shortened == 0
        && selected_warnings.shortened == 0
        && duplicates == 0
        && !errors_overflow
        && !warnings_overflow
        && (!cargo_failed || reported_error_lines > 0)
        && (reported_error_lines == 0 || reported_errors == parsed_errors)
        && (reported_warnings == 0 || reported_warnings == parsed_warnings)
    {
        if parsed_errors > 0 && parsed_warnings > 0 {
            summary.push_str(" — all errors shown; warning locations shown");
        } else {
            summary.push_str(" — all shown");
        }
    }
    let omitted = selected_errors.omitted + selected_warnings.omitted;
    let mut lines = vec![summary];
    lines.extend(selected_errors.views.into_iter().flatten());
    lines.extend(selected_warnings.views.into_iter().flatten());
    if !controls.is_empty() {
        lines.push(controls);
    }
    if omitted > 0 {
        lines.push(omitted_line(omitted));
        lines.push(PAGE_HINT.to_owned());
    }
    Some(bound_view(lines.join("\n"), budget))
}

fn important_test_line(line: &str) -> bool {
    line.trim_start().starts_with("Running ")
        || line.trim_start().starts_with("Doc-tests ")
        || line.starts_with("Error:")
        || line.starts_with("Caused by:")
        || line.contains("panicked at ")
        || line.contains("test did not panic as expected")
        || line.contains("assertion failed")
        || line.contains("assertion `left")
        || ["left:", "right:"]
            .iter()
            .any(|prefix| line.trim_start().starts_with(*prefix))
        || line.contains("panic message:")
        || line.contains("expected substring:")
        || line.contains("panic did not contain expected string")
        || line.contains("has been running for over ")
        || line == "Couldn't compile the test."
}

// Diagnostic-shaped text inside a failure is still test output. Keep its
// continuation rows with the example without sending it to compiler accounting.
fn failure_diagnostic_line(line: &str, in_diagnostic: &mut bool) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || line.contains("panicked at ")
        || trimmed.starts_with("Error:")
        || line.contains("test did not panic as expected")
    {
        *in_diagnostic = false;
    }
    if headline(line, true).is_some()
        || trimmed.starts_with("-->")
        || trimmed.starts_with(":::")
        || trimmed.starts_with('|')
        || ["help:", "note:", "= help:", "= note:"]
            .iter()
            .any(|prefix| trimmed.starts_with(*prefix))
        || line.split_once('|').is_some_and(|(number, _)| {
            !number.trim().is_empty() && number.trim().bytes().all(|ch| ch.is_ascii_digit())
        })
    {
        *in_diagnostic = true;
    }
    *in_diagnostic
}

/// Bytes one character adds to the provider's JSON string projection.
fn json_char_cost(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    }
}

/// End of the longest prefix whose escaped projection fits `budget`.
fn escaped_prefix_end(line: &str, budget: usize) -> usize {
    let mut cost = 0;
    for (at, c) in line.char_indices() {
        cost += json_char_cost(c);
        if cost > budget {
            return at;
        }
    }
    line.len()
}

/// Start of the longest suffix (not before `floor`) whose escaped
/// projection fits `budget`.
fn escaped_suffix_start(line: &str, budget: usize, floor: usize) -> usize {
    let mut cost = 0;
    let mut start = line.len();
    for (at, c) in line[floor..].char_indices().rev() {
        cost += json_char_cost(c);
        if cost > budget {
            break;
        }
        start = floor + at;
    }
    start
}

fn failure_line_excerpt(line: &str, budget: usize) -> String {
    if provider_request_text_projection_bytes(line) <= budget {
        return line.to_owned();
    }
    // A single assertion value can itself exceed the preview. Keep its label
    // and both ends, disclosing the body omission rather than losing a name.
    // Both ends are measured as escaped, so quote- or control-dense values
    // cost the same visible budget as plain ones.
    let quarter = budget / 4;
    let head = escaped_prefix_end(line, quarter);
    let tail = escaped_suffix_start(line, quarter, head);
    format!(
        "{} [... failure body shortened ...] {}",
        &line[..head],
        &line[tail..]
    )
}

/// One assertion value (`left:`/`right:` plus its indented continuation
/// lines) is excerpted as a unit: a pretty-printed value is bounded like a
/// single long value, keeping its label, opening rows and closing rows.
fn value_block_excerpt(lines: &[&str], budget: usize) -> String {
    let whole = lines.join("\n");
    if lines.len() == 1 || joined_cost(&whole) <= budget {
        return failure_line_excerpt(&whole, budget);
    }
    let quarter = budget / 4;
    let first = failure_line_excerpt(lines[0], quarter);
    let mut used = joined_cost(&first);
    let mut head = vec![first];
    let mut next = 1;
    while next < lines.len() {
        let cost = joined_cost(lines[next]);
        if used + cost > quarter {
            break;
        }
        used += cost;
        head.push(lines[next].to_owned());
        next += 1;
    }
    let mut tail = Vec::new();
    let mut used = 0;
    let mut end = lines.len();
    while end > next {
        let cost = joined_cost(lines[end - 1]);
        if used + cost > quarter {
            break;
        }
        used += cost;
        end -= 1;
        tail.push(lines[end].to_owned());
    }
    if tail.is_empty() && end > next {
        end -= 1;
        tail.push(failure_line_excerpt(lines[end], quarter));
    }
    tail.reverse();
    let omitted = end - next;
    if omitted > 0 {
        head.push(format!(
            "    [... failure body shortened: {omitted} value lines omitted ...]"
        ));
    }
    head.extend(tail);
    head.join("\n")
}

/// Identity and repair context beyond it are budgeted separately: a failure
/// whose detail repeats required lines (many panics, a long `Caused by:`
/// chain, pretty-printed values) keeps its name and primary location and
/// discloses the rest, instead of crowding out every later identity.
const VALUE_BLOCK_BYTES: usize = 1536;
const INDEX_CONTEXT_BYTES: usize = 2048;

#[derive(Default)]
struct AssertionValueState {
    quoted: bool,
    raw_hashes: Option<usize>,
    awaiting_value: bool,
    containers: Vec<char>,
}

impl AssertionValueState {
    fn has_pending_value(&self) -> bool {
        self.awaiting_value || !self.containers.is_empty()
    }

    fn value_label<'a>(&self, line: &'a str) -> Option<&'a str> {
        if self.quoted || !self.containers.is_empty() {
            return None;
        }
        let trimmed = line.trim_start();
        trimmed
            .strip_prefix("left:")
            .or_else(|| trimmed.strip_prefix("right:"))
    }
}

/// Group only closed assertion values when formatting a bounded report.
/// Unfinished values keep their individual lines visible.
fn closed_value_lines(lines: &[&str]) -> (Vec<bool>, bool) {
    let mut state = AssertionValueState::default();
    let mut data = vec![false; lines.len()];
    let mut start = 0;
    for (n, line) in lines.iter().enumerate() {
        let pending = state.quoted || state.has_pending_value();
        if !pending {
            start = n;
        }
        data[n] = pending || state.value_label(line).is_some();
        assertion_value_state(line, &mut state);
    }
    // Custom Debug values can be empty. A label awaiting a value is not an
    // unclosed delimiter and cannot borrow a later owner's quoted name.
    let unclosed = state.quoted || !state.containers.is_empty();
    if unclosed {
        data[start..].fill(false);
    }
    (data, unclosed)
}

// Character Debug values may contain quotes or container delimiters. Consume
// the complete character before interpreting those bytes as value structure.
fn character_value_len(value: &str) -> Option<usize> {
    let value = value.strip_prefix('\'')?;
    let first = value.chars().next()?;
    let end = if first == '\\' {
        match value.as_bytes().get(1)? {
            b'u' => {
                let digits = value.strip_prefix("\\u{")?;
                let end = digits.find(|ch: char| !ch.is_ascii_hexdigit() && ch != '_')?;
                if end == 0 || digits.as_bytes().get(end) != Some(&b'}') {
                    return None;
                }
                end + 4
            }
            b'x' => {
                if !value
                    .as_bytes()
                    .get(2..4)?
                    .iter()
                    .all(u8::is_ascii_hexdigit)
                {
                    return None;
                }
                4
            }
            b'n' | b'r' | b't' | b'0' | b'\\' | b'\'' | b'"' => 2,
            _ => return None,
        }
    } else {
        first.len_utf8()
    };
    value.get(end..)?.starts_with('\'').then_some(end + 2)
}

fn raw_value_hashes(before_quote: &str) -> Option<usize> {
    let prefix = before_quote.trim_end_matches('#');
    let before_r = prefix.strip_suffix('r')?;
    let before_prefix = before_r.strip_suffix(['b', 'c']).unwrap_or(before_r);
    if before_prefix.ends_with(|ch: char| ch.is_alphanumeric() || ch == '_') {
        return None;
    }
    Some(before_quote.len() - prefix.len())
}

fn assertion_value_state(line: &str, state: &mut AssertionValueState) {
    let trimmed = line.trim_start();
    let label_value = state.value_label(line);
    let deferred_value = state.has_pending_value() && !trimmed.is_empty();
    if !trimmed.is_empty() {
        state.awaiting_value = false;
    }
    if state.quoted || label_value.is_some() || deferred_value {
        let mut escaped = false;
        let mut character_end = 0;
        for (n, ch) in line.char_indices() {
            if n < character_end {
                continue;
            }
            if !state.quoted {
                if ch == '\''
                    && let Some(len) = character_value_len(&line[n..])
                {
                    character_end = n + len;
                    escaped = false;
                    continue;
                }
                match ch {
                    '(' => state.containers.push(')'),
                    '[' => state.containers.push(']'),
                    '{' => state.containers.push('}'),
                    ')' | ']' | '}' => {
                        if state.containers.last() == Some(&ch) {
                            state.containers.pop();
                        } else {
                            state.containers.clear();
                        }
                    }
                    _ => {}
                }
            }
            if ch == '"' {
                if let Some(hashes) = state.raw_hashes {
                    // Raw values can contain lone quotes and backslashes.
                    // Only their matching quote/hash terminator closes them.
                    if line
                        .get(n + 1..n + 1 + hashes)
                        .is_some_and(|suffix| suffix.bytes().all(|ch| ch == b'#'))
                    {
                        state.quoted = false;
                        state.raw_hashes = None;
                    }
                } else if !escaped {
                    state.quoted = !state.quoted;
                    if state.quoted {
                        state.raw_hashes = raw_value_hashes(&line[..n]);
                    }
                }
            }
            escaped = ch == '\\' && !escaped;
        }
    }
    if label_value.is_some_and(|value| value.trim().is_empty()) {
        state.awaiting_value = true;
    }
}

struct FailureUnit {
    text: String,
    required: bool,
    important: bool,
    location: bool,
}

fn failure_units(detail: &str) -> Vec<FailureUnit> {
    fn push_value(value: &mut Vec<&str>, units: &mut Vec<FailureUnit>) {
        if !value.is_empty() {
            units.push(FailureUnit {
                text: value_block_excerpt(value, VALUE_BLOCK_BYTES),
                required: true,
                important: true,
                location: false,
            });
            value.clear();
        }
    }
    let mut units = Vec::new();
    let mut value = Vec::new();
    let mut in_cause = false;
    let mut in_panic_message = false;
    let mut quoted_value = AssertionValueState::default();
    let mut in_diagnostic = false;
    let lines: Vec<_> = detail.lines().collect();
    let (value_data, _) = closed_value_lines(&lines);
    for (n, line) in lines.iter().copied().enumerate() {
        if !value_data[n] {
            quoted_value = AssertionValueState::default();
        }
        let diagnostic = failure_diagnostic_line(line, &mut in_diagnostic);
        if line.trim().is_empty() {
            continue;
        }
        let trimmed = line.trim_start();
        let starts_value = quoted_value.value_label(line).is_some();
        in_cause = trimmed == "Caused by:" || (in_cause && line.starts_with(char::is_whitespace));
        let panic_message = in_panic_message;
        in_panic_message = line.contains("panicked at ");
        // An empty label or open container owns continuation value rows.
        let pending_value = quoted_value.has_pending_value();
        let was_quoted = quoted_value.quoted;
        assertion_value_state(line, &mut quoted_value);
        let opens_quote = !was_quoted && quoted_value.quoted;
        if was_quoted
            || opens_quote
            || starts_value
            || pending_value
            || (!value.is_empty() && line.starts_with(char::is_whitespace))
        {
            if starts_value && !was_quoted {
                push_value(&mut value, &mut units);
            }
            value.push(line);
            continue;
        }
        push_value(&mut value, &mut units);
        let location = line.contains("panicked at ")
            || line.contains("test did not panic as expected")
            || trimmed.starts_with("Error:");
        let required = location
            || panic_message
            || in_cause
            || line.contains("panic message:")
            || line.contains("expected substring:");
        units.push(FailureUnit {
            text: failure_line_excerpt(line, VALUE_BLOCK_BYTES),
            required,
            important: important_test_line(line) || diagnostic,
            location,
        });
    }
    push_value(&mut value, &mut units);
    units
}

fn omitted_repair_lines(count: usize) -> String {
    format!("[... {count} more repair lines for this failure; page with task_output ...]")
}

/// Identity lines plus the leading repair context that fits `cap`, with a
/// counted marker for the rest. Costs add exactly: each piece's quotes pay
/// for the escaped newline that joins it.
fn failure_index(identity: &[String], context: &[String], cap: usize) -> String {
    let mut lines = identity.to_vec();
    let costs: Vec<_> = context.iter().map(|unit| joined_cost(unit)).collect();
    if costs.iter().sum::<usize>() <= cap {
        lines.extend(context.iter().cloned());
        return lines.join("\n");
    }
    // The identity has already earned its space. If disclosure cannot fit
    // in the context allowance, the compact view's shared paging hint covers
    // it; never charge the marker to the identity's reserved bytes.
    let marker_cost = joined_cost(&omitted_repair_lines(context.len()));
    if marker_cost > cap {
        return lines.join("\n");
    }
    let mut available = cap - marker_cost;
    let mut omitted = 0;
    for (unit, cost) in context.iter().zip(costs) {
        if cost <= available {
            available -= cost;
            lines.push(unit.clone());
        } else {
            omitted += 1;
        }
    }
    lines.push(omitted_repair_lines(omitted));
    lines.join("\n")
}

/// One identity/location/value index per failure, without the three redundant
/// copies of each name in libtest. Whole-line body selection never lets the
/// generic cap cut a panic or assertion in half.
pub(crate) fn compact_failures(
    parsed: &crate::test_summary::ParsedTestOutput,
    prior: &[String],
    parsed_failed: usize,
    budget: usize,
) -> String {
    if budget < 1024 {
        let mut lines = vec!["cargo test: 0 failing names indexed".to_owned()];
        let mut used = 0;
        let mut shown = 0;
        for (index, failure) in parsed.failures.iter().enumerate() {
            let next_shown = index + 1;
            let header = format!("cargo test: {next_shown} failing names indexed");
            let remaining = parsed_failed.saturating_sub(next_shown);
            let reserve = joined_cost(&header)
                + joined_cost(PAGE_HINT)
                + if remaining > 0 {
                    joined_cost(&omitted_line(remaining))
                } else {
                    0
                };
            let available = budget.saturating_sub(used + reserve);
            let mut line = format!("test {} ... FAILED", failure.name);
            if joined_cost(&line) > available {
                break;
            }
            if let Some(location) = failure_units(&failure.detail)
                .into_iter()
                .find(|unit| unit.location)
            {
                let identity = format!("{line}\n{}", location.text);
                if joined_cost(&identity) <= available {
                    line = identity;
                }
            }
            let cost = joined_cost(&line);
            used += cost;
            shown = next_shown;
            lines[0] = header;
            lines.push(line);
        }
        if shown < parsed_failed {
            lines.push(omitted_line(parsed_failed - shown));
        }
        lines.push(PAGE_HINT.to_owned());
        return bound_view(lines.join("\n"), budget);
    }
    let mut seen = HashSet::new();
    let mut in_cause = false;
    let common = prior
        .iter()
        .filter(|line| {
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            in_cause
                || line.starts_with("test result:")
                || line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || line.starts_with("error: ")
                || line.contains("has been running for over ")
                || line.trim_start().starts_with('`')
        })
        .filter(|line| seen.insert((*line).clone()))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let common = bound_view(common, (budget / 4).min(4096));
    let mut bodies = Vec::new();
    let mut identities = Vec::new();
    let mut contexts = Vec::new();
    let mut priority_contexts = Vec::new();
    for (n, failure) in parsed.failures.iter().enumerate() {
        let mut body = Vec::new();
        let binary = parsed.failure_binaries.get(n).and_then(Option::as_ref);
        if let Some(binary) = binary {
            body.push(binary.clone());
        }
        body.push(format!("test {} ... FAILED", failure.name));
        let mut identity = body.clone();
        let mut context = Vec::new();
        let mut priority_context = Vec::new();
        let compiler_body = has_compiler_output(&failure.detail);
        let mut optional_available = FAILURE_BODY_BYTES;
        let mut required_available = FAILURE_BODY_BYTES;
        let mut body_omitted = 0;
        let mut optional_omitted = 0;
        let units = failure_units(&failure.detail);
        // The wave exposes the first report in this owner's verbatim block.
        let primary = units.iter().position(|unit| unit.location);
        if let Some(primary) = primary {
            identity.push(units[primary].text.clone());
            body.push(units[primary].text.clone());
        }
        // Reserve the wave report's leading message and values before optional text.
        let repair_start = primary.map_or(0, |n| n + 1);
        let mut required_selected = vec![false; units.len()];
        for n in (repair_start..units.len()).chain(0..repair_start) {
            let unit = &units[n];
            if Some(n) != primary && unit.required {
                priority_context.push(unit.text.clone());
                let cost = joined_cost(&unit.text);
                if cost <= required_available {
                    required_available -= cost;
                    required_selected[n] = true;
                }
            }
        }
        // Keep ordinary bodies in their original order after choosing which
        // required lines earned space. Small and ordinary controls stay stable.
        for (n, unit) in units.into_iter().enumerate() {
            if Some(n) == primary {
                continue;
            }
            let cost = joined_cost(&unit.text);
            if unit.required {
                context.push(unit.text.clone());
                if required_selected[n] {
                    body.push(unit.text);
                } else {
                    body_omitted += 1;
                }
            } else if cost <= optional_available && (!compiler_body || unit.important) {
                optional_available -= cost;
                body.push(unit.text);
            } else {
                optional_omitted += 1;
            }
        }
        if body_omitted > 0 {
            body.push(omitted_repair_lines(body_omitted));
        }
        if optional_omitted > 0 {
            body.push(format!("[... {optional_omitted} more failure output lines omitted; page with task_output ...]"));
        }
        bodies.push(body.join("\n"));
        identities.push(identity);
        contexts.push(context);
        priority_contexts.push(priority_context);
    }
    let header = prior.first().map_or("cargo test:", String::as_str);
    let header = header.split(" — ").next().unwrap_or(header);
    let max_header = format!(
        "{header} — {parsed_failed} failing names indexed; bodies shown for {parsed_failed} of {parsed_failed} (other bodies indexed or omitted; long assertion values excerpted)"
    );
    let reserve = joined_cost(&max_header)
        + joined_cost(&common)
        + joined_cost(&omitted_line(parsed_failed))
        + joined_cost(PAGE_HINT);
    let mut available = budget.saturating_sub(reserve);
    let mut views = vec![None; bodies.len()];
    let mut complete = 0;
    let costs: Vec<_> = bodies.iter().map(|body| joined_cost(body)).collect();
    // A short should_panic explanation must not depend on the residual
    // space after thousands of ordinary bodies. Both passes select whole
    // bodies within the same ceiling, before considering any identity index.
    for should_panic in [true, false] {
        for (n, body) in bodies.iter().enumerate() {
            if parsed.failures[n].name.ends_with(" - should panic") != should_panic {
                continue;
            }
            if !parsed.failures[n].detail.trim().is_empty() && costs[n] <= available {
                available -= costs[n];
                views[n] = Some(body.clone());
                complete += 1;
            }
        }
    }
    // Remaining failures keep a prefix of complete indexes (identity plus
    // repair context up to its per-failure cap). The first index may shrink
    // its context to the remaining budget, so a fitting identity is never
    // crowded out by its own context; the rest are counted, never partially
    // named.
    let mut omitted = 0;
    let mut index_full = false;
    let mut first_index = true;
    for (n, view) in views.iter_mut().enumerate() {
        if view.is_some() {
            continue;
        }
        let identity_cost = joined_cost(&identities[n].join("\n"));
        if !index_full && identity_cost <= available {
            let cap = if first_index {
                INDEX_CONTEXT_BYTES.min(available - identity_cost)
            } else {
                INDEX_CONTEXT_BYTES
            };
            // Keep source order when all repair context fits. Only trimmed
            // context needs to put the real panic's message ahead of printed text.
            let context = if contexts[n]
                .iter()
                .map(|unit| joined_cost(unit))
                .sum::<usize>()
                <= cap
            {
                &contexts[n]
            } else {
                &priority_contexts[n]
            };
            let context_cost = context.iter().map(|unit| joined_cost(unit)).sum::<usize>();
            if context_cost <= INDEX_CONTEXT_BYTES && context_cost > cap {
                index_full = true;
                omitted += 1;
                continue;
            }
            let index = failure_index(&identities[n], context, cap);
            let cost = joined_cost(&index);
            if cost <= available {
                available -= cost;
                *view = Some(index);
                first_index = false;
                continue;
            }
        }
        index_full = true;
        omitted += 1;
    }
    let indexed = views.iter().filter(|view| view.is_some()).count();
    let mut result = vec![format!(
        "{header} — {indexed} failing names indexed; bodies shown for {complete} of {} (other bodies indexed or omitted; long assertion values excerpted)",
        parsed.failures.len()
    )];
    result.extend(views.into_iter().flatten());
    if !common.is_empty() {
        result.push(common);
    }
    if omitted > 0 {
        result.push(omitted_line(omitted));
    }
    if omitted > 0 || complete < indexed {
        result.push(PAGE_HINT.to_owned());
    }
    bound_view(result.join("\n"), budget)
}

/// Cargo-level text in a test command is always verbatim, never a parsed
/// compiler diagnostic or total. Only the frozen wave attribution parse labels
/// report bodies; printed control banners cannot enable compiler parsing.
pub(crate) fn cargo_context_for_test_output(input: &str, budget: usize) -> Option<String> {
    let stripped = crate::shell::strip_ansi(input);
    let context = parse_cargo(&stripped).map_or_else(
        || stripped.clone(),
        |parsed| cargo_outside_test_reports(&stripped, &parsed),
    );
    verbatim_cargo_context(&context, budget.min(TEST_CARGO_CONTEXT_BYTES))
}

fn cargo_outside_test_reports(
    input: &str,
    parsed: &crate::test_summary::ParsedTestOutput,
) -> String {
    input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
        .filter_map(|((line, report), name)| {
            let test_framing = line.starts_with("test ")
                || line.starts_with("test result:")
                || line == "failures:"
                || line.starts_with("running ")
                    && (line.ends_with(" test") || line.ends_with(" tests"));
            (!report && !name && !test_framing).then_some(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn verbatim_cargo_context(input: &str, budget: usize) -> Option<String> {
    // A separate context ceiling keeps Cargo chatter from dominating a test
    // view. Excluded source lines are counted exactly and remain pageable.
    if input.trim().is_empty() {
        return None;
    }
    if joined_cost(input) <= budget {
        return Some(input.to_owned());
    }
    let lines: Vec<_> = input.lines().collect();
    if budget < 256 {
        return Some(bound_view(
            format!("{} Cargo lines omitted; task_output", lines.len()),
            budget,
        ));
    }
    let header = "Cargo output (verbatim):\n```text";
    let omission = |n| format!("{n} more Cargo output lines omitted; page with task_output");
    let reserve = joined_cost(header)
        + joined_cost("```")
        + joined_cost(PAGE_HINT)
        + joined_cost(&omission(lines.len()))
        + 8;
    let mut available = budget.saturating_sub(reserve);
    let mut selected = vec![false; lines.len()];
    // Prioritize repair text and indented context over ordinary Cargo
    // chatter. This selects whole verbatim lines; it never parses counts or
    // promotes a compiler-looking message into a diagnostic summary.
    let mut after_panic = false;
    let ranks: Vec<_> = lines
        .iter()
        .map(|line| {
            let trimmed = line.trim_start();
            let message = after_panic;
            after_panic = line.contains("panicked at ");
            let source_row = trimmed.split_once('|').is_some_and(|(number, _)| {
                !number.trim().is_empty() && number.trim().bytes().all(|byte| byte.is_ascii_digit())
            });
            if progress(line) {
                3
            } else if message
                || important_test_line(line)
                || source_row
                || [
                    "error:", "error[", "warning:", "warning[", "-->", ":::", "|", "help:", "note:",
                ]
                .iter()
                .any(|prefix| trimmed.starts_with(*prefix))
            {
                0
            } else if line.starts_with(char::is_whitespace) {
                1
            } else {
                2
            }
        })
        .collect();
    let costs: Vec<_> = lines.iter().map(|line| joined_cost(line)).collect();
    for rank in 0..4 {
        for n in 0..lines.len() {
            if ranks[n] == rank && costs[n] <= available {
                selected[n] = true;
                available -= costs[n];
            }
        }
    }
    let omitted = selected.iter().filter(|shown| !**shown).count();
    let mut result = vec![header.to_owned()];
    result.extend(
        lines
            .iter()
            .zip(selected)
            .filter(|(_, shown)| *shown)
            .map(|(line, _)| (*line).to_owned()),
    );
    result.push("```".to_owned());
    if omitted > 0 {
        result.push(omission(omitted));
        result.push(PAGE_HINT.to_owned());
    }
    Some(bound_view(result.join("\n"), budget))
}

/// Bounded verbatim context has no parsed failure-owner association. This
/// retains source lines even when the wave parser merges repeated names.
fn raw_test_context(input: &str, rendered: &str, budget: usize) -> String {
    if budget < 256 {
        return String::new();
    }
    let mut existing = HashMap::new();
    for line in rendered.lines() {
        *existing.entry(line).or_insert(0_usize) += 1;
    }
    let mut missing_lines = 0;
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    let mut after_panic = false;
    for line in input.lines() {
        let remaining = existing.entry(line).or_default();
        let present = *remaining > 0;
        *remaining = remaining.saturating_sub(1);
        missing_lines += usize::from(!present);
        let status =
            rendered.is_empty() && line.starts_with("test ") && line.ends_with(" ... FAILED");
        let priority = line.contains("panicked at ")
            || line.contains("test did not panic as expected")
            || line.trim_start().starts_with("Error:")
            || line.contains("panic message:")
            || line.contains("expected substring:")
            || line.contains("panic did not contain expected string")
            || status;
        if (priority || important_test_line(line) || after_panic)
            && !line.trim().is_empty()
            && !present
            && seen.insert(line)
        {
            rows.push((line, priority));
        }
        after_panic = line.contains("panicked at ");
    }
    if rows.is_empty() {
        return String::new();
    }
    let header = "test output (verbatim excerpts):\n```text";
    let omission = |count| format!("{count} more test output lines omitted; page with task_output");
    let reserve = joined_cost(header)
        + joined_cost("```")
        + joined_cost(PAGE_HINT)
        + joined_cost(&omission(missing_lines))
        + 8;
    let mut available = budget.saturating_sub(reserve);
    let mut selected = vec![None; rows.len()];
    for priority in [true, false] {
        for (n, (line, required)) in rows.iter().enumerate() {
            if *required != priority {
                continue;
            }
            let text = failure_line_excerpt(line, VALUE_BLOCK_BYTES);
            let cost = joined_cost(&text);
            if cost <= available {
                available -= cost;
                selected[n] = Some(text);
            }
        }
    }
    let omitted = missing_lines - selected.iter().filter(|line| line.is_some()).count();
    let mut result = vec![header.to_owned()];
    result.extend(selected.into_iter().flatten());
    result.push("```".to_owned());
    if omitted > 0 {
        result.push(omission(omitted));
    }
    result.push(PAGE_HINT.to_owned());
    bound_view(result.join("\n"), budget)
}

/// Test presentation. Attribution is Cargo/libtest only; unknown output is verbatim.
pub(crate) fn reduce_libtest(input: &str, budget: usize) -> Option<String> {
    let parsed = parse_cargo(input)?;
    let context_budget = if budget >= 2048 {
        (budget / 4).min(4096)
    } else {
        0
    };
    let budget = budget.saturating_sub(context_budget);
    let cargo_output = cargo_outside_test_reports(input, &parsed);
    let cargo_budget = if parsed.failures.is_empty() {
        budget.saturating_sub(512).max(budget / 2)
    } else {
        budget / 4
    };
    let cargo = verbatim_cargo_context(&cargo_output, cargo_budget.min(TEST_CARGO_CONTEXT_BYTES));
    let counts = parsed.counts;
    let mut failed_lines = Vec::new();
    let mut important = Vec::new();
    let mut summary_lines = Vec::new();
    let mut rerun = Vec::new();
    let mut cargo_errors: Vec<String> = Vec::new();
    let mut in_target_failures = false;
    let mut running = Vec::new();
    let mut current_binary = None;
    let mut binary_failed = false;
    let mut failure_names = Vec::new();
    let mut in_panic_message = false;
    let mut cause_lines = Vec::new();
    let mut in_cause = false;
    let has_report_detail = parsed
        .failures
        .iter()
        .any(|failure| !failure.detail.is_empty());
    for ((line, in_detail), in_failure_name) in input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
    {
        // The parser owns the whole test section. Keep the wave's status
        // rows for presentation; report bodies are rendered from its failures.
        let status = (line.starts_with("test ") && line.ends_with(" ... FAILED"))
            || line.starts_with("test result:")
            || line.starts_with("error: test failed, to rerun pass")
            || line.starts_with("error: doctest failed, to rerun pass")
            || line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ");
        if *in_failure_name {
            failure_names.push(line.to_owned());
            continue;
        }
        // Compact/truncated output can contain a panic without a named report.
        // Keep that context in the test presentation when the wave has no body
        // to render. It remains excluded from cargo accounting above.
        if *in_detail && !status && has_report_detail {
            continue;
        }
        let trimmed = line.trim_start();
        in_cause = trimmed == "Caused by:" || (in_cause && line.starts_with(char::is_whitespace));
        if in_cause {
            cause_lines.push(line.to_owned());
        }
        let panic_message = in_panic_message && !line.trim().is_empty();
        if line.trim().is_empty() {
            in_panic_message = false;
        } else if line.contains("panicked at ") {
            in_panic_message = true;
        }
        if trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ") {
            if binary_failed && let Some(header) = current_binary.take() {
                running.push(header);
            }
            current_binary = Some(line.to_owned());
            binary_failed = false;
        }
        if line.starts_with("test ") && line.ends_with(" ... FAILED") {
            failed_lines.push(line.to_owned());
            binary_failed = true;
        }
        if line.starts_with("test result: FAILED") {
            summary_lines.push(line.to_owned());
            binary_failed = true;
        }
        if line.starts_with("error: test failed, to rerun pass")
            || line.starts_with("error: doctest failed, to rerun pass")
        {
            // Cargo-level verdicts are already retained in the verbatim
            // context. Only report-owned text needs the test control copy.
            if *in_detail {
                rerun.push(line.to_owned());
            }
        } else {
            in_target_failures = cargo_targets_failed(line)
                || (in_target_failures
                    && (line.trim_start().starts_with('`') || line.trim().is_empty()));
            if in_target_failures && !line.trim().is_empty() && *in_detail {
                cargo_errors.push(line.to_owned());
            }
        }
        if (important_test_line(line)
            && !progress(line)
            && !trimmed.starts_with("Doc-tests ")
            && trimmed != "Caused by:")
            || panic_message
        {
            important.push(line.to_owned());
        }
    }
    if binary_failed && let Some(header) = current_binary {
        running.push(header);
    }
    let parsed_failed = parsed.failures.len();
    let summary = if let Some(counts) = counts {
        let accounting = if u64::try_from(parsed_failed).ok() == Some(counts.failed) {
            format!("all {} failing names shown", counts.failed)
        } else {
            format!(
                "parsed {parsed_failed} failing names; test result reported {} failed",
                counts.failed
            )
        };
        format!(
            "cargo test: {} failed, {} passed, {} ignored — {accounting}",
            counts.failed, counts.passed, counts.ignored
        )
    } else {
        format!(
            "cargo test: parsed {parsed_failed} failing names; failed, passed and ignored totals unknown"
        )
    };
    let mut lines = vec![summary];
    let cargo_cost = cargo.as_ref().map_or(0, |text| joined_cost(text));
    let test_budget = budget.saturating_sub(cargo_cost);
    let mut controls = lines.clone();
    controls.extend(running.clone());
    controls.extend(summary_lines.clone());
    controls.extend(rerun.clone());
    controls.extend(cargo_errors.clone());
    controls.extend(cause_lines.clone());
    controls.extend(
        important
            .iter()
            .filter(|line| line.contains("has been running for over "))
            .cloned(),
    );
    let detail_bytes: usize = parsed
        .failures
        .iter()
        .map(|failure| joined_cost(&failure.detail) + joined_cost(&failure.name))
        .sum();
    if detail_bytes > test_budget {
        let compact = compact_failures(&parsed, &controls, parsed_failed, test_budget);
        return Some(finish_libtest(
            compact,
            &cargo_output,
            cargo,
            cargo_budget,
            budget,
            input,
            context_budget,
        ));
    }

    lines.extend(running);
    lines.extend(failed_lines);
    if failure_names.is_empty() && input.lines().any(|line| line == "failures:") {
        lines.push("failures:".to_owned());
    }
    for (failure_number, failure) in parsed.failures.iter().enumerate() {
        if failure.detail.is_empty() {
            continue;
        }
        let compiler_body = has_compiler_output(&failure.detail);
        let mut body_budget = FAILURE_BODY_BYTES;
        let mut in_panic_message = false;
        let mut in_cause = false;
        let mut in_diagnostic = false;
        if let Some(binary) = parsed
            .failure_binaries
            .get(failure_number)
            .and_then(Option::as_ref)
        {
            lines.push(binary.clone());
        }
        lines.push(format!("---- {} stdout ----", failure.name));
        for line in failure.detail.lines() {
            let diagnostic = failure_diagnostic_line(line, &mut in_diagnostic);
            if line.trim().is_empty() {
                in_panic_message = false;
                continue;
            }
            let panic_message = in_panic_message;
            in_panic_message |= line.contains("panicked at ");
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            if important_test_line(line)
                || diagnostic
                || in_cause
                || panic_message
                || (!compiler_body && line.len() <= body_budget)
            {
                lines.push(line.to_owned());
                body_budget = body_budget.saturating_sub(line.len() + 1);
            }
        }
    }
    let mut seen_lines: HashSet<String> = lines.iter().cloned().collect();
    for line in &important {
        if seen_lines.insert(line.clone()) {
            lines.push(line.clone());
        }
    }
    if !failure_names.is_empty() {
        lines.push("failures:".to_owned());
        lines.extend(failure_names.iter().cloned());
    }
    lines.extend(summary_lines);
    lines.extend(rerun);
    lines.extend(cargo_errors);
    if cargo.is_none() {
        let mut seen: HashSet<String> = lines.iter().cloned().collect();
        for line in cause_lines {
            if seen.insert(line.clone()) {
                lines.push(line);
            }
        }
    }
    let output = lines.join("\n");
    let output = if joined_cost(&output) > test_budget {
        compact_failures(&parsed, &controls, parsed_failed, test_budget)
    } else {
        output
    };
    Some(finish_libtest(
        output,
        &cargo_output,
        cargo,
        cargo_budget,
        budget,
        input,
        context_budget,
    ))
}

fn finish_libtest(
    test: String,
    cargo_output: &str,
    cargo: Option<String>,
    cargo_budget: usize,
    budget: usize,
    input: &str,
    context_budget: usize,
) -> String {
    // A small test section must not leave most of a mixed capture's budget
    // idle. Reclaim its unused reservation for verbatim Cargo text in
    // one further linear pass, rather than repeatedly shrinking/rejoining.
    let available = budget.saturating_sub(joined_cost(&test));
    let mut cargo = cargo.map(|previous| {
        if available > cargo_budget && joined_cost(cargo_output) > cargo_budget {
            verbatim_cargo_context(cargo_output, available.min(TEST_CARGO_CONTEXT_BYTES))
                .unwrap_or(previous)
        } else {
            previous
        }
    });
    let rendered = bound_view(combine_test_cargo(test.clone(), cargo.as_deref()), budget);
    let context = raw_test_context(input, &rendered, context_budget);
    let context_cost = if context.is_empty() {
        0
    } else {
        joined_cost(&context)
    };
    let available = (budget + context_budget).saturating_sub(joined_cost(&test) + context_cost);
    if let Some(previous) = cargo.as_ref()
        && available > joined_cost(previous)
        && joined_cost(cargo_output) > joined_cost(previous)
    {
        cargo = verbatim_cargo_context(cargo_output, available.min(TEST_CARGO_CONTEXT_BYTES));
    }
    let rendered = bound_view(
        combine_test_cargo(test, cargo.as_deref()),
        (budget + context_budget).saturating_sub(context_cost),
    );
    if context.is_empty() {
        rendered
    } else {
        bound_view(format!("{rendered}\n{context}"), budget + context_budget)
    }
}

fn combine_test_cargo(test: String, cargo: Option<&str>) -> String {
    let Some(cargo) = cargo else {
        return test;
    };
    let (header, rest) = test.split_once('\n').unwrap_or((&test, ""));
    if rest.is_empty() {
        format!("{header}\n{cargo}")
    } else {
        format!("{header}\n{cargo}\n{rest}")
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod ownership_tests {
    use super::*;

    #[test]
    fn compiler_examples_in_test_output_stay_in_the_failure_report() {
        for newline in ["\n", "\r\n"] {
            let raw = concat!(
                "error[E0001]: BEFORE_TEST_COMPILER_MARKER\n",
                "  --> before.rs:1:1\n",
                "running 1 test\ntest actual ... FAILED\n\nfailures:\n\n",
                "---- actual stdout ----\n",
                "error[E0425]: PRINTED_COMPILER_MARKER\n",
                "  --> printed.rs:99:5\n",
                "thread 'actual' panicked at src/lib.rs:7:5:\nREAL_REPAIR_MARKER\n\n",
                "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
                "error[E0002]: AFTER_TEST_COMPILER_MARKER\n",
                "  --> after.rs:2:2\n",
            )
            .replace('\n', newline);
            let parsed = parse_cargo(&raw).expect("libtest report");
            assert_eq!(parsed.failures.len(), 1);
            assert!(
                parsed.failures[0]
                    .detail
                    .contains("PRINTED_COMPILER_MARKER")
            );
            let compiler = cargo_outside_test_reports(&raw, &parsed);
            assert!(compiler.contains("BEFORE_TEST_COMPILER_MARKER"));
            assert!(compiler.contains("AFTER_TEST_COMPILER_MARKER"));
            assert!(!compiler.contains("PRINTED_COMPILER_MARKER"));
            assert!(!compiler.contains("REAL_REPAIR_MARKER"));
        }
    }
    #[test]
    fn rustdoc_setup_errors_are_cargo_output_until_libtest_starts() {
        for newline in ["\n", "\r\n"] {
            let raw = concat!(
                "running 1 test\ntest passing ... ok\n",
                "test result: ok. 1 passed; 0 failed; 0 ignored;\n",
                "   Doc-tests fixture\n",
                "error[E0308]: rustdoc setup failed\n  --> setup.rs:1:1\n",
                "error: aborting due to 1 previous error\n"
            )
            .replace('\n', newline);
            let text = cargo_context_for_test_output(&raw, 4096).expect("Cargo rustdoc diagnostic");
            assert!(!text.lines().any(|line| line.starts_with("rust:")));
            assert!(text.contains("setup.rs:1:1"));
            let report = concat!(
                "   Doc-tests fixture\nrunning 1 test\ntest example ... FAILED\n",
                "failures:\n---- example stdout ----\n",
                "test result: ok. 1 passed; 0 failed; 0 ignored;\n",
                "error[E0999]: printed doctest error\n  --> printed.rs:99:1\n",
                "failures:\n    example\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
            )
            .replace('\n', newline);
            assert!(
                !cargo_context_for_test_output(&report, 4096)
                    .unwrap_or_default()
                    .lines()
                    .any(|line| line.starts_with("rust:"))
            );
        }
    }

    #[test]
    fn every_capture_test_context_retains_cargo_text_without_parsing_counts() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/subset_wave_captures/manifest.json"
        ))
        .expect("capture manifest");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let captures = manifest["captures"].as_array().expect("captures");
        for capture in captures {
            let raw = std::fs::read_to_string(root.join(capture["raw"].as_str().expect("path")))
                .expect("raw");
            let raw = crate::shell::strip_ansi(&raw);
            if parse_cargo(&raw).is_none() {
                continue;
            }
            let text = if raw.len() < 2048 {
                // This assertion exercises a known test command. The wave
                // parser can also read a summary quoted by a compiler error.
                crate::reduce_tool_output("test_run", &raw, true).text
            } else {
                cargo_context_for_test_output(&raw, 65_536).unwrap_or_default()
            };
            assert!(
                !text
                    .lines()
                    .any(|line| line.starts_with("rust:")
                        && !raw.lines().any(|source| source == line)),
                "invented compiler summary: {}",
                capture["source"]
            );
            // A small rendered capture retains every source diagnostic line,
            // including orphan report text the wave does not assign an owner.
            if raw.len() < 2048 {
                for line in raw
                    .lines()
                    .filter(|line| line.starts_with("error:") || line.starts_with("error["))
                {
                    assert!(
                        text.contains(line),
                        "lost rendered source line in {}: {line}",
                        capture["source"]
                    );
                }
            }
        }
        assert!(captures.len() >= 2267);
    }

    #[test]
    fn mixed_compiler_totals_do_not_exceed_captured_diagnostics() {
        let raw = concat!(
            "error[E0001]: real compiler error\n  --> real.rs:1:1\n",
            "error: could not compile `real` due to 7 previous errors\n",
            "running 1 test\ntest passing ... ok\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored;\n"
        );
        let text = cargo_context_for_test_output(raw, 4096).expect("real compiler output");
        assert!(!text.lines().any(|line| line.starts_with("rust:")));
        assert!(!text.contains("rustc reported 7"));
        assert!(text.contains("error[E0001]: real compiler error"));
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod budget_tests {
    use super::*;

    #[test]
    fn context_marker_never_uses_the_fitting_identity_budget() {
        for name in ["actual", "quoted\\\"猫"] {
            for newline in ["\n", "\r\n"] {
                let raw = format!(
                    "running 1 test\ntest {name} ... FAILED\nfailures:\n\n---- {name} stdout ----\n{}\nfailures:\n    {name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
                    "thread 'actual' panicked at src/lib.rs:7:5:\nrepair actual\n".repeat(2000)
                ).replace('\n', newline);
                let parsed = parse_cargo(&raw).expect("failure");
                let header = "cargo test: 1 failed, 0 passed, 0 ignored";
                let prior = vec![header.to_owned()];
                let max_header = format!(
                    "{header} — 1 failing names indexed; bodies shown for 1 of 1 (other bodies indexed or omitted; long assertion values excerpted)"
                );
                let reserve = joined_cost(&max_header)
                    + joined_cost("")
                    + joined_cost(&omitted_line(1))
                    + joined_cost(PAGE_HINT);
                let identity =
                    format!("test {name} ... FAILED\nthread 'actual' panicked at src/lib.rs:7:5:");
                let marker_cost = joined_cost(&omitted_repair_lines(3999));
                for slack in 0..=marker_cost {
                    let budget = reserve + joined_cost(&identity) + slack;
                    let view = compact_failures(&parsed, &prior, 1, budget);
                    assert!(view.contains(&identity), "slack={slack}: {view}");
                    assert!(view.contains("1 failing names indexed"));
                    assert!(view.contains(PAGE_HINT));
                    assert!(joined_cost(&view) <= budget);
                }
            }
        }
    }

    #[test]
    fn failure_index_context_caps_and_omission_counts_are_exact() {
        let identity = vec!["test actual ... FAILED".to_owned()];
        let context = vec!["repair context".to_owned(); 100];
        let identity_cost = joined_cost(&identity.join("\n"));
        for cap in 0..=2048 {
            let view = failure_index(&identity, &context, cap);
            assert!(
                joined_cost(&view) <= identity_cost + cap,
                "cap={cap}: {view}"
            );
            assert!(view.starts_with(&identity[0]));
            if let Some(omitted) = view.lines().find_map(|line| {
                line.strip_prefix("[... ")?
                    .split_once(" more repair lines")?
                    .0
                    .parse::<usize>()
                    .ok()
            }) {
                assert_eq!(omitted + view.matches("repair context").count(), 100);
            }
        }
    }
    #[test]
    fn compiler_reducer_hook_remains_available_for_diagnostics() {
        let raw = "error[E0308]: mismatch\n --> src/lib.rs:7:8\nhelp: use the expected type\n";
        let view = super::reduce_compiler(raw, 4096).expect("compiler reducer hook");
        assert!(view.starts_with("rust: 1 error"));
        assert!(view.contains("error[E0308]: mismatch"));
        assert!(view.contains("src/lib.rs:7:8"));
        assert!(view.contains("use the expected type"));
    }
}
