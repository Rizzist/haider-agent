#![allow(clippy::expect_used)]
use haider_tools::{TestCounts, TestFailure, TestOutputFormat, TestRunSummary};
struct ParsedTestOutput {
    counts: Option<TestCounts>,
    failures: Vec<TestFailure>,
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

fn detect_cargo(output: &str) -> bool {
    output.lines().any(|line| {
        line.starts_with("test result: ") || line.trim_start().starts_with("test result: ")
    })
}

fn parse_cargo(output: &str) -> Option<ParsedTestOutput> {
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
    let mut details: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in output.lines() {
        if let Some(inner) = line
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" ----"))
        {
            if let Some((name, block)) = current.take() {
                details.push((name, join_block(&block)));
            }
            let name = match inner.rsplit_once(' ') {
                Some((name, "stdout" | "stderr")) => name,
                _ => inner,
            };
            current = Some((name.to_owned(), Vec::new()));
            continue;
        }
        if line == "failures:" || line.starts_with("test result: ") {
            if let Some((name, block)) = current.take() {
                details.push((name, join_block(&block)));
            }
            continue;
        }
        if let Some((_, block)) = current.as_mut() {
            block.push(line);
        }
    }
    if let Some((name, block)) = current.take() {
        details.push((name, join_block(&block)));
    }
    let mut failures = Vec::new();
    for line in output.lines() {
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            let detail = details
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, detail)| detail.clone())
                .unwrap_or_default();
            push_unique_failure(&mut failures, name.to_owned(), detail);
        }
    }
    if failures.is_empty() {
        for (name, detail) in details {
            push_unique_failure(&mut failures, name, detail);
        }
    }
    Some(ParsedTestOutput {
        counts: Some(counts),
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
    let counts = output.lines().rev().find_map(pytest_summary_counts)?;
    let mut failures = Vec::new();
    let mut in_failure_section = false;
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in output.lines() {
        if line.starts_with('=') && line.ends_with('=') && line.len() > 8 {
            if let Some((name, block)) = current.take() {
                push_unique_failure(&mut failures, name, join_block(&block));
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
                push_unique_failure(&mut failures, name, join_block(&block));
            }
            current = Some((line.trim_matches('_').trim().to_owned(), Vec::new()));
            continue;
        }
        if let Some((_, block)) = current.as_mut() {
            block.push(line);
        }
    }
    if let Some((name, block)) = current.take() {
        push_unique_failure(&mut failures, name, join_block(&block));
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
                push_unique_failure(&mut failures, name.to_owned(), String::new());
            }
        }
    }
    Some(ParsedTestOutput {
        counts: Some(counts),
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
        push_unique_failure(&mut failures, name, join_block(&block));
    }
    Some(ParsedTestOutput {
        counts: Some(counts),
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
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in output.lines() {
        if let Some(name) = line
            .strip_suffix(" FAILED")
            .filter(|_| !line.starts_with('>') && !line.starts_with(char::is_whitespace))
            .filter(|name| name.contains(" > "))
        {
            if let Some((name, block)) = current.take() {
                push_unique_failure(&mut failures, name, join_block(&block));
            }
            current = Some((name.to_owned(), Vec::new()));
            continue;
        }
        let continues_block = line.starts_with(char::is_whitespace) && !line.trim().is_empty();
        if let Some((_, block)) = current.as_mut().filter(|_| continues_block) {
            block.push(line);
        } else if let Some((name, block)) = current.take() {
            push_unique_failure(&mut failures, name, join_block(&block));
        }
    }
    if let Some((name, block)) = current.take() {
        push_unique_failure(&mut failures, name, join_block(&block));
    }
    Some(ParsedTestOutput { counts, failures })
}

fn join_block(block: &[&str]) -> String {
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
    lines.join("\n")
}

fn push_unique_failure(failures: &mut Vec<TestFailure>, name: String, detail: String) {
    if failures
        .iter()
        .any(|failure| failure.name == name && failure.detail == detail)
    {
        return;
    }
    failures.push(TestFailure { name, detail });
}
fn wave_summary(output: &str) -> TestRunSummary {
    let stripped = wave_strip_ansi(output);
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

pub fn assert_wave(raw: &str) -> TestRunSummary {
    COMPARISONS.with(|count| count.set(count.get() + 1));
    assert!(!raw.is_empty(), "the fixture must be exercised");
    let expected = wave_summary(raw);
    let actual = haider_tools::summarize_test_output(raw);
    assert_eq!(
        actual,
        expected,
        "wave attribution differs for {} bytes",
        raw.len()
    );
    actual
}

#[allow(dead_code)] // Used by the cap tests sharing this independent oracle.
pub fn assert_caps(raw: &str) {
    use haider_tools::{
        TestRunRenderContext, provider_request_text_projection_bytes, reduce_tool_output,
        render_test_run_output, task_completion_digest,
    };
    let summary = assert_wave(raw);
    let public = render_test_run_output(
        &summary,
        raw,
        &TestRunRenderContext {
            call_id: "subset-caps",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    let mut views = vec![
        (public, 12 * 1024),
        (reduce_tool_output("process_exec", raw, true).text, 65536),
        (
            task_completion_digest(raw.as_bytes(), true)
                .expect("digest")
                .0,
            4096,
        ),
    ];
    for cap in [512, 1024, 3072, 12 * 1024, 64 * 1024] {
        views.push((
            haider_tools::reduce_tool_output_with_budget("process_exec", raw, true, cap).text,
            cap,
        ));
    }
    for (view, cap) in views {
        assert!(view.len() <= cap, "byte cap: {} > {cap}", view.len());
        assert!(
            provider_request_text_projection_bytes(&view) <= cap,
            "projected cap"
        );
        assert!(view.contains("task_output"), "paging hint");
        let shown = view
            .lines()
            .filter_map(|line| {
                line.strip_prefix("test ")
                    .and_then(|s| s.strip_suffix(" ... FAILED"))
                    .or_else(|| {
                        line.strip_prefix("--- ")
                            .and_then(|s| s.strip_suffix(" ---"))
                    })
            })
            .collect::<Vec<_>>();
        assert!(!shown.is_empty(), "failure index at cap {cap}: {view}");
        for name in &shown {
            assert!(summary.failures.iter().any(|f| f.name == *name));
        }
        let omitted = summary.failures.len() - shown.len();
        let counted: usize = view
            .lines()
            .filter_map(|line| {
                let text = line.trim_start_matches("[... ");
                if text.contains(" more omitted; page with task_output")
                    || text.contains(" more failing tests; page the capture")
                {
                    text.split_whitespace().next()?.parse::<usize>().ok()
                } else {
                    None
                }
            })
            .sum();
        assert_eq!(omitted, counted, "exact omissions: {view}");
        println!(
            "output cap {cap}: {} bytes, {} names shown, {omitted} omitted",
            haider_tools::provider_request_text_projection_bytes(&view),
            shown.len()
        );
    }
}

#[allow(dead_code)]
pub fn public_view(raw: &str, summary: &TestRunSummary) -> String {
    haider_tools::render_test_run_output(
        summary,
        raw,
        &haider_tools::TestRunRenderContext {
            call_id: "subset-public",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    )
}

#[allow(dead_code)]
pub fn assert_presentation_bounds(raw: &str) -> TestRunSummary {
    let summary = assert_wave(raw);
    for (text, cap, public) in [
        (public_view(raw, &summary), 64 * 1024, true),
        (
            haider_tools::reduce_tool_output("process_exec", raw, true).text,
            65536,
            false,
        ),
        (
            haider_tools::task_completion_digest(raw.as_bytes(), true)
                .expect("digest")
                .0,
            4096,
            false,
        ),
    ] {
        assert!(haider_tools::provider_request_text_projection_bytes(&text) <= cap);
        if public && raw.len() > 64 * 1024 {
            assert!(text.contains("task_output"));
        }
        // Small captures fit every view in full, including each owner's report.
        if haider_tools::provider_request_text_projection_bytes(raw) <= 2048 {
            for failure in &summary.failures {
                assert!(
                    text.contains(&failure.name),
                    "wave failure name lost: {}",
                    failure.name
                );
                for line in failure
                    .detail
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                {
                    assert!(
                        text.contains(line),
                        "wave report line lost for {}: {line}",
                        failure.name
                    );
                }
            }
        }
    }
    summary
}

fn wave_strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            output.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        match bytes.get(index).copied() {
            Some(b'[') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            Some(b']') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if byte == 0x07 || (byte == 0x1b && bytes.get(index).copied() == Some(b'\\')) {
                        index += usize::from(byte == 0x1b);
                        break;
                    }
                }
            }
            Some(_) => index += 1,
            None => {}
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

thread_local! {
    static COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[allow(dead_code)] // Shared by independent integration test executables.
pub struct FixtureGuard {
    before: usize,
}
#[allow(dead_code)] // Some test executables use only presentation helpers.
impl FixtureGuard {
    pub fn new() -> Self {
        Self {
            before: COMPARISONS.with(std::cell::Cell::get),
        }
    }
}
impl Drop for FixtureGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let compared = COMPARISONS.with(std::cell::Cell::get) - self.before;
            assert!(
                compared > 0,
                "repurposed test must compare its real fixture"
            );
            println!("wave fixture comparisons: {compared}");
        }
    }
}
impl Default for FixtureGuard {
    fn default() -> Self {
        Self::new()
    }
}

// Independent section oracle for the frozen wave summary. This is kept in test
// support so production cannot supply its own compiler-retention expectations.
#[allow(dead_code)]
pub fn assert_compiler_regions(raw: &str, label: &str) {
    use haider_tools::{
        TestRunRenderContext, reduce_tool_output, render_test_run_output, task_completion_digest,
    };
    let stripped = wave_strip_ansi(raw);
    let lines: Vec<_> = stripped.lines().collect();
    let end = |first: usize, last: usize| {
        let report = lines[first..last].iter().any(|line| {
            line.starts_with("---- ") || line.starts_with("test ") && line.ends_with(" ... FAILED")
        });
        let preceding: Vec<_> = lines[..last]
            .iter()
            .rev()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let names = preceding
            .iter()
            .take_while(|line| line.starts_with(char::is_whitespace))
            .count();
        let closed = names > 0
            && preceding
                .get(names)
                .is_some_and(|line| matches!(**line, "failures:" | "successes:"));
        (!report || closed).then_some(last + 1)
    };
    let mut ranges = Vec::new();
    let mut first = None;
    let mut summary = None;
    for (n, line) in lines.iter().enumerate() {
        let start =
            line.starts_with("running ") && (line.ends_with(" test") || line.ends_with(" tests"));
        let cargo_run = line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ");
        if (start || cargo_run)
            && let (Some(begin), Some(last)) = (first, summary)
            && let Some(stop) = end(begin, last)
        {
            ranges.push(begin..stop);
            first = None;
            summary = None;
        }
        if start
            || line.starts_with("test ")
            || line.starts_with("---- ")
            || *line == "failures:"
            || line.starts_with("test result: ")
        {
            first.get_or_insert(n);
        }
        if line.starts_with("test result: ") {
            summary = Some(n);
        }
    }
    if let Some(begin) = first {
        ranges.push(
            begin
                ..summary
                    .and_then(|last| end(begin, last))
                    .unwrap_or(lines.len()),
        );
    }
    let cargo_test = parse_cargo(&stripped).is_some();
    if !cargo_test {
        ranges.clear();
    }
    let cargo: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(n, _)| !ranges.iter().any(|r| r.contains(n)))
        .map(|(_, line)| *line)
        .collect();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut locations = Vec::new();
    for (n, line) in cargo.iter().enumerate() {
        let text = line.trim();
        let span = cargo.get(n + 1).is_some_and(|l| {
            l.trim_start().starts_with("-->") || l.trim_start().starts_with(":::")
        });
        let total = [
            "error: could not compile",
            "error: aborting due to",
            "error: test failed",
            "error: doctest failed",
        ]
        .iter()
        .any(|p| text.starts_with(p))
            || text.contains("targets failed:")
            || text.contains("target failed:");
        if text.starts_with("error[") || text.starts_with("error:") && (!total || span) {
            errors.push(text);
            if span {
                locations.push(cargo[n + 1].trim());
            }
        }
        if text.starts_with("warning[")
            || text.starts_with("warning:")
                && !text.contains(" generated ")
                && !text.contains("build failed, waiting")
        {
            warnings.push(text);
            if span {
                locations.push(cargo[n + 1].trim());
            }
        }
    }
    if label.starts_with("34-astra-r9/") {
        let real = label.contains("class/real-")
            || label.contains("class/build-test")
            || label.contains("class/test-clippy")
            || label.contains("class/test-build-test")
            || label.contains("derived/");
        assert_eq!(
            errors.len(),
            usize::from(real),
            "r9 known real compiler count: {label}"
        );
        assert!(
            warnings.is_empty(),
            "r9 has no real compiler warnings: {label}"
        );
    }
    let summary = haider_tools::summarize_test_output(raw);
    let views = [
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("digest")
            .0,
        render_test_run_output(
            &summary,
            raw,
            &TestRunRenderContext {
                call_id: "compiler-regions",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
    ];
    for (view, text) in views.iter().enumerate() {
        if label.starts_with("34-astra-r9/") && cargo_test && !errors.is_empty() && raw.len() > 2048
        {
            assert!(
                text.lines().any(|line| line.starts_with("rust: ")),
                "{label} view {view}: lost Cargo compiler summary"
            );
        }
        for header in text.lines().filter(|line| line.starts_with("rust: ")) {
            let error_count = header
                .strip_prefix("rust: ")
                .expect("prefix")
                .trim_start_matches("parsed ")
                .split_whitespace()
                .next()
                .expect("count")
                .parse::<usize>()
                .expect("numeric count");
            assert_eq!(
                error_count,
                errors.len(),
                "{label} view {view}: invented or missing compiler diagnostics: {header}"
            );
            let warning_part = header
                .split_once(", ")
                .expect("warning count")
                .1
                .trim_start_matches("parsed ");
            let warning_count = warning_part
                .split_whitespace()
                .next()
                .expect("warnings")
                .parse::<usize>()
                .expect("numeric warning count");
            assert_eq!(
                warning_count,
                warnings.len(),
                "{label} view {view}: {header}"
            );
        }
        // Full Cargo bytes are checked by the private all-capture adapter
        // assertion. These identities also fit the smallest mixed-view
        // reservation; large compiler bursts use bounded diagnostic indexes.
        let identity_bytes: usize = errors
            .iter()
            .chain(&warnings)
            .chain(&locations)
            .map(|line| haider_tools::provider_request_text_projection_bytes(line) + 2)
            .sum();
        if cargo_test && identity_bytes <= 512 {
            for identity in errors.iter().chain(&warnings).chain(&locations) {
                assert!(
                    text.contains(identity),
                    "{label} view {view}: lost Cargo compiler identity {identity}"
                );
            }
        }
    }
}
