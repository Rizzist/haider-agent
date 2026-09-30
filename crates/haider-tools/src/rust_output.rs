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
    .any(|prefix| line.starts_with(*prefix));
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

fn cargo_warning_summary(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("warning: `")
        && line.contains(" generated ")
        && reported_count(line, "warnings").is_some()
}

fn progress(line: &str) -> bool {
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
    let mut shown_errors = errors.len();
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
        if duplicates > 0 {
            summary.push_str(&format!(
                "; {duplicates} identical duplicate blocks removed"
            ));
        }
        if shown_errors == parsed_errors
            && shown_warnings == parsed_warnings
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
        lines.extend(errors.iter().take(shown_errors).cloned());
        lines.extend(warnings.iter().take(shown_warnings).map(|warning| {
            if parsed_errors > 0 {
                warning_location(warning)
            } else {
                warning.clone()
            }
        }));
        lines.extend(summaries.iter().cloned());
        result = lines.join("\n");
        if provider_request_text_projection_bytes(&result) <= budget {
            break;
        }
        if shown_warnings > 0 {
            shown_warnings -= 1;
        } else if shown_errors > 0 {
            shown_errors -= 1;
        } else {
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
    let mut running = Vec::new();
    let mut current_binary = None;
    let mut binary_failed = false;
    let mut in_failure_names = false;
    let mut pending_failure_names = false;
    let mut failure_names = Vec::new();
    let mut in_panic_message = false;
    for line in input.lines() {
        let trimmed = line.trim_start();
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
        } else if line.starts_with("error: ")
            || (cargo_errors
                .last()
                .is_some_and(|previous| previous.starts_with("error: "))
                && line.starts_with("    `-p "))
        {
            cargo_errors.push(line.to_owned());
        }
        if (important_test_line(line) && !progress(line) && !trimmed.starts_with("Doc-tests "))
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
            format!("all {} failures shown", counts.failed)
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
    let mut compiler_output = input
        .lines()
        .filter(|line| {
            if line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || line.starts_with("running ")
            {
                in_tests = true;
            }
            let keep = !in_tests;
            if line.starts_with("test result:") {
                in_tests = false;
            }
            keep
        })
        .collect::<Vec<_>>()
        .join("\n");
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
        lines.push(format!("---- {} stdout ----", failure.name));
        for line in failure.detail.lines() {
            if line.trim().is_empty() {
                in_panic_message = false;
                continue;
            }
            let panic_message = in_panic_message;
            in_panic_message |= line.contains("panicked at ");
            if important_test_line(line)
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
    let compiler_budget =
        budget.saturating_sub(provider_request_text_projection_bytes(&output) + 2);
    if let Some(compiler) = reduce_compiler_with_budget(&compiler_output, compiler_budget, false) {
        let mut combined = vec![lines.remove(0), compiler];
        combined.extend(lines);
        output = combined.join("\n");
    }
    Some(output)
}
