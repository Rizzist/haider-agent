//! Loss-aware presentation of Rust diagnostics and libtest failures.
//! For process captures, the complete secret-redacted output remains pageable through `task_output`.

use super::{escaped_prefix_end, escaped_suffix_start};
use crate::provider_request_text_projection_bytes;
use crate::rust_compact::{
    annotation, decode_field, decode_row, fields as compact_fields, literal,
};
use crate::rust_diagnostic_group::{self, Diagnostic, Level};
use std::collections::HashMap;
use std::io::{self, Write};

const WARNING_LOCATION_CAP: usize = 10;
const COMPLETE_WARNING_OVERHEAD_BYTES: usize = 2048;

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
fn share_policy_children(
    views: &mut [Option<String>],
    children: &[Option<SharedChildren>],
) -> bool {
    let mut shared = false;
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
        shared = true;
    }
    shared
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
    pub reorders_errors: bool,
    pub shares_children: bool,
    pub requires_raw_warnings: bool,
    pub compact: bool,
    // Recognition precedes the small-capture verbatim retention choice.
    pub grouped: bool,
}

pub(crate) fn reduce_compiler_view(input: &str, budget: usize) -> Option<RustView> {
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
    if blocks.is_empty()
        && !cargo_failed
        && generated_warnings == 0
        && reported_warnings == 0
        && !warnings_overflow
    {
        return None;
    }
    let reorders_errors = blocks
        .windows(2)
        .any(|pair| pair[0].level == Level::Warning && pair[1].level == Level::Error);
    let parsed_errors = blocks.iter().filter(|b| b.level == Level::Error).count();
    let parsed_warnings = blocks.len() - parsed_errors;
    // Singleton JSON keeps the wave's original source rendering.
    if json_diagnostics == 1 && blocks.len() == 1 {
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
    let complete_warning_context = !structured_json
        && grouped.merged > 0
        && errors.len() == 1
        && parsed_warnings > 0
        && parsed_warnings <= WARNING_LOCATION_CAP
        && input.len() > crate::shell::PROCESS_INLINE_RETENTION_BYTES
        && !grouped_warning_sites
        && provider_request_text_projection_bytes(input)
            .saturating_add(COMPLETE_WARNING_OVERHEAD_BYTES)
            <= budget;
    let warning_spans = warning_span_count(&warnings);
    let complete_warning_bodies = complete_warning_context && warning_spans <= WARNING_LOCATION_CAP;
    // A fitting mixed capture must retain all warning repair text. When that
    // needs more pointers than the compact view allows, use its original text.
    let requires_raw_warnings = complete_warning_context && warning_spans > WARNING_LOCATION_CAP;
    let compact = structured_json
        || (duplicates > 0 && input.len() > crate::shell::PROCESS_INLINE_RETENTION_BYTES)
        || (grouped.merged > 0
            && (budget == 0
                || warnings.is_empty()
                || input.len() <= crate::shell::PROCESS_INLINE_RETENTION_BYTES
                || grouped_warning_sites
                || complete_warning_bodies));
    let mut warning_bodies_elided = false;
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
            warning_bodies_elided |= view != *text;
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
    let shares_children = share_policy_children(&mut views, &error_children);
    lines.extend(views.into_iter().flatten());
    if !controls.is_empty() {
        lines.push(controls);
    }
    if omitted > 0 {
        lines.push(omitted_line(omitted));
    }
    let warning_details_omitted = warning_bodies_elided || shown_warnings < parsed_warnings;
    if omitted > 0
        || grouped_locations_omitted
        || warning_details_omitted
        || selected_errors.indexed > 0
        || selected_errors.shortened > 0
        || selected_warnings.indexed > 0
        || selected_warnings.shortened > 0
    {
        lines.push(annotation(PAGE_HINT));
    }
    Some(RustView {
        reorders_errors,
        shares_children,
        requires_raw_warnings,
        text: bound_compiler_view(lines.join("\n"), budget),
        compact: compact && !has_policy_text,
        grouped: compact,
    })
}

/// Recognizes Rust grouping input without selecting the shell output route.
pub(super) fn has_grouping_cues(input: &str) -> bool {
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
// grouping presentation when Rust-style headers or lint notes form a cause group;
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
