//! Deterministic test-output summarization for the `test_run` tool.
//!
//! The summarizer is a pure function over the COMPLETE secret-redacted
//! capture (the same single redaction consumer every process result uses).
//! It recognizes well-known console formats through an extensible parser
//! table and NEVER fabricates counts: an unrecognized shape degrades to
//! `format = unknown` with the exit code and a bounded verbatim tail. The
//! renderer produces provider-facing text that is byte-identical across
//! sessions (AHRB row 63): its only capture pointer is the deterministic
//! conversation-local `cap:<call_id>` alias.

use crate::output_text::OutputText;
use crate::process::capture_paging_hint;
use crate::shell::{
    PROCESS_INLINE_RETENTION_BYTES, mark_text_elision_with_provider_budget, strip_ansi,
};
use haider_protocol::context::{elide_text_head_tail, provider_request_text_projection_bytes};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Foreground observation window for one `test_run` invocation. Real suites
/// routinely exceed the 60-second `process_exec` observation window; the point of the
/// affordance is one call per run.
pub const TEST_RUN_WALL_TIMEOUT_SECS: u64 = 600;
/// Combined-output termination threshold for `test_run`. Verbose suite logs
/// exceed the 1 MiB `process_exec` default without being abusive; the
/// process layer's hard 2 MiB ceiling is the honest upper bound.
pub const TEST_RUN_MAX_OUTPUT_BYTES: usize = crate::process::PROCESS_MAX_OUTPUT_BYTES;
/// Generous verbatim budget for the failing-test section of the summary.
pub const TEST_RUN_FAILURE_DETAIL_MAX_BYTES: usize = 12 * 1024;
/// Bounded verbatim window shown for unrecognized output.
pub const TEST_RUN_UNKNOWN_TAIL_MAX_BYTES: usize = 2 * 1024;
/// Cap on individually listed failing tests; the capture holds the rest.
pub const TEST_RUN_MAX_LISTED_FAILURES: usize = 50;

/// The `test_run` execution bounds: no default hard deadline and the wider
/// output limit above. Same broker, same policy, same capture pipeline.
#[must_use]
pub fn test_run_process_bounds() -> crate::ProcessBounds {
    crate::ProcessBounds {
        max_output_bytes: TEST_RUN_MAX_OUTPUT_BYTES,
        wall_timeout: std::time::Duration::MAX,
        ..Default::default()
    }
}

/// Recognized console formats, in detection order. Extending the affordance
/// to a new runner means adding a variant plus one `TestOutputParserSpec`
/// row — nothing else changes shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutputFormat {
    /// Rust libtest console (`cargo test` and compatible harnesses).
    CargoTest,
    /// pytest console.
    Pytest,
    /// `python -m unittest` console.
    PythonUnittest,
    /// Gradle test-task console (JUnit platform).
    GradleJunit,
    /// No recognized format: exit code + bounded tail, no counts.
    Unknown,
}

impl TestOutputFormat {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CargoTest => "cargo_test",
            Self::Pytest => "pytest",
            Self::PythonUnittest => "python_unittest",
            Self::GradleJunit => "gradle_junit",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
}

/// One failing test: its reported name and its VERBATIM per-test output
/// (already secret-redacted upstream; the summarizer only selects lines).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestFailure {
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunSummary {
    pub format: TestOutputFormat,
    /// `None` whenever the output carries no parseable aggregate counts —
    /// counts are parsed, never inferred from exit codes or failure lists.
    pub counts: Option<TestCounts>,
    pub failures: Vec<TestFailure>,
}

impl TestRunSummary {
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            format: TestOutputFormat::Unknown,
            counts: None,
            failures: Vec::new(),
        }
    }
}

pub(crate) struct ParsedTestOutput {
    pub(crate) failure_details: Vec<crate::output_text::OutputText>,
    pub(crate) failure_statuses: Vec<OutputText>,
    pub(crate) failure_headers: Vec<OutputText>,
    pub(crate) counts: Option<TestCounts>,
    pub(crate) failures: Vec<TestFailure>,
    pub(crate) failure_binaries: Vec<Option<String>>,
    pub(crate) detail_lines: Vec<bool>,
    pub(crate) failure_name_lines: Vec<bool>,
}

struct TestOutputParserSpec {
    format: TestOutputFormat,
    detect: fn(&str) -> bool,
    parse: fn(&str) -> Option<ParsedTestOutput>,
}

/// Detection order: most-specific banners first. Each parser must return
/// `None` rather than guess when its shape does not hold, so the summary
/// falls through to the honest `unknown` degradation.
const TEST_OUTPUT_PARSERS: &[TestOutputParserSpec] = &[
    TestOutputParserSpec {
        format: TestOutputFormat::CargoTest,
        detect: detect_cargo,
        parse: parse_cargo,
    },
    TestOutputParserSpec {
        format: TestOutputFormat::Pytest,
        detect: detect_pytest,
        parse: parse_pytest,
    },
    TestOutputParserSpec {
        format: TestOutputFormat::PythonUnittest,
        detect: detect_unittest,
        parse: parse_unittest,
    },
    TestOutputParserSpec {
        format: TestOutputFormat::GradleJunit,
        detect: detect_gradle,
        parse: parse_gradle,
    },
];

/// Summarizes one complete secret-redacted test transcript. Reapplying it to
/// the same bytes always produces an identical summary.
#[must_use]
pub fn summarize_test_output(output: &str) -> TestRunSummary {
    let stripped = strip_ansi(output);
    for spec in TEST_OUTPUT_PARSERS {
        if (spec.detect)(&stripped)
            && let Some(parsed) = (spec.parse)(&stripped)
        {
            return TestRunSummary {
                format: spec.format,
                counts: parsed.counts,
                failures: parsed.failures,
            };
        }
    }
    TestRunSummary::unknown()
}

// ---------------------------------------------------------------- cargo test

fn detect_cargo(output: &str) -> bool {
    output.lines().any(|line| {
        line.starts_with("test result: ") || line.trim_start().starts_with("test result: ")
    })
}

pub(crate) fn parse_cargo(output: &str) -> Option<ParsedTestOutput> {
    let source = crate::output_text::OutputText::source(output);
    let mut counts = TestCounts::default();
    let mut any_summary = false;
    for line in output.lines() {
        let Some(rest) = line.trim_start().strip_prefix("test result: ") else {
            continue;
        };
        // "FAILED. 2 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; …"
        let Some((_verdict, tallies)) = rest.split_once(". ") else {
            continue;
        };
        for part in tallies.split(';') {
            let mut words = part.split_whitespace();
            let Some(count) = words.next().and_then(|word| word.parse::<u64>().ok()) else {
                continue;
            };
            match words.next() {
                Some("passed") => counts.passed = counts.passed.saturating_add(count),
                Some("failed") => counts.failed = counts.failed.saturating_add(count),
                Some("ignored") => counts.ignored = counts.ignored.saturating_add(count),
                _ => {}
            }
        }
        any_summary = true;
    }
    if !any_summary {
        return None;
    }
    // Per-test verbatim blocks: `---- <name> stdout ----` up to the next
    // block header, the final `failures:` name list, or a suite summary.
    let mut detail_lines = vec![false; output.lines().count()];
    let mut details: Vec<(String, OutputText, OutputText)> = Vec::new();
    let mut current: Option<(String, Vec<&str>, OutputText)> = None;
    for (index, line) in output.lines().enumerate() {
        if let Some(inner) = line
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" ----"))
        {
            if let Some((name, block, header)) = current.take() {
                details.push((name, join_block(output, &source, &block), header));
            }
            let name = match inner.rsplit_once(' ') {
                Some((name, "stdout" | "stderr")) => name,
                _ => inner,
            };
            detail_lines[index] = true;
            let header = if inner.ends_with(" stdout") {
                join_block(output, &source, &[line])
            } else {
                OutputText::generated(format!("---- {name} stdout ----"))
            };
            current = Some((name.to_owned(), Vec::new(), header));
            continue;
        }
        if line == "failures:" || line.starts_with("test result: ") {
            if let Some((name, block, header)) = current.take() {
                details.push((name, join_block(output, &source, &block), header));
            }
            continue;
        }
        if let Some((_, block, _)) = current.as_mut() {
            detail_lines[index] = true;
            block.push(line);
        }
    }
    if let Some((name, block, header)) = current.take() {
        details.push((name, join_block(output, &source, &block), header));
    }
    let mut failures = Vec::new();
    let mut failure_details = Vec::new();
    let mut failure_statuses = Vec::new();
    let mut failure_headers = Vec::new();
    for line in output.lines() {
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            let report = details.iter().find(|(candidate, _, _)| candidate == name);
            let detail = report
                .map(|(_, detail, _)| detail.clone())
                .unwrap_or_default();
            let old = failures.len();
            push_unique_failure(&mut failures, &mut failure_details, name.to_owned(), detail);
            if failures.len() > old {
                failure_statuses.push(join_block(output, &source, &[line]));
                failure_headers.push(
                    report
                        .map(|(_, _, header)| header.clone())
                        .unwrap_or_default(),
                );
            }
        }
    }
    if failures.is_empty() {
        for (name, detail, header) in details {
            let status = OutputText::generated(format!("test {name} ... FAILED"));
            let old = failures.len();
            push_unique_failure(&mut failures, &mut failure_details, name, detail);
            if failures.len() > old {
                failure_statuses.push(status);
                failure_headers.push(header);
            }
        }
    }
    // Label the final name list for presentation only. Report bodies above
    // follow the wave attribution parse; no presentation boundary can reopen
    // compiler parsing in a test-command view.
    let mut in_names = false;
    let failure_name_lines = output
        .lines()
        .map(|line| {
            if line == "failures:" {
                in_names = true;
                return false;
            }
            if !line.trim().is_empty() && !line.starts_with(char::is_whitespace) {
                in_names = false;
            }
            in_names && !line.trim().is_empty()
        })
        .collect();
    Some(ParsedTestOutput {
        failure_details,
        failure_statuses,
        failure_headers,
        counts: Some(counts),
        failure_binaries: vec![None; failures.len()],
        detail_lines,
        failure_name_lines,
        failures,
    })
}

// -------------------------------------------------------------------- pytest

fn detect_pytest(output: &str) -> bool {
    if output
        .lines()
        .any(|line| line.starts_with('=') && line.contains("test session starts"))
    {
        return true;
    }
    let has_quiet_marker = output.lines().any(|line| {
        let line = line.trim();
        (line.starts_with('=')
            && line.ends_with('=')
            && matches!(
                line.trim_matches('=').trim(),
                "FAILURES" | "ERRORS" | "short test summary info"
            ))
            || line.ends_with("[100%]")
            || line.starts_with("FAILED ")
            || line.starts_with("ERROR ")
    });
    has_quiet_marker
        && output
            .lines()
            .rev()
            .any(|line| pytest_summary_counts(line).is_some())
}

fn parse_pytest(output: &str) -> Option<ParsedTestOutput> {
    let source = crate::output_text::OutputText::source(output);
    let counts = output.lines().rev().find_map(pytest_summary_counts)?;
    let mut failures = Vec::new();
    let mut failure_details = Vec::new();
    let mut in_failure_section = false;
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in output.lines() {
        if line.starts_with('=') && line.ends_with('=') && line.len() > 8 {
            if let Some((name, block)) = current.take() {
                push_unique_failure(
                    &mut failures,
                    &mut failure_details,
                    name,
                    join_block(output, &source, &block),
                );
            }
            let banner = line.trim_matches('=').trim();
            in_failure_section = banner == "FAILURES" || banner == "ERRORS";
            continue;
        }
        if !in_failure_section {
            continue;
        }
        if line.starts_with('_') && line.ends_with('_') && line.len() > 8 {
            if let Some((name, block)) = current.take() {
                push_unique_failure(
                    &mut failures,
                    &mut failure_details,
                    name,
                    join_block(output, &source, &block),
                );
            }
            current = Some((line.trim_matches('_').trim().to_owned(), Vec::new()));
            continue;
        }
        if let Some((_, block)) = current.as_mut() {
            block.push(line);
        }
    }
    if let Some((name, block)) = current.take() {
        push_unique_failure(
            &mut failures,
            &mut failure_details,
            name,
            join_block(output, &source, &block),
        );
    }
    if failures.is_empty() {
        // Quiet runs keep the one-line node ids from the short summary.
        for line in output.lines() {
            let Some(rest) = line
                .strip_prefix("FAILED ")
                .or_else(|| line.strip_prefix("ERROR "))
            else {
                continue;
            };
            let name = rest.split(" - ").next().unwrap_or(rest).trim();
            if !name.is_empty() {
                push_unique_failure(
                    &mut failures,
                    &mut failure_details,
                    name.to_owned(),
                    crate::output_text::OutputText::new(),
                );
            }
        }
    }
    Some(ParsedTestOutput {
        failure_details,
        failure_statuses: Vec::new(),
        failure_headers: Vec::new(),
        counts: Some(counts),
        failure_binaries: vec![None; failures.len()],
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
        failures,
    })
}

/// Parse only pytest's exact terminal tally grammar. Quiet mode omits the
/// surrounding `====` rule, so detection additionally requires a pytest-only
/// marker before accepting this line.
fn pytest_summary_counts(line: &str) -> Option<TestCounts> {
    let line = line.trim();
    let inner = if line.starts_with('=') && line.ends_with('=') {
        line.trim_matches('=').trim()
    } else {
        line
    };
    let (tallies, duration) = inner.rsplit_once(" in ")?;
    let seconds = duration.split_whitespace().next()?.strip_suffix('s')?;
    seconds.trim_start_matches('<').parse::<f64>().ok()?;
    if tallies == "no tests ran" {
        return Some(TestCounts::default());
    }
    let mut counts = TestCounts::default();
    let mut recognized_test_count = false;
    for token in tallies.split(", ") {
        let mut words = token.split_whitespace();
        let count = words.next()?.parse::<u64>().ok()?;
        let label = words.next()?;
        if words.next().is_some() {
            return None;
        }
        match label {
            "passed" | "xpassed" => {
                counts.passed = counts.passed.saturating_add(count);
                recognized_test_count = true;
            }
            "failed" | "error" | "errors" => {
                counts.failed = counts.failed.saturating_add(count);
                recognized_test_count = true;
            }
            "skipped" | "deselected" | "xfailed" => {
                counts.ignored = counts.ignored.saturating_add(count);
                recognized_test_count = true;
            }
            "warning" | "warnings" | "rerun" | "reruns" => {}
            _ => return None,
        }
    }
    recognized_test_count.then_some(counts)
}

// ---------------------------------------------------------- python unittest

fn detect_unittest(output: &str) -> bool {
    let ran = output
        .lines()
        .any(|line| line.starts_with("Ran ") && line.contains(" test") && line.contains(" in "));
    ran && output
        .lines()
        .any(|line| line == "OK" || line.starts_with("OK (") || line.starts_with("FAILED ("))
}

fn parse_unittest(output: &str) -> Option<ParsedTestOutput> {
    let source = crate::output_text::OutputText::source(output);
    let total = output.lines().find_map(|line| {
        line.strip_prefix("Ran ")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|word| word.parse::<u64>().ok())
    })?;
    let verdict = output
        .lines()
        .rev()
        .find(|line| line == &"OK" || line.starts_with("OK (") || line.starts_with("FAILED ("))?;
    let mut failed = 0_u64;
    let mut ignored = 0_u64;
    if let Some(inside) = verdict
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
    {
        for token in inside.split(", ") {
            let Some((label, count)) = token.rsplit_once('=') else {
                continue;
            };
            let Ok(count) = count.parse::<u64>() else {
                continue;
            };
            match label.trim() {
                "failures" | "errors" | "unexpected successes" => {
                    failed = failed.saturating_add(count);
                }
                "skipped" | "expected failures" => ignored = ignored.saturating_add(count),
                _ => {}
            }
        }
    }
    let counts = TestCounts {
        passed: total.saturating_sub(failed).saturating_sub(ignored),
        failed,
        ignored,
    };
    let mut failures = Vec::new();
    let mut failure_details = Vec::new();
    let lines: Vec<&str> = output.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let header = (line.starts_with("FAIL: ") || line.starts_with("ERROR: "))
            && index > 0
            && is_rule(lines[index - 1], '=');
        if !header {
            index += 1;
            continue;
        }
        let name = line
            .split_once(": ")
            .map_or(line, |(_, rest)| rest)
            .to_owned();
        let mut block = Vec::new();
        index += 1;
        // Skip the dashed rule under the header.
        if index < lines.len() && is_rule(lines[index], '-') {
            index += 1;
        }
        while index < lines.len()
            && !is_rule(lines[index], '=')
            && !lines[index].starts_with("Ran ")
        {
            block.push(lines[index]);
            index += 1;
        }
        while block
            .last()
            .is_some_and(|last| last.trim().is_empty() || is_rule(last, '-'))
        {
            block.pop();
        }
        push_unique_failure(
            &mut failures,
            &mut failure_details,
            name,
            join_block(output, &source, &block),
        );
    }
    Some(ParsedTestOutput {
        failure_details,
        failure_statuses: Vec::new(),
        failure_headers: Vec::new(),
        counts: Some(counts),
        failure_binaries: vec![None; failures.len()],
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
        failures,
    })
}

fn is_rule(line: &str, glyph: char) -> bool {
    line.len() >= 10 && line.chars().all(|value| value == glyph)
}

// ------------------------------------------------------ gradle test console

fn detect_gradle(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.starts_with("> Task ") && line.contains(":test"))
}

fn parse_gradle(output: &str) -> Option<ParsedTestOutput> {
    let source = crate::output_text::OutputText::source(output);
    // "5 tests completed, 2 failed, 1 skipped" — printed only on failure;
    // a fully passing task reports no aggregate counts on this console.
    let mut counts = None;
    for line in output.lines() {
        let mut parts = line.trim().split(", ");
        let Some(first) = parts.next() else { continue };
        let mut words = first.split_whitespace();
        let Some(total) = words.next().and_then(|word| word.parse::<u64>().ok()) else {
            continue;
        };
        if words.next() != Some("tests") || words.next() != Some("completed") {
            continue;
        }
        let mut failed = 0_u64;
        let mut skipped = 0_u64;
        for part in parts {
            let mut words = part.split_whitespace();
            let Some(count) = words.next().and_then(|word| word.parse::<u64>().ok()) else {
                continue;
            };
            match words.next() {
                Some("failed") => failed = failed.saturating_add(count),
                Some("skipped") => skipped = skipped.saturating_add(count),
                _ => {}
            }
        }
        counts = Some(TestCounts {
            passed: total.saturating_sub(failed).saturating_sub(skipped),
            failed,
            ignored: skipped,
        });
        break;
    }
    // "LedgerTest > withdrawalIsWrongHere() FAILED" + indented cause lines.
    let mut failures = Vec::new();
    let mut failure_details = Vec::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in output.lines() {
        if let Some(name) = line
            .strip_suffix(" FAILED")
            .filter(|_| !line.starts_with('>') && !line.starts_with(char::is_whitespace))
            .filter(|name| name.contains(" > "))
        {
            if let Some((name, block)) = current.take() {
                push_unique_failure(
                    &mut failures,
                    &mut failure_details,
                    name,
                    join_block(output, &source, &block),
                );
            }
            current = Some((name.to_owned(), Vec::new()));
            continue;
        }
        let continues_block = line.starts_with(char::is_whitespace) && !line.trim().is_empty();
        if let Some((_, block)) = current.as_mut().filter(|_| continues_block) {
            block.push(line);
        } else if let Some((name, block)) = current.take() {
            push_unique_failure(
                &mut failures,
                &mut failure_details,
                name,
                join_block(output, &source, &block),
            );
        }
    }
    if let Some((name, block)) = current.take() {
        push_unique_failure(
            &mut failures,
            &mut failure_details,
            name,
            join_block(output, &source, &block),
        );
    }
    Some(ParsedTestOutput {
        failure_details,
        failure_statuses: Vec::new(),
        failure_headers: Vec::new(),
        counts,
        failure_binaries: vec![None; failures.len()],
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
        failures,
    })
}

fn join_block(
    source: &str,
    original: &crate::output_text::OutputText,
    block: &[&str],
) -> crate::output_text::OutputText {
    let mut lines: &[&str] = block;
    while let Some((first, rest)) = lines.split_first()
        && first.trim().is_empty()
    {
        lines = rest;
    }
    while let Some((last, rest)) = lines.split_last()
        && last.trim().is_empty()
    {
        lines = rest;
    }
    use crate::output_text::JoinOutputText;
    lines
        .iter()
        .map(|line| {
            let start = line.as_ptr() as usize - source.as_ptr() as usize;
            let mut row = original.slice(start..start + line.len());
            // Joining parser-owned report rows copies their original LF. CR is
            // omitted when the wave parser normalizes CRLF.
            let newline =
                start + line.len() + usize::from(source[start + line.len()..].starts_with("\r\n"));
            if source.as_bytes().get(newline) == Some(&b'\n') {
                row.set_ending(original.slice(newline..newline + 1));
            }
            row
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn push_unique_failure(
    failures: &mut Vec<TestFailure>,
    origins: &mut Vec<crate::output_text::OutputText>,
    name: String,
    detail: crate::output_text::OutputText,
) {
    if failures
        .iter()
        .any(|failure| failure.name == name && failure.detail == detail.text)
    {
        return;
    }
    failures.push(TestFailure {
        name,
        detail: detail.text.clone(),
    });
    origins.push(detail);
}

// ------------------------------------------------------------------ renderer

/// Facts the renderer needs beyond the parsed summary. Every field is
/// deterministic for identical executions; no volatile identity may appear
/// here (the paging pointer names `cap:<call_id>` only).
#[derive(Debug, Clone, Copy)]
pub struct TestRunRenderContext<'a> {
    pub call_id: &'a str,
    pub exit_code: Option<i32>,
    /// Raw combined-output byte count from the process result.
    pub output_bytes: u64,
    /// Bytes that arrived after the output limit and were never captured.
    pub source_unavailable_bytes_at_least: u64,
    /// Whether a session-scoped capture was retained for paging.
    pub capture_retained: bool,
    /// The execution limit that terminated the run early, if any
    /// (e.g. "wall_timeout"). Parsing is skipped for a cut-off transcript.
    pub limit_reached: Option<&'a str>,
}

/// Renders the deterministic provider-facing `output` text for a `test_run`
/// result: counts header, verbatim failing tests within a generous bound,
/// honest degradation for unknown/cut-off output, and either the complete
/// output inline (small runs) or the `cap:<call_id>` paging pointer.
#[must_use]
pub fn render_test_run_output(
    summary: &TestRunSummary,
    safe_output: &str,
    context: &TestRunRenderContext<'_>,
) -> String {
    render_test_run_output_with_budget(
        summary,
        safe_output,
        context,
        TEST_RUN_FAILURE_DETAIL_MAX_BYTES,
    )
}

/// The daemon reserves its terminal diagnosis before selecting this page.
#[must_use]
pub fn render_test_run_output_with_budget(
    summary: &TestRunSummary,
    safe_output: &str,
    context: &TestRunRenderContext<'_>,
    max_bytes: usize,
) -> String {
    render_test_run_output_with_segments(summary, safe_output, context, max_bytes).text
}

/// A typed test presentation with source identities for every retained slice.
#[must_use]
pub fn render_test_run_output_with_segments(
    summary: &TestRunSummary,
    safe_output: &str,
    context: &TestRunRenderContext<'_>,
    max_bytes: usize,
) -> crate::RenderedOutput {
    let max_bytes = max_bytes.min(TEST_RUN_FAILURE_DETAIL_MAX_BYTES);
    let original = OutputText::source(safe_output);
    let selected =
        render_test_run_selection(summary, &original, context, max_bytes.saturating_sub(512));
    let complete =
        context.limit_reached.is_none() && context.source_unavailable_bytes_at_least == 0;
    let full_source = selected.source_map(safe_output);
    if complete
        && full_source.retained_counts().0 == full_source.bytes
        && provider_request_text_projection_bytes(&selected) <= max_bytes
    {
        return crate::RenderedOutput {
            text: selected.text,
            source: full_source,
        };
    }
    let original_paging = if context.capture_retained {
        strip_ansi(&capture_paging_hint(
            context.call_id,
            context.output_bytes,
            context.source_unavailable_bytes_at_least,
        ))
    } else {
        String::new()
    };
    let selected = selected.strip_ansi();
    let body = if original_paging.is_empty() {
        selected.clone()
    } else {
        selected.slice(0..selected.len().saturating_sub(original_paging.len() + 1))
    };
    let mut source = body.source_map(safe_output);
    let paging = if provider_request_text_projection_bytes(&original_paging) > max_bytes / 4 {
        "call list_tools({\"filter\":\"task_output\"}) first; page this call's retained capture with task_output"
    } else {
        &original_paging
    };
    let footer = if paging.is_empty() {
        String::new()
    } else {
        format!("\n{paging}")
    };
    let budget = max_bytes.saturating_sub(if footer.is_empty() {
        0
    } else {
        provider_request_text_projection_bytes(&footer)
    });
    source.bytes = source
        .bytes
        .saturating_add(context.source_unavailable_bytes_at_least as usize);
    source.exact = complete;
    let capped = source.cap(&body, budget, "test_run_source_cap", false);
    let source = source.after_cap(body.len(), &capped);
    crate::RenderedOutput {
        text: format!("{}{}", capped.text, footer),
        source,
    }
}

fn unmarked_source_selection(
    source: &OutputText,
    elided: haider_protocol::context::ElidedText,
) -> OutputText {
    let head = elided.savings.retained_head_bytes.unwrap_or(0) as usize;
    let tail = elided.savings.retained_tail_bytes.unwrap_or(0) as usize;
    let mut result = source.slice(0..head);
    result.push_str("\n[... output omitted; page with task_output ...]\n");
    result.append(&source.slice(source.len().saturating_sub(tail)..source.len()));
    result
}

fn render_test_run_selection(
    summary: &TestRunSummary,
    safe_output: &OutputText,
    context: &TestRunRenderContext<'_>,
    selection_budget: usize,
) -> OutputText {
    let mut out = OutputText::new();
    let exit = context
        .exit_code
        .map_or_else(|| "none".to_owned(), |code| code.to_string());
    match (summary.format, summary.counts.as_ref()) {
        (TestOutputFormat::Unknown, _) => {
            let _ = writeln!(
                out,
                "test_run summary (format=unknown): unrecognized test output; exit_code={exit}; counts unavailable (never inferred)"
            );
        }
        (format, Some(counts)) => {
            let _ = writeln!(
                out,
                "test_run summary (format={}): {} passed, {} failed, {} ignored",
                format.name(),
                counts.passed,
                counts.failed,
                counts.ignored
            );
        }
        (format, None) => {
            let _ = writeln!(
                out,
                "test_run summary (format={}): recognized output reports no aggregate counts; exit_code={exit}",
                format.name()
            );
        }
    }
    if let Some(limit) = context.limit_reached {
        let _ = writeln!(
            out,
            "run terminated early by {limit}; the transcript is incomplete and parsing was skipped — the partial capture is authoritative"
        );
    }
    let complete_inline_candidate = context.limit_reached.is_none()
        && context.source_unavailable_bytes_at_least == 0
        && (safe_output.len() <= PROCESS_INLINE_RETENTION_BYTES
            || summary.format == TestOutputFormat::Unknown);
    let silent_failure = context.exit_code != Some(0)
        && context.limit_reached.is_none()
        && summary.format != TestOutputFormat::Unknown
        && summary.failures.is_empty()
        && summary.counts.is_none_or(|counts| counts.failed == 0);
    if silent_failure {
        let _ = writeln!(
            out,
            "command exited with a failure outside the recognized test summary (exit_code={exit}); see the output below"
        );
    }
    let cargo_context = || {
        (summary.format == TestOutputFormat::CargoTest)
            .then(|| {
                crate::rust_output::source_render::cargo_context_for_test_output(
                    safe_output,
                    selection_budget / 4,
                )
            })
            .flatten()
    };
    let mut cargo = if complete_inline_candidate {
        None
    } else {
        cargo_context()
    };
    let cargo_cost = cargo.as_ref().map_or(0, |text| {
        crate::provider_request_text_projection_bytes(text)
    });
    let failure_budget = selection_budget
        .saturating_sub(cargo_cost + crate::provider_request_text_projection_bytes(&out) + 1024);
    if !summary.failures.is_empty() {
        let mut section = OutputText::from("failing tests (verbatim):\n");
        let normalized = safe_output.strip_ansi();
        let parsed = match summary.format {
            TestOutputFormat::CargoTest => parse_cargo(&normalized),
            TestOutputFormat::Pytest => parse_pytest(&normalized),
            TestOutputFormat::PythonUnittest => parse_unittest(&normalized),
            TestOutputFormat::GradleJunit => parse_gradle(&normalized),
            TestOutputFormat::Unknown => None,
        };
        for (n, failure) in summary
            .failures
            .iter()
            .take(TEST_RUN_MAX_LISTED_FAILURES)
            .enumerate()
        {
            let _ = writeln!(section, "--- {} ---", failure.name);
            if failure.detail.is_empty() {
                section.push_str("(no per-test output captured; page the capture)\n");
            } else {
                if let Some(detail) = parsed
                    .as_ref()
                    .and_then(|parsed| parsed.failure_details.get(n))
                {
                    section.append(&normalized.project(detail.clone()));
                } else {
                    section.push_str(&failure.detail);
                }
                section.newline();
            }
        }
        if summary.failures.len() > TEST_RUN_MAX_LISTED_FAILURES {
            let _ = writeln!(
                section,
                "[... {} more failing tests; page the capture for the rest]",
                summary.failures.len() - TEST_RUN_MAX_LISTED_FAILURES
            );
        }
        if summary.format == TestOutputFormat::CargoTest
            && crate::provider_request_text_projection_bytes(&section) > failure_budget
        {
            if let Some(mut parsed) = parse_cargo(&normalized) {
                for fragments in [
                    &mut parsed.failure_details,
                    &mut parsed.failure_statuses,
                    &mut parsed.failure_headers,
                ] {
                    for fragment in fragments {
                        *fragment = normalized.project(fragment.clone());
                    }
                }
                let omitted = parsed
                    .failures
                    .len()
                    .saturating_sub(TEST_RUN_MAX_LISTED_FAILURES);
                parsed.failures.truncate(TEST_RUN_MAX_LISTED_FAILURES);
                parsed
                    .failure_binaries
                    .truncate(TEST_RUN_MAX_LISTED_FAILURES);
                out.append(&crate::rust_output::source_render::compact_failures(
                    &parsed,
                    &[],
                    parsed.failures.len(),
                    failure_budget,
                ));
                out.newline();
                if omitted > 0 {
                    let _ = writeln!(
                        out,
                        "[... {omitted} more failing tests; page the capture for the rest]"
                    );
                }
            }
        } else if provider_request_text_projection_bytes(&section) > failure_budget {
            out.append(&unmarked_source_selection(
                &section,
                mark_text_elision_with_provider_budget(
                    &section,
                    failure_budget,
                    "test_run_failure_detail",
                    0,
                    true,
                ),
            ));
        } else {
            out.append(&section);
        }
    } else if summary.counts.is_some_and(|counts| counts.failed > 0) {
        out.push_str(
            "failing-test details were not found in the recognized output sections; page the capture\n",
        );
    }
    if complete_inline_candidate {
        let mut full = out.clone();
        full.push_str("full output (complete):\n");
        full.append(safe_output);
        if !safe_output.ends_with('\n') {
            full.newline();
        }
        // Missing-report notices and escaping can expand even a small
        // capture. Only the complete assembled view can prove it fits.
        if provider_request_text_projection_bytes(&full) <= selection_budget {
            return full;
        }
        cargo = cargo_context();
    }
    let tail_source =
        (summary.format == TestOutputFormat::Unknown || silent_failure).then_some(safe_output);
    let mut tail = tail_source.map_or_else(OutputText::new, |source| {
        let body = if summary.format == TestOutputFormat::Unknown {
            crate::rust_output::source_render::verbatim_cargo_context(
                source,
                selection_budget.saturating_sub(provider_request_text_projection_bytes(&out) + 512),
            )
            .unwrap_or_default()
        } else {
            elide_text_head_tail(
                source,
                TEST_RUN_UNKNOWN_TAIL_MAX_BYTES,
                "test_run_unknown_format_tail",
            )
            .map_or_else(
                || source.clone(),
                |elided| unmarked_source_selection(source, elided),
            )
        };
        let mut tail = OutputText::from("output tail:\n");
        tail.append(&body);
        tail.newline();
        tail
    });
    let paging = if context.capture_retained {
        format!(
            "{}\n",
            capture_paging_hint(
                context.call_id,
                context.output_bytes,
                context.source_unavailable_bytes_at_least,
            )
        )
    } else {
        String::new()
    };
    let append_context = |out: &mut OutputText, cargo: &Option<OutputText>, tail: &OutputText| {
        if let Some(cargo) = cargo {
            out.append(cargo);
            out.newline();
        }
        out.append(tail);
        out.push_str(&paging);
    };
    let mut complete = out.clone();
    append_context(&mut complete, &cargo, &tail);
    if provider_request_text_projection_bytes(&complete) > selection_budget {
        // Failure identities and repair text have already earned their space.
        // Shrink the lower-priority tail first. Re-render from the source so
        // omitted-byte counts remain exact rather than nesting elisions.
        let tail_marker_budget = 256;
        let fixed_cost = provider_request_text_projection_bytes(&out)
            + provider_request_text_projection_bytes(&paging);
        let cargo_budget = selection_budget
            .saturating_sub(fixed_cost + usize::from(tail_source.is_some()) * tail_marker_budget);
        if cargo
            .as_ref()
            .is_some_and(|cargo| provider_request_text_projection_bytes(cargo) + 2 > cargo_budget)
        {
            // Cargo context is selected again from the original lines so its
            // omitted-line count and paging hint remain intact too.
            cargo = crate::rust_output::source_render::cargo_context_for_test_output(
                safe_output,
                cargo_budget.saturating_sub(2),
            );
        }
        if let Some(source) = tail_source {
            let mut fixed = out.clone();
            append_context(&mut fixed, &cargo, &OutputText::from("output tail:\n\n"));
            let budget =
                selection_budget.saturating_sub(provider_request_text_projection_bytes(&fixed));
            let body = if summary.format == TestOutputFormat::Unknown {
                crate::rust_output::source_render::verbatim_cargo_context(source, budget)
                    .unwrap_or_default()
            } else {
                unmarked_source_selection(
                    source,
                    mark_text_elision_with_provider_budget(
                        source,
                        budget,
                        "test_run_unknown_format_tail",
                        0,
                        true,
                    ),
                )
            };
            tail = OutputText::from("output tail:\n");
            tail.append(&body);
            tail.newline();
        }
        complete = out;
        append_context(&mut complete, &cargo, &tail);
    }
    complete
}
