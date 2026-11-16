//! Loss-aware presentation of Rust diagnostics and libtest failures.
//! For process captures, the complete secret-redacted output remains pageable through `task_output`.

use crate::provider_request_text_projection_bytes;
use crate::rust_compact::{
    annotation, decode_field, decode_row, fields as compact_fields, literal,
};
use crate::rust_diagnostic_group::{self, Diagnostic, Level};
use crate::test_summary::{
    CargoValueQuoteState, cargo_panic_matches, cargo_value_quote_state, parse_cargo,
};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

const WARNING_LOCATION_CAP: usize = 10;
const COMPLETE_WARNING_OVERHEAD_BYTES: usize = 2048;
const FAILURE_BODY_BYTES: usize = 4096;

fn headline(line: &str, source_location_next: bool) -> Option<Level> {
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
        || cargo_warning_summary(line)
        || rustc_warning_summary(line);
    if line.starts_with("error[")
        || (line.starts_with("error:") && (source_location_next || !cargo_error))
    {
        Some(Level::Error)
    } else if line.starts_with("warning[")
        || (line.starts_with("warning:") && (source_location_next || !cargo_warning))
    {
        Some(Level::Warning)
    } else {
        None
    }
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
fn diagnostic_index(block: &str, occurrences: usize, primary_location: Option<&str>) -> String {
    let mut lines = block.lines();
    let mut index = vec![lines.next().unwrap_or_default()];
    let human_row = match primary_location {
        Some(_) => None,
        None => rust_diagnostic_group::primary_location_row(block),
    };
    let location = primary_location.or_else(|| human_row.and_then(|row| block.lines().nth(row)));
    if let Some(location) = location {
        index.push(location);
    }
    // JSON rendering has no caret annotation rows. Pipes and carets in its
    // message or source text are literal data, not mandatory identity text.
    if let Some(row) = human_row
        && let Some(label) = block
            .lines()
            .skip(row + 1)
            .take_while(|line| {
                decode_row(line).is_some_and(|raw| rust_diagnostic_group::source_gutter_line(&raw))
            })
            .find(|line| {
                decode_row(line).is_some_and(|raw| rust_diagnostic_group::primary_caret_row(&raw))
            })
    {
        index.push(label);
    }
    let mut index = index.join("\n");
    if occurrences > 1 {
        index.push('\n');
        index.push_str(&annotation(format!(
            "[same cause: {occurrences} diagnostics; remaining locations in capture]"
        )));
    }
    index
}

fn shortened_diagnostic(
    block: &str,
    budget: usize,
    occurrences: usize,
    primary_location: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    let mut source_seen = false;
    let fields = compact_fields(block);
    let rows: Vec<_> = fields.iter().map(String::as_str).collect();
    // Structured renderings own their pointer rows. Human pointer-shaped
    // message text is ordinary body text, not a mandatory location.
    let message_rows = if primary_location.is_some() {
        vec![false; rows.len()]
    } else {
        rust_diagnostic_group::compact_message_rows(&rows)
    };
    let mut spans = 0;
    let rows: Vec<_> = rows
        .into_iter()
        .zip(message_rows)
        .enumerate()
        .map(|(number, (line, message_row))| {
            let raw = decode_row(line).unwrap_or_default();
            let span = !message_row
                && ["-->", ":::"]
                    .iter()
                    .any(|prefix| raw.trim_start().starts_with(*prefix));
            source_seen |= span;
            spans += usize::from(span);
            let required = number == 0
                || span
                || (primary_location.is_none()
                    && source_seen
                    && (occurrences == 1 || spans == 1)
                    && !message_row
                    && rust_diagnostic_group::primary_caret_row(&raw));
            (line, required)
        })
        .collect();
    let reserved = if occurrences > 1 {
        // A group can contain hundreds of mandatory pointers. Reserve all of
        // them before filling the remaining budget with complete excerpts.
        rows.iter()
            .filter(|(_, required)| *required)
            .map(|(line, _)| provider_request_text_projection_bytes(line))
            .sum()
    } else {
        provider_request_text_projection_bytes(&diagnostic_index(
            block,
            occurrences,
            primary_location,
        ))
    };
    // A row's JSON quotes account for the escaped newline between joined
    // rows. Adding another two bytes per row would leave large groups with
    // unused budget, despite fitting complete excerpts in the capture.
    let mut remaining = budget.saturating_sub(reserved + 100);
    for (line, required) in rows {
        let cost = provider_request_text_projection_bytes(line);
        if required || cost <= remaining {
            lines.push(line.to_owned());
            if !required {
                remaining = remaining.saturating_sub(cost);
            }
        } else if remaining >= 256 {
            let preview = compiler_excerpt(line, remaining.min(2048));
            remaining = remaining.saturating_sub(provider_request_text_projection_bytes(&preview));
            lines.push(preview);
        }
    }
    lines.push(annotation(
        "[... diagnostic block shortened; complete block in capture ...]",
    ));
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

const PAGE_HINT: &str =
    "call list_tools({\"filter\":\"task_output\"}) first, then task_output for the capture";

fn omitted_line(count: usize) -> String {
    annotation(format!("{count} more omitted; page with task_output"))
}

struct BlockSelection {
    views: Vec<Option<String>>,
    shown: Vec<bool>,
    complete: usize,
    shortened: usize,
    indexed: usize,
    omitted: usize,
    remaining: usize,
}

/// Whole bodies take priority over the compact identity index. The second
/// pass keeps a prefix of the remaining identities, never a partial identity.
/// Oversized individual bodies may be excerpted when their identity fits.
fn select_blocks(
    bodies: &[String],
    occurrences: &[usize],
    primary_locations: &[Option<String>],
    budget: usize,
    shorten_giant: bool,
) -> BlockSelection {
    let costs: Vec<_> = bodies.iter().map(|body| joined_cost(body)).collect();
    let mut selection = BlockSelection {
        views: vec![None; bodies.len()],
        shown: vec![false; bodies.len()],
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
            selection.shown[n] = true;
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
        let location = primary_locations[n].as_deref();
        let index = diagnostic_index(body, occurrences[n], location);
        let cost = joined_cost(&index);
        if cost > selection.remaining {
            index_full = true;
            selection.omitted += 1;
            continue;
        }
        let shortened = if shorten_giant && costs[n] > budget {
            shortened_diagnostic(
                body,
                if occurrences[n] > 1 {
                    selection.remaining
                } else {
                    selection.remaining.min(8192)
                },
                occurrences[n],
                location,
            )
        } else {
            index.clone()
        };
        let shortened_cost = joined_cost(&shortened);
        if shortened != index && shortened_cost <= selection.remaining {
            selection.remaining -= shortened_cost;
            selection.views[n] = Some(shortened);
            selection.shown[n] = occurrences[n] == 1;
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
        text
    } else {
        // A JSON control character can cost six bytes (for example \u0000).
        let limit = budget.saturating_sub(2) / 6;
        crate::mark_text_elision(&text, limit, "rust_output_byte_cap", 0, false).text
    }
}

fn compiler_excerpt(row: &str, budget: usize) -> String {
    let Some(raw) = decode_field(row) else {
        return String::new();
    };
    let marker = annotation("[... diagnostic line shortened; complete line in capture ...]");
    let available = budget.saturating_sub(joined_cost(&marker));
    let quarter = available / 4;
    let head = escaped_prefix_end(&raw, quarter);
    let tail = escaped_suffix_start(&raw, quarter, head);
    format!(
        "{}\n{marker}\n{}",
        literal(&raw[..head]),
        literal(&raw[tail..])
    )
}

fn bound_compiler_view(text: String, budget: usize) -> String {
    if provider_request_text_projection_bytes(&text) <= budget {
        return text;
    }
    // This is the tiny-budget fallback, not a raw byte cut through an encoded
    // field. Keep complete fields and disclose omitted text with one row.
    let marker = annotation("[... compiler view shortened; page with task_output ...]");
    let mut result = Vec::new();
    let mut cost = joined_cost(&marker);
    for field in compact_fields(&text) {
        let next = joined_cost(&field);
        if cost.saturating_add(next) > budget {
            break;
        }
        result.push(field);
        cost += next;
    }
    if joined_cost(&marker) <= budget {
        result.push(marker);
    }
    result.join("\n")
}

fn cargo_warning_summary(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("warning: `")
        && line.contains(" generated ")
        && reported_count(line, "warnings").is_some()
}

fn rustc_warning_summary(line: &str) -> bool {
    line.trim()
        .strip_prefix("warning: ")
        .is_some_and(rust_diagnostic_group::warning_total)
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

fn policy_line_format(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(
        "= help: for further information visit https://rust-lang.github.io/rust-clippy/",
    ) || (line.starts_with("= note: `-D ") && line.contains("implied by `-D warnings`"))
        || line.starts_with("= help: to override `-D warnings` add `#[allow(")
}

/// A matching child format is eligible for sharing, not proof that the
/// compiler owns its text. Match gutter children and owned continuations,
/// and leave a back-reference in the later cause. Structured fields stay literal.
struct SharedChildren {
    text: String,
    rows: Vec<(usize, usize)>,
    key: Vec<String>,
}

fn policy_children(block: &Diagnostic) -> Option<SharedChildren> {
    let raw_rows: Vec<_> = block
        .text
        .split('\n')
        .map(|row| decode_row(row).unwrap_or_default())
        .collect();
    let rows: Vec<_> = raw_rows.iter().map(String::as_str).collect();
    let coded_error = rows.first().is_some_and(|line| line.starts_with("error[E"));
    if block.signature.is_some() || coded_error {
        return None;
    }
    let owned = rust_diagnostic_group::human_message_rows(&rows);
    let mut gutter = None;
    let mut candidates = Vec::new();
    let mut policy_line = 0;
    let mut key = Vec::new();
    for (row, line) in rows.iter().enumerate() {
        let trimmed = line.trim_start_matches(' ');
        // Matching the first row of a multiline child is insufficient. Keep
        // every owned continuation in the sharing key, including literal rows.
        if owned[row] {
            key.push((*line).to_owned());
        }
        if !owned[row] && (trimmed.starts_with("-->") || trimmed.starts_with(":::")) {
            gutter = Some(line.len() - trimmed.len() + 1);
        }
        if !owned[row] && gutter == Some(line.len() - trimmed.len()) && trimmed.starts_with("= ") {
            // Include every child in the set, including custom seed notes.
            // Differing sets keep their own literal rows in the compact view.
            key.push(trimmed.to_owned());
            if policy_line_format(trimmed) {
                policy_line += 1;
                if !owned.get(row + 1).copied().unwrap_or(false) {
                    candidates.push((row, policy_line));
                }
            }
        }
    }
    (!candidates.is_empty()).then(|| SharedChildren {
        text: block.text.clone(),
        rows: candidates,
        key,
    })
}

/// Run after body selection, so a reference can only point to a complete,
/// retained copy. Replace text only when the reference and its anchor save
/// bytes together; selection's existing budget still bounds the result.
fn share_policy_children(views: &mut [Option<String>], children: &[Option<SharedChildren>]) {
    let mut seen: HashMap<&[String], (usize, bool)> = HashMap::new();
    for (cause, child) in children.iter().enumerate() {
        let Some(child) = child else { continue };
        if views[cause].as_deref() != Some(child.text.as_str()) {
            continue;
        }
        let Some((first, anchored)) = seen.get_mut(child.key.as_slice()) else {
            seen.insert(&child.key, (cause, false));
            continue;
        };
        let mut rows = child.rows.iter().peekable();
        let mut replacement = Vec::new();
        for (row, line) in child.text.split('\n').enumerate() {
            if let Some(&&(candidate, ordinal)) = rows.peek()
                && candidate == row
            {
                // Keep a reference at every removed row. A combined marker
                // would lose its position relative to other child messages.
                replacement.push(annotation(format!(
                    "[same policy line {ordinal} as cause {}]",
                    *first + 1
                )));
                rows.next();
            } else {
                replacement.push(line.to_owned());
            }
        }
        let replacement = replacement.join("\n");
        let anchor = if *anchored {
            String::new()
        } else {
            format!("{}\n", annotation(format!("[cause {}]", *first + 1)))
        };
        if joined_cost(&replacement) + joined_cost(&anchor) >= joined_cost(&child.text) {
            continue;
        }
        if !*anchored {
            if let Some(retained) = &mut views[*first] {
                retained.insert_str(0, &anchor);
            }
            *anchored = true;
        }
        views[cause] = Some(replacement);
    }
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
            signature: None,
            primary_location: None,
            occurrences: 1,
            warning_locations: Vec::new(),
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

fn warning_span_count(blocks: &[String]) -> usize {
    blocks
        .iter()
        .map(|block| {
            let rows: Vec<_> = block.lines().collect();
            let message_rows = rust_diagnostic_group::compact_message_rows(&rows);
            rows.into_iter()
                .zip(message_rows)
                .filter(|(line, literal)| {
                    !*literal
                        && decode_row(line)
                            .is_some_and(|raw| rust_diagnostic_group::span_line(&raw))
                })
                .count()
        })
        .sum()
}

fn warning_location(block: &str, primary_location: Option<&str>) -> String {
    let headline = block.lines().next().unwrap_or_default();
    let location = primary_location.or_else(|| rust_diagnostic_group::primary_location_line(block));
    // Keep the field gutter on both compiler fields, and the generated no-span
    // row in its own namespace.
    location.map_or_else(|| headline.to_owned(), |line| format!("{headline}\n{line}"))
}

/// Matches the process adapter's content route for Rust compiler output.
pub(crate) fn has_compiler_output(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.contains("error[")
        || lower.contains("could not compile")
        || (lower.contains("error:") && input.contains(" --> "))
        || (lower.contains("warning:") && input.contains(".rs:") && input.contains(" --> "))
        || input.lines().any(|line| {
            rust_diagnostic_group::cargo_diagnostic(line).is_some()
                || rust_diagnostic_group::cargo_summary(line).is_some()
        })
        || human_groups_with_rust_cues(input)
}

// Rust sources can have extensionless or whitespace-only filenames. Extend
// content routing when Rust-style headers or lint notes form a cause group;
// singletons and ambiguous output keep their previous presentation.
fn human_groups_with_rust_cues(input: &str) -> bool {
    let rust_cue = input.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("warning[")
            || line
                .strip_prefix("= note:")
                .or_else(|| line.strip_prefix("note:"))
                .is_some_and(rust_lint_note)
    });
    // Parsing uses the same signatures as the selected view. A zero budget
    // avoids keeping a second presentation while checking for a real group.
    rust_cue && reduce_compiler_view(input, 0).is_some_and(|view| view.grouped)
}

fn rust_lint_note(note: &str) -> bool {
    if ["#[warn(", "#[deny(", "#[forbid(", "#[expect("]
        .iter()
        .any(|attribute| note.contains(*attribute))
    {
        return true;
    }
    let note = note.trim();
    let flag = note
        .strip_prefix("requested on the command line with `")
        .and_then(|rest| rest.split_once('`').map(|(flag, _)| flag))
        .or_else(|| {
            note.strip_prefix('`')
                .and_then(|rest| rest.split_once("` implied by `").map(|(flag, _)| flag))
        });
    flag.is_some_and(|flag| {
        ["--warn", "--deny", "--forbid", "--force-warn"]
            .iter()
            .any(|prefix| {
                flag.strip_prefix(*prefix)
                    .and_then(|rest| rest.strip_prefix(' ').or_else(|| rest.strip_prefix('=')))
                    .is_some_and(|lint| !lint.trim().is_empty())
            })
            || ["-W", "-D", "-F"].iter().any(|prefix| {
                flag.strip_prefix(*prefix)
                    .is_some_and(|lint| !lint.trim().is_empty())
            })
    })
}

// Find the next framing row after a complete message once. Both compiler
// framing and mixed-test selection need the real span after all continuations.
// A reverse pass also keeps long indented messages without a span linear.
fn source_locations_after_messages(lines: &[&str], message_rows: &[bool]) -> Vec<bool> {
    let mut locations = vec![false; lines.len()];
    let mut next_is_source = false;
    for (row, line) in lines.iter().enumerate().rev() {
        locations[row] = next_is_source;
        if !message_rows[row] {
            let trimmed = line.trim_start();
            next_is_source = trimmed.starts_with("-->") || trimmed.starts_with(":::");
        }
    }
    locations
}

/// Returns `None` when no Rust diagnostic was parsed, so content detection can
/// fall back to the previous generic or non-Rust route without losing output.
pub(crate) fn reduce_compiler(input: &str, budget: usize) -> Option<String> {
    reduce_compiler_view(input, budget).map(|view| view.text)
}

pub(crate) struct RustView {
    pub text: String,
    pub compact: bool,
    // Recognition precedes the small-capture verbatim retention choice.
    pub grouped: bool,
}

pub(crate) fn reduce_compiler_view(input: &str, budget: usize) -> Option<RustView> {
    reduce_compiler_with_budget(input, budget, true)
}

fn reduce_compiler_with_budget(
    input: &str,
    budget: usize,
    retain_unknown: bool,
) -> Option<RustView> {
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
    let mut in_cause = false;
    let mut structured_json = false;
    let mut json_diagnostics = 0;
    let source_lines: Vec<_> = input.split('\n').collect();
    let message_rows = rust_diagnostic_group::human_message_rows(&source_lines);
    let source_location_after = source_locations_after_messages(&source_lines, &message_rows);
    for (row, line) in source_lines.iter().copied().enumerate() {
        // Message ownership precedes every framing decision. Literal JSON,
        // headlines and Cargo controls are still part of the complete cause.
        if level.is_some() && message_rows[row] {
            block.push(line);
            last_was_blank = false;
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(diagnostic) = rust_diagnostic_group::cargo_diagnostic(line) {
            structured_json = true;
            json_diagnostics += 1;
            finish_block(&mut block, &mut blocks, level);
            level = None;
            blocks.push(diagnostic);
            last_was_blank = false;
            continue;
        }
        // `compile_error!` and macro diagnostics can contain the exact text
        // of a Cargo control banner. Its span follows the complete message,
        // including any continuation rows, and identifies the block.
        if let Some(next) = headline(line, source_location_after[row]) {
            finish_block(&mut block, &mut blocks, level);
            level = Some(next);
            block.push(line);
            last_was_blank = false;
            continue;
        }
        let json_summary = rust_diagnostic_group::cargo_summary(line);
        structured_json |= json_summary.is_some();
        let cargo_summary = json_summary.as_deref().unwrap_or(line);
        if cargo_summary
            .trim_start()
            .starts_with("error: could not compile")
            || cargo_summary
                .trim_start()
                .starts_with("error: aborting due to ")
        {
            finish_block(&mut block, &mut blocks, level);
            level = None;
            cargo_failed = true;
            summaries.push(cargo_summary.to_owned());
            if let Some(n) = reported_count(cargo_summary, "previous") {
                add_count(&mut reported_errors, &mut errors_overflow, n);
                reported_error_lines += 1;
            }
            if let Some(n) = reported_count(cargo_summary, "warnings") {
                add_count(&mut reported_warnings, &mut warnings_overflow, n);
            }
            continue;
        }
        if rustc_warning_summary(cargo_summary) {
            finish_block(&mut block, &mut blocks, level);
            level = None;
            summaries.push(cargo_summary.to_owned());
            if let Some(count) = reported_count(cargo_summary, "warnings") {
                add_count(&mut reported_warnings, &mut warnings_overflow, count);
            } else {
                warnings_overflow = true;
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
        if progress(line) || trailer(line) || rust_diagnostic_group::cargo_progress(line) {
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
            in_cause = trimmed == "Caused by:"
                || (in_cause && line.chars().next().is_some_and(char::is_whitespace));
            if retain_unknown || in_cause {
                summaries.push(line.to_owned());
            }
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
    if blocks.is_empty()
        && !cargo_failed
        && generated_warnings == 0
        && reported_warnings == 0
        && !warnings_overflow
    {
        return None;
    }
    let parsed_errors = blocks.iter().filter(|b| b.level == Level::Error).count();
    let parsed_warnings = blocks.len() - parsed_errors;
    // The lane's singleton negative control preserves the previous raw JSON
    // rendering. Mixed libtest captures still need their compiler subsection,
    // which is selected with retain_unknown=false rather than this fallback.
    if retain_unknown && json_diagnostics == 1 && blocks.len() == 1 {
        return None;
    }
    let mut seen: HashMap<_, usize> = HashMap::new();
    let mut unique_blocks: Vec<Diagnostic> = Vec::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut duplicates = 0;
    for block in blocks {
        let key = (block.level, block.signature.clone(), block.text.clone());
        if let Some(&index) = seen.get(&key) {
            unique_blocks[index].occurrences += 1;
            duplicates += 1;
        } else {
            seen.insert(key, unique_blocks.len());
            unique_blocks.push(block);
        }
    }
    let grouped = rust_diagnostic_group::group(unique_blocks);
    let grouping_summary = if grouped.merged > 0 {
        format!(
            "; {} repeated diagnostics grouped into {} causes",
            grouped.merged, grouped.causes
        )
    } else {
        String::new()
    };
    let mut error_counts = Vec::new();
    let mut warning_counts = Vec::new();
    let mut error_locations = Vec::new();
    let mut warning_locations = Vec::new();
    let mut grouped_warning_locations = Vec::new();
    let mut error_children = Vec::new();
    let mut warning_children = Vec::new();
    let mut has_policy_text = false;
    for block in grouped.blocks {
        // Classification must never disable the small-capture verbatim floor.
        // Any policy-shaped text, including a custom child, keeps that floor.
        has_policy_text |= block
            .text
            .lines()
            .filter_map(decode_row)
            .any(|line| policy_line_format(&line));
        let children = policy_children(&block);
        if block.level == Level::Error {
            error_children.push(children);
        } else {
            warning_children.push(children);
        }
        let text = block.text;
        if block.level == Level::Error {
            error_counts.push(block.occurrences);
            error_locations.push(block.primary_location);
            errors.push(text);
        } else {
            warning_counts.push(block.occurrences);
            warning_locations.push(block.primary_location);
            grouped_warning_locations.push(block.warning_locations);
            warnings.push(text);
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
    let warning_occurrences = warning_counts.clone();
    let grouped_warning_sites = grouped_warning_locations
        .iter()
        .any(|sites| !sites.is_empty());
    // A medium capture with one repeated error cause can stay grouped while
    // retaining every warning body. Do not trade warning repair text for
    // compactness, and do not exceed the reduced view's source-pointer cap.
    let complete_warning_bodies = !structured_json
        && grouped.merged > 0
        && errors.len() == 1
        && parsed_warnings > 0
        && parsed_warnings <= WARNING_LOCATION_CAP
        && input.len() > crate::shell::PROCESS_INLINE_RETENTION_BYTES
        && !grouped_warning_sites
        && provider_request_text_projection_bytes(input)
            .saturating_add(COMPLETE_WARNING_OVERHEAD_BYTES)
            <= budget
        && warning_span_count(&warnings) <= WARNING_LOCATION_CAP;
    let compact = structured_json
        || (duplicates > 0 && input.len() > crate::shell::PROCESS_INLINE_RETENTION_BYTES)
        || (grouped.merged > 0
            && (budget == 0
                || warnings.is_empty()
                || input.len() <= crate::shell::PROCESS_INLINE_RETENTION_BYTES
                || grouped_warning_sites
                || complete_warning_bodies));
    let warning_views = if parsed_errors > 0 {
        let mut remaining = WARNING_LOCATION_CAP;
        let mut views = Vec::new();
        for (((text, count), locations), primary_location) in warnings
            .iter()
            .zip(&mut warning_counts)
            .zip(&grouped_warning_locations)
            .zip(&warning_locations)
        {
            if remaining == 0 {
                break;
            }
            let location_count = locations.len().max(1).min(remaining);
            remaining -= location_count;
            let shown: usize = if locations.is_empty() {
                *count
            } else {
                locations
                    .iter()
                    .take(location_count)
                    .map(|location| location.occurrences)
                    .sum()
            };
            let view = if complete_warning_bodies {
                text.clone()
            } else if locations.is_empty() {
                warning_location(text, primary_location.as_deref())
            } else {
                let header = text.lines().next().unwrap_or_default();
                let remainder = if location_count < locations.len() {
                    "; remaining locations in capture"
                } else {
                    ""
                };
                format!(
                    "{header}\n{}\n{}",
                    annotation(format!(
                        "[same cause: {} diagnostics; first {location_count} locations{remainder}]",
                        *count
                    )),
                    locations
                        .iter()
                        .take(location_count)
                        .map(|location| location.text.clone())
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            };
            *count = shown;
            views.push(view);
        }
        views
    } else {
        warnings
    };
    // Reserve small control text before selecting bodies; pathological control
    // output is capped too. No mandatory index can raise this ceiling.
    // A section boundary keeps raw compiler text outside a cause from
    // impersonating its last label or child field.
    let controls = if summaries.is_empty() {
        String::new()
    } else {
        std::iter::once(annotation("[compiler text outside causes]"))
            .chain(summaries.iter().map(|row| literal(row)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let controls_budget = budget / 4;
    let controls = if joined_cost(&controls) <= controls_budget {
        controls
    } else {
        bound_compiler_view(controls, controls_budget)
    };
    let suffix = format!(
        "{}\n{PAGE_HINT}",
        omitted_line(errors.len() + warning_views.len())
    );
    let mut header = format!(
        "rust: {error_count}, {warning_count}; shown {parsed_errors} of {parsed_errors} errors, {parsed_warnings} of {parsed_warnings} warnings"
    );
    header.push_str(&grouping_summary);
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
    let selected_errors = select_blocks(&errors, &error_counts, &error_locations, available, true);
    available = selected_errors.remaining;
    // Warnings follow errors. With errors present, retain at most ten warning
    // locations and count every other parsed warning in the header.
    let selected_warnings = select_blocks(
        &warning_views,
        &warning_occurrences,
        &warning_locations,
        available,
        parsed_errors == 0,
    );
    let shown_errors: usize = selected_errors
        .shown
        .iter()
        .zip(&error_counts)
        .filter_map(|(shown, count)| shown.then_some(count))
        .sum();
    let shown_warnings: usize = selected_warnings
        .shown
        .iter()
        .zip(&warning_counts)
        .filter_map(|(shown, count)| shown.then_some(count))
        .sum();
    let mut summary = format!(
        "rust: {error_count}, {warning_count}; shown {shown_errors} of {parsed_errors} errors, {shown_warnings} of {parsed_warnings} warnings"
    );
    summary.push_str(&grouping_summary);
    if parsed_errors > 0 && parsed_warnings > 0 {
        summary.push_str(&format!(" (warning cap {WARNING_LOCATION_CAP}: {shown_warnings} listed by location, {} counted)", parsed_warnings.saturating_sub(shown_warnings)));
    }
    if selected_errors.shortened > 0 || selected_errors.indexed > 0 || selected_errors.omitted > 0 {
        summary.push_str(&format!("; {} blocks shortened; {} error bodies omitted (headline/location index retained for {})", selected_errors.shortened, error_counts.iter().sum::<usize>().saturating_sub(shown_errors), selected_errors.indexed));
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
    let omitted: usize = selected_errors
        .views
        .iter()
        .zip(&error_counts)
        .chain(selected_warnings.views.iter().zip(&warning_counts))
        .filter_map(|(view, count)| view.is_none().then_some(count))
        .sum();
    let grouped_locations_omitted = grouped.merged > 0
        && (shown_errors < error_counts.iter().sum::<usize>() || shown_warnings < parsed_warnings);
    let mut lines = vec![annotation(summary)];
    let mut views: Vec<_> = selected_errors
        .views
        .into_iter()
        .chain(selected_warnings.views)
        .collect();
    warning_children.truncate(warning_views.len());
    error_children.extend(warning_children);
    share_policy_children(&mut views, &error_children);
    lines.extend(views.into_iter().flatten());
    if !controls.is_empty() {
        lines.push(controls);
    }
    if omitted > 0 {
        lines.push(omitted_line(omitted));
    }
    if omitted > 0 || grouped_locations_omitted {
        lines.push(annotation(PAGE_HINT));
    }
    Some(RustView {
        text: bound_compiler_view(lines.join("\n"), budget),
        compact: compact && !has_policy_text,
        grouped: compact,
    })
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
            .any(|prefix| trimmed.starts_with(prefix))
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
    line_excerpt(line, budget, "failure body")
}

fn line_excerpt(line: &str, budget: usize, subject: &str) -> String {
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
        "{} [... {subject} shortened ...] {}",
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

struct FailureUnit {
    text: String,
    required: bool,
    important: bool,
    location: bool,
    owner_location: bool,
}

fn failure_units(detail: &str, owner: &str) -> Vec<FailureUnit> {
    fn push_value(value: &mut Vec<&str>, units: &mut Vec<FailureUnit>) {
        if !value.is_empty() {
            units.push(FailureUnit {
                text: value_block_excerpt(value, VALUE_BLOCK_BYTES),
                required: true,
                important: true,
                location: false,
                owner_location: false,
            });
            value.clear();
        }
    }
    let mut units = Vec::new();
    let mut value = Vec::new();
    let mut in_cause = false;
    let mut in_panic_message = false;
    let mut quoted_value = CargoValueQuoteState::default();
    let mut in_diagnostic = false;
    for line in detail.lines() {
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
        cargo_value_quote_state(line, &mut quoted_value);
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
            owner_location: cargo_panic_matches(line, owner),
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
fn compact_failures(
    parsed: &crate::test_summary::ParsedTestOutput,
    prior: &[String],
    parsed_failed: usize,
    budget: usize,
) -> String {
    let mut seen = HashSet::new();
    let mut in_cause = false;
    let common = prior
        .iter()
        .filter(|line| {
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            in_cause
                || line.starts_with("test result:")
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
    for (n, failure) in parsed.failures.iter().enumerate() {
        let mut body = Vec::new();
        if let Some(binary) = parsed.failure_binaries.get(n).and_then(Option::as_ref) {
            body.push(binary.clone());
        }
        body.push(format!("test {} ... FAILED", failure.name));
        let mut identity = body.clone();
        let mut context = Vec::new();
        let compiler_body = has_compiler_output(&failure.detail);
        let mut optional_available = FAILURE_BODY_BYTES;
        let mut required_available = FAILURE_BODY_BYTES;
        let mut body_omitted = 0;
        let units = failure_units(&failure.detail, &failure.name);
        let primary = units
            .iter()
            .position(|unit| unit.owner_location)
            .or_else(|| units.iter().position(|unit| unit.location));
        if let Some(primary) = primary {
            // A printed sibling panic stays context. The owning test's named
            // panic earns the primary location when the capture contains it.
            identity.push(units[primary].text.clone());
            body.push(units[primary].text.clone());
        }
        for (n, unit) in units.into_iter().enumerate() {
            if Some(n) == primary {
                continue;
            }
            let cost = joined_cost(&unit.text);
            if unit.required {
                context.push(unit.text.clone());
                if cost <= required_available {
                    required_available -= cost;
                    body.push(unit.text);
                } else {
                    body_omitted += 1;
                }
            } else if cost <= optional_available && (!compiler_body || unit.important) {
                optional_available -= cost;
                body.push(unit.text);
            }
        }
        if body_omitted > 0 {
            body.push(omitted_repair_lines(body_omitted));
        }
        bodies.push(body.join("\n"));
        identities.push(identity);
        contexts.push(context);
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
            let index = failure_index(&identities[n], &contexts[n], cap);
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

/// Cargo/libtest only. Other test frameworks keep their existing adapter.
pub(crate) fn reduce_libtest(input: &str, budget: usize) -> Option<String> {
    reduce_libtest_view(input, budget).map(|view| view.text)
}

pub(crate) fn reduce_libtest_view(input: &str, budget: usize) -> Option<RustView> {
    if !input.lines().any(|line| {
        line.starts_with("test ")
            || line == "failures:"
            || crate::test_summary::cargo_suite_start(line.trim_start())
            || crate::test_summary::cargo_suite_launch(line.trim_start())
            || line.trim_start().starts_with("Doc-tests ")
            || line.trim_start().starts_with("test result: ")
    }) {
        return None;
    }
    let parsed = parse_cargo(input)?;
    let source_rows: Vec<_> = input.lines().collect();
    let message_rows = rust_diagnostic_group::human_message_rows(&source_rows);
    let source_location_after = source_locations_after_messages(&source_rows, &message_rows);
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
    for (row, ((line, in_detail), in_failure_name)) in input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
        .enumerate()
    {
        // Failure stdout is data, even when it quotes Cargo control lines.
        // Its owned detail is rendered below with its actual suite context.
        if *in_detail || message_rows[row] {
            continue;
        }
        if *in_failure_name {
            failure_names.push(line.to_owned());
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
            rerun.push(line.to_owned());
        } else {
            in_target_failures = cargo_targets_failed(line)
                || (in_target_failures
                    && (line.trim_start().starts_with('`') || line.trim().is_empty()));
            if in_target_failures && !line.trim().is_empty() {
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
    // Compiler output can precede tests or follow a completed suite when
    // Cargo is building another target. Failure stdout remains libtest-owned.
    let mut in_tests = false;
    let mut compiler_lines = Vec::new();
    let source_lines = input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
        .map(|((line, detail), name)| (line, *detail || *name))
        .enumerate();
    for (row, (line, in_failure_detail)) in source_lines {
        if !in_failure_detail && message_rows[row] {
            compiler_lines.push(line);
            continue;
        }
        if !in_failure_detail
            && (line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || line.starts_with("running "))
        {
            in_tests = true;
        }
        let span_next = source_location_after[row];
        let diagnostic = !in_failure_detail
            && (headline(line, span_next).is_some()
                || rust_diagnostic_group::cargo_diagnostic(line).is_some()
                || rust_diagnostic_group::cargo_summary(line).is_some());
        if !in_failure_detail
            && (diagnostic
                || line.trim_start() == "Caused by:"
                || line.trim_start().starts_with("error: could not compile")
                || line.trim_start().starts_with("error: aborting due to "))
        {
            in_tests = false;
        }
        if !in_tests
            && !in_failure_detail
            && (diagnostic
                || (!cargo_targets_failed(line)
                    && !line.starts_with("error: test failed, to rerun pass")
                    && !line.starts_with("error: doctest failed, to rerun pass")))
        {
            compiler_lines.push(line);
        }
        if !in_failure_detail && line.starts_with("test result:") {
            in_tests = false;
        }
    }
    // Owned test output is data, even when it contains a complete rustc example.
    let compiler_output = compiler_lines.join("\n");
    let compiler_budget = if parsed.failures.is_empty() {
        budget.saturating_sub(512)
    } else {
        budget / 4
    };
    let compiler = reduce_compiler_with_budget(&compiler_output, compiler_budget, false);
    let compiler_cost = compiler.as_ref().map_or(0, |view| joined_cost(&view.text));
    let test_budget = budget.saturating_sub(compiler_cost);
    let mut controls = lines.clone();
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
            &compiler_output,
            compiler,
            compiler_budget,
            budget,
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
    if compiler.is_none() {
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
        &compiler_output,
        compiler,
        compiler_budget,
        budget,
    ))
}

fn finish_libtest(
    test: String,
    compiler_output: &str,
    compiler: Option<RustView>,
    compiler_budget: usize,
    budget: usize,
) -> RustView {
    // A small test section must not leave most of a mixed capture's budget
    // idle. Reclaim its unused reservation for complete compiler bodies in
    // one further linear pass, rather than repeatedly shrinking/rejoining.
    let available = budget.saturating_sub(joined_cost(&test));
    let compiler = compiler.map(|previous| {
        if available > compiler_budget && joined_cost(compiler_output) > compiler_budget {
            reduce_compiler_with_budget(compiler_output, available, false).unwrap_or(previous)
        } else {
            previous
        }
    });
    RustView {
        grouped: compiler.as_ref().is_some_and(|view| view.grouped),
        compact: compiler.as_ref().is_some_and(|view| view.compact),
        text: bound_view(
            combine_test_compiler(test, compiler.as_ref().map(|view| view.text.as_str())),
            budget,
        ),
    }
}

fn combine_test_compiler(test: String, compiler: Option<&str>) -> String {
    let Some(compiler) = compiler else {
        return test;
    };
    let (header, rest) = test.split_once('\n').unwrap_or((&test, ""));
    if rest.is_empty() {
        format!("{header}\n{compiler}")
    } else {
        format!("{header}\n{compiler}\n{rest}")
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
}
