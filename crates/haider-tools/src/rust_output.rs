//! Loss-aware presentation of Rust diagnostics and libtest failures.
//! For process captures, the complete secret-redacted output remains pageable through `task_output`.

use crate::provider_request_text_projection_bytes;
use crate::test_summary::parse_cargo;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

mod group_render;
pub(crate) mod source_render;

const FAILURE_BODY_BYTES: usize = 4096;
const TEST_CARGO_CONTEXT_BYTES: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Error,
    Warning,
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

/// Matches the process adapter's content route for Rust compiler output.
pub(crate) fn has_compiler_output(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.contains("error[")
        || lower.contains("could not compile")
        || (lower.contains("error:") && input.contains(" --> "))
        || (lower.contains("warning:") && input.contains(".rs:") && input.contains(" --> "))
}

/// Returns `None` when no Rust diagnostic was parsed.
// Retained as the reducer hook shared with the dependent Rust diagnostic lanes.
// Shell presentation applies its wave attribution guard before using grouping.
#[allow(dead_code)]
pub(crate) fn reduce_compiler(input: &str, budget: usize) -> Option<String> {
    group_render::reduce_compiler(input, budget)
}

pub(crate) fn has_grouping_cues(input: &str) -> bool {
    group_render::has_grouping_cues(input)
}

/// Presentation only: ownership and routing remain with the wave parser.
pub(crate) fn diagnostic_groups(
    input: &str,
    budget: usize,
    raw_budget: usize,
) -> Option<(String, bool)> {
    // Test sections can print arbitrary diagnostics. The wave owns those bytes;
    // grouping must not turn them into compiler facts or change failure owners.
    // Without a final tally the wave can still recognize test framing. Keep
    // that presentation rather than grouping examples printed by a test.
    // Compiler message continuations remain literal data, including banners.
    if input
        .lines()
        .any(|line| crate::shell::has_test_framing(line.trim_start()))
    {
        let rows: Vec<_> = input.lines().collect();
        let messages = crate::rust_diagnostic_group::human_message_rows(&rows);
        if rows
            .iter()
            .zip(messages)
            .any(|(line, message)| !message && crate::shell::has_test_framing(line.trim_start()))
        {
            return None;
        }
    }
    if crate::summarize_test_output(input).format != crate::TestOutputFormat::Unknown {
        return None;
    }
    if provider_request_text_projection_bytes(input) <= raw_budget
        && crate::rust_diagnostic_group::has_ambiguous_json(input)
    {
        return None;
    }
    let view = group_render::reduce_compiler_view(input, budget)?;
    if view.requires_raw_warnings {
        return None;
    }
    (view.compact || view.grouped || view.reorders_errors || view.shares_children)
        .then_some((view.text, view.compact))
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

fn omitted_repair_lines(count: usize) -> String {
    format!("[... {count} more repair lines for this failure; page with task_output ...]")
}

/// Identity lines plus the leading repair context that fits `cap`, with a
/// counted marker for the rest. Costs add exactly: each piece's quotes pay
/// for the escaped newline that joins it.
#[cfg(test)]
fn failure_index(identity: &[String], context: &[String], cap: usize) -> String {
    let identity = identity
        .iter()
        .cloned()
        .map(crate::output_text::OutputText::generated)
        .collect::<Vec<_>>();
    let context = context
        .iter()
        .cloned()
        .map(crate::output_text::OutputText::generated)
        .collect::<Vec<_>>();
    source_render::failure_index(&identity, &context, cap).text
}

/// One identity/location/value index per failure, without the three redundant
/// copies of each name in libtest. Whole-line body selection never lets the
/// generic cap cut a panic or assertion in half.
#[cfg(test)]
fn compact_failures(
    parsed: &crate::test_summary::ParsedTestOutput,
    prior: &[String],
    parsed_failed: usize,
    budget: usize,
) -> String {
    let prior = prior
        .iter()
        .cloned()
        .map(crate::output_text::OutputText::generated)
        .collect::<Vec<_>>();
    source_render::compact_failures(parsed, &prior, parsed_failed, budget).text
}

/// Cargo-level text in a test command is always verbatim, never a parsed
/// compiler diagnostic or total. Only the frozen wave attribution parse labels
/// report bodies; printed control banners cannot enable compiler parsing.
#[cfg(test)]
fn cargo_context_for_test_output(input: &str, budget: usize) -> Option<String> {
    source_render::cargo_context_for_test_output(
        &crate::output_text::OutputText::source(input),
        budget,
    )
    .map(|view| view.text)
}

#[cfg(test)]
fn cargo_outside_test_reports(
    input: &str,
    parsed: &crate::test_summary::ParsedTestOutput,
) -> String {
    source_render::cargo_outside_test_reports(
        &crate::output_text::OutputText::source(input),
        parsed,
    )
    .text
}

/// Test presentation. Attribution is Cargo/libtest only; unknown output is verbatim.
pub(crate) fn reduce_libtest(input: &str, budget: usize) -> Option<String> {
    source_render::reduce_libtest(&crate::output_text::OutputText::source(input), budget)
        .map(|view| view.text)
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
    fn representative_capture_test_context_retains_cargo_text_without_parsing_counts() {
        check_capture_test_context(true);
    }

    #[test]
    #[ignore = "heavy: every stored capture through the Cargo-context renderer"]
    fn every_capture_test_context_retains_cargo_text_without_parsing_counts() {
        check_capture_test_context(false);
    }

    fn check_capture_test_context(sampled: bool) {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/subset_wave_captures/manifest.json"
        ))
        .expect("capture manifest");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let captures = manifest["captures"].as_array().expect("captures");
        // The manifest repeats captures across finding families. Render each
        // exact input once, while retaining every per-capture assertion below.
        let mut rendered = std::collections::HashMap::new();
        let mut groups = std::collections::HashSet::new();
        let mut checked = 0;
        for capture in captures {
            let raw = std::fs::read_to_string(root.join(capture["raw"].as_str().expect("path")))
                .expect("raw");
            let raw = crate::shell::strip_ansi(&raw);
            // Keep both renderer branches and LF/CRLF for each fixture family
            // in the default suite. The heavy run checks every manifest entry.
            let family = std::path::Path::new(capture["raw"].as_str().expect("path"))
                .parent()
                .expect("fixture family")
                .to_owned();
            if sampled && !groups.insert((family, raw.len() < 2048, raw.contains("\r\n"))) {
                continue;
            }
            let text = rendered.entry(raw.clone()).or_insert_with(|| {
                parse_cargo(&raw)?;
                Some(if raw.len() < 2048 {
                    // This assertion exercises a known test command. The wave
                    // parser can also read a summary quoted by a compiler error.
                    crate::reduce_tool_output("test_run", &raw, true).text
                } else {
                    cargo_context_for_test_output(&raw, 65_536).unwrap_or_default()
                })
            });
            let Some(text) = text else {
                continue;
            };
            checked += 1;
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
        if sampled {
            assert!(groups.len() >= 80, "fixture families and renderer variants");
            assert!(checked >= 20, "rendered Cargo contexts");
        }
        eprintln!(
            "Cargo-context captures checked: {checked}; default groups: {}",
            groups.len()
        );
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
