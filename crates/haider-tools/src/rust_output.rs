//! Loss-aware presentation of Rust diagnostics and libtest failures.
//! For process captures, the complete secret-redacted output remains pageable through `task_output`.

use crate::provider_request_text_projection_bytes;
use crate::test_summary::parse_cargo;
use std::collections::HashSet;

const WARNING_LOCATION_CAP: usize = 10;
const FAILURE_BODY_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Error,
    Warning,
}

struct Diagnostic {
    level: Level,
    text: String,
}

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
        || cargo_warning_summary(line);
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

fn shrink_largest_diagnostic(
    original: &[String],
    views: &mut [String],
    modes: &mut [u8],
    budget: usize,
) -> bool {
    let Some(index) = views
        .iter()
        .enumerate()
        .filter(|(index, _)| modes[*index] < 2)
        .max_by_key(|(_, text)| provider_request_text_projection_bytes(text))
        .map(|(index, _)| index)
    else {
        return false;
    };
    let shortened = shortened_diagnostic(&original[index], (budget / 4).min(8192));
    if modes[index] == 0 && shortened.len() < views[index].len() {
        views[index] = shortened;
        modes[index] = 1;
    } else {
        views[index] = diagnostic_index(&original[index]);
        modes[index] = 2;
    }
    true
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
pub(crate) fn reduce_compiler(input: &str, budget: usize) -> Option<String> {
    reduce_compiler_with_budget(input, budget, true)
}

fn reduce_compiler_with_budget(input: &str, budget: usize, retain_unknown: bool) -> Option<String> {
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
    let mut lines = input.split('\n').peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        // `compile_error!` and macro diagnostics can contain the exact text
        // of a Cargo control banner. Its following span identifies the block.
        let source_location_next = lines.peek().is_some_and(|next| {
            next.trim_start().starts_with("-->") || next.trim_start().starts_with(":::")
        });
        if let Some(next) = headline(line, source_location_next) {
            finish_block(&mut block, &mut blocks, level);
            level = Some(next);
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
    if blocks.is_empty() && !cargo_failed && generated_warnings == 0 {
        return None;
    }
    let parsed_errors = blocks.iter().filter(|b| b.level == Level::Error).count();
    let parsed_warnings = blocks.len() - parsed_errors;
    let mut seen = HashSet::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut duplicates = 0;
    let mut seen_boilerplate = HashSet::new();
    for block in blocks {
        let lint = block
            .text
            .lines()
            .find_map(|line| {
                line.split_once("https://rust-lang.github.io/rust-clippy/")
                    .map(|(_, lint)| lint.to_owned())
            })
            .unwrap_or_else(|| block.text.lines().next().unwrap_or_default().to_owned());
        if !seen.insert(block.text.clone()) {
            duplicates += 1;
        } else {
            // Dedupe on the original whole block, before selectively removing
            // repeated Clippy policy boilerplate from the display.
            let text = block
                .text
                .split('\n')
                .filter(|line| {
                    !boilerplate(line)
                        || seen_boilerplate.insert((lint.clone(), line.trim_start().to_owned()))
                })
                .collect::<Vec<_>>()
                .join("\n");
            if block.level == Level::Error {
                errors.push(text);
            } else {
                warnings.push(text);
            }
        }
    }
    let mut error_views = errors.clone();
    // 0 = complete, 1 = shortened, 2 = index only. Shrink the largest body
    // first so an oversized early diagnostic cannot evict small later errors.
    let mut error_modes = vec![0_u8; errors.len()];
    let mut shown_errors = errors.len();
    let mut warning_views = warnings.clone();
    let mut warning_modes = vec![0_u8; warnings.len()];
    let mut shown_warnings = warnings.len().min(if parsed_errors > 0 {
        WARNING_LOCATION_CAP
    } else {
        usize::MAX
    });
    let mut summary;
    let mut result;
    loop {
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
        summary = format!(
            "rust: {error_count}, {warning_count}; shown {shown_errors} of {parsed_errors} errors, {shown_warnings} of {parsed_warnings} warnings"
        );
        if parsed_errors > 0 && parsed_warnings > 0 {
            summary.push_str(&format!(
                " (warning cap {WARNING_LOCATION_CAP}: {shown_warnings} listed by location, {} counted)",
                parsed_warnings.saturating_sub(shown_warnings)
            ));
        }
        let shortened = error_modes.iter().filter(|mode| **mode == 1).count();
        let indexed = error_modes.iter().filter(|mode| **mode == 2).count();
        if shortened > 0 || indexed > 0 {
            summary.push_str(&format!("; {shortened} blocks shortened; {indexed} error bodies omitted (headline/location index retained)"));
        }
        let shortened_warnings = warning_modes.iter().filter(|mode| **mode == 1).count();
        let indexed_warnings = warning_modes.iter().filter(|mode| **mode == 2).count();
        if shortened_warnings > 0 || indexed_warnings > 0 {
            summary.push_str(&format!("; {shortened_warnings} warning blocks shortened; {indexed_warnings} warning bodies omitted (headline/location index retained)"));
        }
        if duplicates > 0 {
            summary.push_str(&format!(
                "; {duplicates} identical duplicate blocks removed"
            ));
        }
        if shown_errors == parsed_errors
            && shown_warnings == parsed_warnings
            && shortened == 0
            && indexed == 0
            && shortened_warnings == 0
            && indexed_warnings == 0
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
        let mut lines = vec![summary.clone()];
        lines.extend(error_views.iter().cloned());
        if parsed_errors > 0 {
            lines.extend(
                warnings
                    .iter()
                    .take(shown_warnings)
                    .map(|warning| warning_location(warning)),
            );
        } else {
            lines.extend(warning_views.iter().cloned());
        }
        lines.extend(summaries.iter().cloned());
        result = lines.join("\n");
        if provider_request_text_projection_bytes(&result) <= budget {
            break;
        }
        if parsed_errors > 0 && shown_warnings > 0 {
            shown_warnings -= 1;
        } else if shrink_largest_diagnostic(&errors, &mut error_views, &mut error_modes, budget) {
            shown_errors = error_modes.iter().filter(|mode| **mode < 2).count();
        } else if parsed_errors == 0
            && shrink_largest_diagnostic(&warnings, &mut warning_views, &mut warning_modes, budget)
        {
            shown_warnings = warning_modes.iter().filter(|mode| **mode < 2).count();
        } else {
            // The mandatory index is a floor. It must never be dropped or
            // split by a byte-level cap, even under an unusually small budget.
            break;
        }
    }
    Some(result)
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

fn test_identity(line: &str, failure_names: &[String]) -> bool {
    [
        "cargo test:",
        "test ",
        "---- ",
        "failures:",
        "test result:",
        "error: ",
    ]
    .iter()
    .any(|prefix| line.starts_with(*prefix))
        || line.trim_start().starts_with("Running ")
        || line.trim_start().starts_with("Doc-tests ")
        || line.contains("panicked at ")
        || failure_names.iter().any(|name| name == line)
}

fn failure_line_excerpt(line: &str, budget: usize) -> String {
    if provider_request_text_projection_bytes(line) <= budget {
        return line.to_owned();
    }
    // A single assertion value can itself exceed the preview. Keep its label
    // and both ends, disclosing the body omission rather than losing a name.
    let half = budget / 4;
    let head = line.floor_char_boundary(half.min(line.len()));
    let tail = line.ceil_char_boundary(line.len().saturating_sub(half));
    format!(
        "{} [... failure body shortened ...] {}",
        &line[..head],
        &line[tail..]
    )
}

/// One identity/location/value index per failure, without the three redundant
/// copies of each name in libtest. Whole-line body selection never lets the
/// generic cap cut a panic or assertion in half.
fn compact_failures(
    failures: &[crate::test_summary::TestFailure],
    prior: &[String],
    parsed_failed: usize,
    budget: usize,
) -> String {
    let mut common = prior
        .iter()
        .filter(|line| {
            line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || line.starts_with("test result:")
                || line.starts_with("error: ")
                || line.contains("has been running for over ")
                || line.trim_start().starts_with('`')
        })
        .cloned()
        .collect::<Vec<_>>();
    common.dedup();
    let mut entries = Vec::new();
    for failure in failures {
        let mut in_value = false;
        let mut body = vec![(format!("test {} ... FAILED", failure.name), true)];
        for line in failure
            .detail
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            let trimmed = line.trim_start();
            if trimmed.starts_with("left:") || trimmed.starts_with("right:") {
                in_value = true;
            } else if !line.starts_with(char::is_whitespace) {
                in_value = false;
            }
            let required = in_value
                || line.contains("panicked at ")
                || line.contains("test did not panic as expected")
                || line.contains("panic message:")
                || line.contains("expected substring:")
                || line.trim_start().starts_with("Running ");
            body.push((line.to_owned(), required));
        }
        entries.push(body);
    }
    // Reserve the truthful accounting header before filling optional bodies.
    let required_bytes = entries
        .iter()
        .flatten()
        .filter(|(_, required)| *required)
        .map(|(line, _)| provider_request_text_projection_bytes(line) + 2)
        .sum::<usize>();
    let mut available = budget.saturating_sub(
        512 + provider_request_text_projection_bytes(&common.join("\n")) + required_bytes,
    );
    let mut complete_bodies = 0;
    let mut blocks = Vec::new();
    for body in entries {
        let cost = body
            .iter()
            .filter(|(_, required)| !*required)
            .map(|(line, _)| provider_request_text_projection_bytes(line) + 2)
            .sum::<usize>();
        let complete = cost <= available;
        if complete {
            available -= cost;
            complete_bodies += 1;
        }
        blocks.push(
            body.into_iter()
                .filter(|(_, required)| complete || *required)
                .map(|(line, _)| line)
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let header = prior.first().map_or("cargo test:", String::as_str);
    let header = header.split(" — ").next().unwrap_or(header);
    let mut result = vec![format!(
        "{header} — {parsed_failed} failing names indexed; bodies shown for {complete_bodies} of {} (remaining bodies shortened; name, panic location and assertion values retained)",
        failures.len()
    )];
    result.extend(blocks);
    result.extend(common);
    result.join("\n")
}

/// Cargo/libtest only. Other test frameworks keep their existing adapter.
pub(crate) fn reduce_libtest(input: &str, budget: usize) -> Option<String> {
    if !input.lines().any(|line| {
        line.starts_with("test ")
            || line.starts_with("running ") && (line.ends_with(" tests") || line.ends_with(" test"))
            || line.trim_start().starts_with("Doc-tests ")
            || line.trim_start().starts_with("test result: ")
    }) {
        return None;
    }
    let parsed = parse_cargo(input)?;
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
    let mut in_failure_names = false;
    let mut pending_failure_names = false;
    let mut failure_names = Vec::new();
    let mut in_panic_message = false;
    let mut cause_lines = Vec::new();
    let mut in_cause = false;
    for line in input.lines() {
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
                || (in_target_failures && line.trim_start().starts_with('`'));
            if in_target_failures {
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
        if line == "failures:" {
            pending_failure_names = true;
            in_failure_names = false;
        } else if pending_failure_names && !line.trim().is_empty() {
            in_failure_names = line.starts_with("    ") && !line.trim_start().starts_with("---- ");
            pending_failure_names = false;
        }
        if in_failure_names {
            if line.starts_with("    ") && !line.trim().is_empty() {
                failure_names.push(line.to_owned());
            } else if !line.trim().is_empty() {
                in_failure_names = false;
            }
        }
    }
    if binary_failed && let Some(header) = current_binary {
        running.push(header);
    }
    let parsed_failed = failed_lines.len().max(parsed.failures.len());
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
    let mut in_failure_detail = false;
    let mut source_lines = input.lines().peekable();
    while let Some(line) = source_lines.next() {
        if line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ")
            || line.starts_with("running ")
        {
            in_tests = true;
            in_failure_detail = false;
        }
        if line.starts_with("---- ") && line.ends_with(" ----") {
            in_failure_detail = true;
        } else if line == "failures:" {
            in_failure_detail = false;
        }
        let span_next = source_lines.peek().is_some_and(|next| {
            next.trim_start().starts_with("-->") || next.trim_start().starts_with(":::")
        });
        let diagnostic = !in_failure_detail && headline(line, span_next).is_some();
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
        if line.starts_with("test result:") {
            in_tests = false;
        }
    }
    let mut compiler_output = compiler_lines.join("\n");
    lines.extend(running);
    lines.extend(failed_lines);
    if failure_names.is_empty() && input.lines().any(|line| line == "failures:") {
        lines.push("failures:".to_owned());
    }
    for failure in &parsed.failures {
        if failure.detail.is_empty() {
            continue;
        }
        let compiler_body = has_compiler_output(&failure.detail);
        if compiler_body {
            compiler_output.push('\n');
            compiler_output.push_str(&failure.detail);
        }
        let mut body_budget = FAILURE_BODY_BYTES;
        let mut in_panic_message = false;
        let mut in_cause = false;
        lines.push(format!("---- {} stdout ----", failure.name));
        for line in failure.detail.lines() {
            if line.trim().is_empty() {
                in_panic_message = false;
                continue;
            }
            let panic_message = in_panic_message;
            in_panic_message |= line.contains("panicked at ");
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            if important_test_line(line)
                || in_cause
                || panic_message
                || (!compiler_body && line.len() <= body_budget)
            {
                lines.push(line.to_owned());
                body_budget = body_budget.saturating_sub(line.len() + 1);
            }
        }
    }
    for line in &important {
        if !lines.contains(line) {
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
    // All names and key panic lines outrank optional per-failure context.
    // The caller's semantic marker remains outside this whole-line selection.
    let mut output = lines.join("\n");
    if provider_request_text_projection_bytes(&output) > budget {
        lines.retain(|line| {
            [
                "cargo test:",
                "test ",
                "---- ",
                "failures:",
                "test result:",
                "error: test failed",
                "error: doctest failed",
                "error: ",
            ]
            .iter()
            .any(|prefix| line.starts_with(*prefix))
                || line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || important_test_line(line)
                || important.contains(line)
                || failure_names.contains(line)
        });
        output = lines.join("\n");
    }
    for line_budget in [1024, 512, 256, 128] {
        if provider_request_text_projection_bytes(&output) <= budget {
            break;
        }
        for line in &mut lines {
            if !test_identity(line, &failure_names) {
                *line = failure_line_excerpt(line, line_budget);
            }
        }
        output = lines.join("\n");
    }
    if provider_request_text_projection_bytes(&output) > budget {
        output = compact_failures(&parsed.failures, &lines, parsed_failed, budget);
        lines = output.lines().map(str::to_owned).collect();
    }
    let compiler_budget =
        budget.saturating_sub(provider_request_text_projection_bytes(&output) + 2);
    if let Some(compiler) = reduce_compiler_with_budget(&compiler_output, compiler_budget, false) {
        let mut combined = vec![lines.remove(0), compiler];
        combined.extend(lines);
        output = combined.join("\n");
    } else {
        for line in cause_lines {
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        output = lines.join("\n");
    }
    Some(output)
}
