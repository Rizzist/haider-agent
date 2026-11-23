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

use crate::process::capture_paging_hint;
use crate::shell::{PROCESS_INLINE_RETENTION_BYTES, strip_ansi};
use haider_protocol::context::elide_text_head_tail;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// Wall-clock limit for one foreground `test_run` invocation. Real suites
/// routinely exceed the 60-second `process_exec` default; the point of the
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

/// The `test_run` execution bounds: `process_exec` defaults with the wall and
/// output limits above. Same broker, same policy, same capture pipeline.
#[must_use]
pub fn test_run_process_bounds() -> crate::ProcessBounds {
    crate::ProcessBounds {
        max_output_bytes: TEST_RUN_MAX_OUTPUT_BYTES,
        wall_timeout: std::time::Duration::from_secs(TEST_RUN_WALL_TIMEOUT_SECS),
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
    /// Cargo text can admit several framings. Existing failure entries are
    /// definite; uncertain identities are explicitly separate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_ambiguity: Option<CargoAmbiguity>,
}

impl TestRunSummary {
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            format: TestOutputFormat::Unknown,
            counts: None,
            failures: Vec::new(),
            cargo_ambiguity: None,
        }
    }
}

/// One identity, with repeated appearances counted rather than promoted to
/// additional owners. The count describes the text, not an unknown run tally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoFailureOccurrence {
    pub binary: Option<String>,
    pub failure: TestFailure,
    pub occurrences: usize,
    pub report_candidates: usize,
    pub repair_candidates: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CargoAmbiguity {
    pub definite_failures: Vec<CargoFailureOccurrence>,
    pub possible_failures: Vec<CargoFailureOccurrence>,
    pub disclosure: String,
    pub printed_framing: Vec<String>,
    // Source-qualified choices for rendering; the serialized summary is unchanged.
    #[serde(skip)]
    owner_report_priorities: Vec<String>,
}

impl std::fmt::Debug for CargoAmbiguity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CargoAmbiguity")
            .field("definite_failures", &self.definite_failures)
            .field("possible_failures", &self.possible_failures)
            .field("disclosure", &self.disclosure)
            .field("printed_framing", &self.printed_framing)
            .finish()
    }
}

impl PartialEq for CargoAmbiguity {
    fn eq(&self, other: &Self) -> bool {
        self.definite_failures == other.definite_failures
            && self.possible_failures == other.possible_failures
            && self.disclosure == other.disclosure
            && self.printed_framing == other.printed_framing
    }
}

impl Eq for CargoAmbiguity {}

fn cargo_excerpt(text: &str, bytes: usize) -> String {
    text[..text.floor_char_boundary(bytes.min(text.len()))].to_owned()
}

pub(crate) const CARGO_DISCLOSURE: &str = "test output contains text that looks like Cargo/libtest framing, so totals and Cargo run count are unknown; see the full output (paging hint)";
const CARGO_BODY_SHORTENED: &str = "failure body shortened; page with task_output\n";

/// Keep the same report choices on every surface. A blank line before a
/// framed thread report separates libtest's panic hook from captured output.
/// That is a candidate, not proof: a message can print the same separator.
/// The first textual report, first thread report (the wave's choices), and
/// last report remain too.
fn cargo_report_candidates(detail: &str, name: &str, binary: Option<&str>) -> (usize, String) {
    cargo_report_candidate_parts(&[detail], name, binary)
}

fn cargo_report_candidate_parts(
    parts: &[&str],
    name: &str,
    binary: Option<&str>,
) -> (usize, String) {
    cargo_report_candidate_parts_with_data(parts, name, binary, None, &[])
}

fn cargo_report_candidate_parts_with_data(
    parts: &[&str],
    name: &str,
    binary: Option<&str>,
    report_data: Option<&[bool]>,
    required_reports: &[usize],
) -> (usize, String) {
    cargo_report_candidate_parts_preferred(
        parts,
        name,
        binary,
        report_data,
        required_reports,
        false,
    )
}

fn cargo_report_candidate_parts_preferred(
    parts: &[&str],
    name: &str,
    binary: Option<&str>,
    report_data: Option<&[bool]>,
    required_reports: &[usize],
    prefer_owner: bool,
) -> (usize, String) {
    let detail = match parts {
        [part] => Cow::Borrowed(*part),
        _ => Cow::Owned(parts.join("\n\n")),
    };
    let mut lines = Vec::new();
    let mut starts = HashSet::new();
    for part in parts {
        starts.insert(lines.len());
        lines.extend(part.lines());
    }
    let framed = |n: usize| n > 0 && !starts.contains(&n) && lines[n - 1].trim().is_empty();
    let native_owner = failure_key(name);
    // Without a Cargo banner, a doctest-shaped name may also be a native
    // libtest name. Both thread spellings can own a report in that capture.
    let unknown_doctest = binary.is_none() && name.contains(" (line ");
    let owner = if binary.map_or_else(
        || name.contains(" (line "),
        |binary| binary.trim_start().starts_with("Doc-tests "),
    ) {
        "main"
    } else {
        failure_key(name)
    };
    let value_data = report_data.map_or_else(
        || {
            let mut data = Vec::new();
            for part in parts {
                data.extend(cargo_closed_value_lines(&part.lines().collect::<Vec<_>>()).0);
            }
            data
        },
        |data| data.to_vec(),
    );
    let mut candidates = Vec::new();
    let mut wave_choice = None;
    let mut wave_thread = None;
    let mut thread_candidates = 0;
    let mut last_thread = None;
    let mut first_reports = [None; 2];
    let mut first_framed_reports = [None; 2];
    for (n, line) in lines.iter().enumerate() {
        if !value_data[n] {
            if wave_thread.is_none() && cargo_panic_names(line).next().is_some() {
                wave_thread = Some(n);
            }
            if wave_choice.is_none()
                && (cargo_panic_names(line).next().is_some()
                    || line.trim_start().starts_with("Error:")
                    || line.contains("test did not panic as expected"))
            {
                wave_choice = Some(n);
            }
            let primary_thread = cargo_panic_matches(line, owner);
            let native_thread = unknown_doctest && cargo_panic_matches(line, native_owner);
            for (kind, matches) in [primary_thread, native_thread].into_iter().enumerate() {
                if matches {
                    first_reports[kind].get_or_insert(n);
                    if framed(n) {
                        first_framed_reports[kind].get_or_insert(n);
                    }
                }
            }
            let thread = primary_thread || native_thread;
            if thread {
                thread_candidates += 1;
                last_thread = Some(n);
            }
            if thread
                || line.trim_start().starts_with("Error:")
                || line
                    .trim_start()
                    .starts_with("note: test did not panic as expected")
            {
                candidates.push(n);
            }
        }
    }
    let first_original = candidates.first().copied();
    let last_original = candidates.last().copied();
    if report_data.is_some() {
        candidates.extend(required_reports.iter().copied());
        candidates.sort_unstable();
        candidates.dedup();
        thread_candidates = candidates
            .iter()
            .filter(|n| cargo_panic_names(lines[**n]).next().is_some())
            .count();
    }
    if candidates.is_empty() {
        return (0, String::new());
    }
    let mut selected = Vec::new();
    if prefer_owner {
        for (framed, first) in first_framed_reports.into_iter().zip(first_reports) {
            if let Some(report) = framed.or(first) {
                selected.push(report);
            }
        }
        if let Some(last) = last_thread {
            selected.push(last);
        }
    }
    selected.extend([
        wave_choice.unwrap_or(candidates[0]),
        first_original.unwrap_or(candidates[0]),
    ]);
    if let Some(thread) = wave_thread {
        selected.push(thread);
    }
    for (framed, first) in first_framed_reports.into_iter().zip(first_reports) {
        if let Some(report) = framed.or(first) {
            selected.push(report);
        }
    }
    if let Some(framed) = candidates
        .iter()
        .find(|n| framed(**n))
        .or_else(|| candidates.first())
    {
        selected.push(*framed);
    }
    if let Some(last) = candidates.last() {
        selected.push(*last);
    }
    if let Some(thread) = last_thread {
        selected.push(thread);
    }
    if let Some(last) = last_original {
        selected.push(last);
    }
    selected.extend(required_reports.iter().copied());
    let required_count = selected.len();
    selected.extend(candidates.iter().copied().filter(|n| framed(*n)).take(6));
    let mut seen = HashSet::new();
    let mut text = if candidates.len() > 1 {
        format!(
            "{} {} candidates; location and repair may be printed text; see full output\n",
            candidates.len(),
            if thread_candidates == candidates.len() {
                "panic-report"
            } else {
                "failure-report"
            }
        )
    } else {
        String::new()
    };
    let mut fields_added = false;
    for (order, n) in selected.into_iter().enumerate() {
        if order == required_count {
            fields_added = true;
            text.push_str(&crate::rust_output::failure_repair_fields(&detail, owner));
        }
        if seen.insert(n) {
            text.push_str(&cargo_excerpt(lines[n], 256));
            text.push('\n');
            if let Some(message) = lines.get(n + 1).filter(|_| !starts.contains(&(n + 1))) {
                // A printed value after the panic header cannot hide the
                // following repair text. Keep a bounded message head while
                // respecting the report's physical section boundary.
                let message_lines = if CargoValueQuoteState::default()
                    .value_label(message)
                    .is_some()
                {
                    8
                } else {
                    1
                };
                let mut available = 512;
                for (offset, message) in lines[n + 1..].iter().take(message_lines).enumerate() {
                    if starts.contains(&(n + 1 + offset)) || available == 0 {
                        break;
                    }
                    let excerpt = cargo_excerpt(message, 256.min(available));
                    available = available.saturating_sub(excerpt.len() + 1);
                    text.push_str(&excerpt);
                    text.push('\n');
                }
            }
        }
    }
    if !fields_added {
        text.push_str(&crate::rust_output::failure_repair_fields(&detail, owner));
    }
    let shortened = text.len() < detail.len();
    text.push_str(&crate::rust_output::test_output_compiler_index(&detail));
    if shortened {
        text.push_str(CARGO_BODY_SHORTENED);
    }
    (candidates.len(), text)
}

// Corroboration uses only selected statuses and closing names in this
// suite. Printed nested lists cannot invent sibling owners. When a value
// makes the suite uncertain, every corroborated sibling remains a boundary
// candidate, including later headers hidden by printed panic names.
fn cargo_sibling_headers<'a>(
    lines: &[&'a str],
    parsed: &ParsedTestOutput,
    origins: &CargoFramingOrigins,
    scopes: &[usize],
    expected_names: &HashMap<usize, HashSet<&'a str>>,
    headers: &mut [bool],
    display_headers: &mut [bool],
) -> Vec<usize> {
    let mut inventories = expected_names.clone();
    for (n, line) in lines.iter().enumerate() {
        if parsed.failure_name_lines[n]
            && let Some(name) = cargo_failure_name(line)
        {
            inventories
                .entry(scopes[n])
                .or_default()
                .insert(failure_key(name));
        }
    }
    let selected_owners: HashSet<_> = origins
        .details
        .iter()
        .filter_map(|(start, finish, _, owner)| {
            let body = &lines[*start..*finish];
            let data = cargo_closed_value_lines(body).0;
            body.iter()
                .zip(data)
                .any(|(line, data)| !data && cargo_report_start(line))
                .then(|| scopes.get(*start).map(|scope| (*scope, failure_key(owner))))
                .flatten()
        })
        .collect();
    let mut uncertain = HashSet::new();
    let mut repeated_headers: HashMap<usize, HashMap<&str, Vec<usize>>> = HashMap::new();
    let mut mixed_reports = HashSet::new();
    // A Result report or should_panic note can follow a printed header even
    // when that header was selected. Repeated corroborated headers expose
    // both readings; no panic or blank line can authenticate just one of them.
    for (start, finish, _, _) in &origins.details {
        let begin = start.saturating_sub(1);
        let part = &lines[begin..*finish];
        let data = cargo_closed_value_lines(part).0;
        for (offset, (line, data)) in part.iter().zip(data).enumerate() {
            let n = begin + offset;
            let scope = scopes[n];
            if data {
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with("Error:")
                || trimmed.starts_with("note: test did not panic as expected")
                || trimmed.starts_with("note: panic did not contain expected string")
            {
                mixed_reports.insert(scope);
            }
            if let Some(name) = cargo_detail_name(line)
                && inventories
                    .get(&scope)
                    .is_some_and(|names| names.contains(failure_key(name)))
            {
                repeated_headers
                    .entry(scope)
                    .or_default()
                    .entry(failure_key(name))
                    .or_default()
                    .push(n);
            }
        }
    }
    let mut repeated_boundaries = Vec::new();
    for (scope, names) in repeated_headers {
        if mixed_reports.contains(&scope)
            && inventories.get(&scope).is_some_and(|names| names.len() > 1)
        {
            for positions in names.values().filter(|positions| positions.len() > 1) {
                uncertain.insert(scope);
                repeated_boundaries.push(positions[0]);
            }
        }
    }
    let mut siblings = Vec::new();
    for (start, finish, _, owner) in &origins.details {
        let Some(scope) = scopes.get(*start).copied() else {
            continue;
        };
        let Some(names) = inventories.get(&scope) else {
            continue;
        };
        let mut value = CargoValueQuoteState::default();
        let mut report_seen = false;
        let mut earlier_headers = Vec::new();
        for (n, line) in lines.iter().enumerate().take(*finish).skip(*start) {
            if let Some(name) = cargo_detail_name(line) {
                let open_value = value.quoted || !value.containers.is_empty();
                if failure_key(name) != failure_key(owner) && names.contains(failure_key(name)) {
                    siblings.push((n, scope));
                    // A listed failure with no selected report must keep
                    // its headed reading even after an earlier value closed.
                    // Another owner's pending panic cannot swallow this one.
                    if open_value && report_seen
                        || !selected_owners.contains(&(scope, failure_key(name)))
                    {
                        // A later selected report cannot prove an earlier
                        // sibling header was inside a completed value once
                        // this owner has a preceding failure report.
                        uncertain.insert(scope);
                        if report_seen && selected_owners.contains(&(scope, failure_key(name))) {
                            earlier_headers.push(n);
                        }
                    }
                }
                if !open_value {
                    // Empty Debug output cannot borrow a quoted test name
                    // as the value of a preceding left:/right: label.
                    value.awaiting_value = false;
                }
            }
            report_seen |= cargo_report_start(line);
            cargo_value_quote_state(line, &mut value);
        }
        if value.quoted || !value.containers.is_empty() {
            uncertain.insert(scope);
        } else {
            for n in earlier_headers {
                display_headers[n] = true;
            }
        }
    }
    let mut added = Vec::new();
    for (n, scope) in siblings {
        if uncertain.contains(&scope) && !headers[n] {
            headers[n] = true;
            added.push(n);
        }
    }
    for n in repeated_boundaries {
        headers[n] = true;
        added.push(n);
    }
    added.sort_unstable();
    added.dedup();
    added
}

struct CargoSiblingReportFrame {
    header: usize,
    finish: usize,
    scope: usize,
    endings: Vec<usize>,
}

// A failure may start at any corroborated header with its name. Other
// failures can choose earlier headers, or must choose one of their later
// headers. The earliest last choice bounds the longest possible body.
fn cargo_sibling_report_frames<'a>(
    lines: &[&'a str],
    parsed: &ParsedTestOutput,
    origins: &CargoFramingOrigins,
    scopes: &[usize],
    expected: &HashMap<usize, HashSet<&'a str>>,
    boundaries: &[usize],
) -> Vec<CargoSiblingReportFrame> {
    let active: HashSet<_> = boundaries.iter().map(|n| scopes[*n]).collect();
    let mut names = expected.clone();
    for (n, line) in lines.iter().enumerate() {
        if parsed.failure_name_lines[n]
            && let Some(name) = cargo_failure_name(line)
        {
            names
                .entry(scopes[n])
                .or_default()
                .insert(failure_key(name));
        }
    }
    let mut finishes: HashMap<usize, usize> = HashMap::new();
    for (start, finish, _, _) in &origins.details {
        if let Some(scope) = scopes.get(*start) {
            finishes
                .entry(*scope)
                .and_modify(|end| *end = (*end).max(*finish))
                .or_insert(*finish);
        }
    }
    let mut headers: HashMap<usize, Vec<(usize, &str)>> = HashMap::new();
    for (n, line) in lines.iter().enumerate() {
        if active.contains(&scopes[n])
            && parsed.detail_lines[n]
            && let Some(name) = cargo_detail_name(line)
            && names
                .get(&scopes[n])
                .is_some_and(|names| names.contains(failure_key(name)))
        {
            headers
                .entry(scopes[n])
                .or_default()
                .push((n, failure_key(name)));
        }
    }
    let mut frames = Vec::new();
    for (scope, headers) in headers {
        let Some(scope_end) = finishes.get(&scope).copied() else {
            continue;
        };
        let mut choices: HashMap<&str, (usize, usize)> = HashMap::new();
        for (n, name) in &headers {
            choices
                .entry(name)
                .and_modify(|(_, last)| *last = *n)
                .or_insert((*n, *n));
        }
        let mut firsts: Vec<_> = choices.values().copied().collect();
        firsts.sort_unstable();
        let mut suffix = vec![scope_end; firsts.len() + 1];
        for n in (0..firsts.len()).rev() {
            suffix[n] = suffix[n + 1].min(firsts[n].1);
        }
        for (index, (header, name)) in headers.iter().enumerate() {
            let finish = suffix[firsts.partition_point(|(first, _)| *first <= *header)]
                .min(scope_end)
                .max(*header + 1);
            let end = headers.partition_point(|(n, _)| *n <= finish);
            let endings = headers[index + 1..end]
                .iter()
                .filter(|(_, other)| other != name)
                .map(|(n, _)| *n - (*header + 1))
                .collect();
            frames.push(CargoSiblingReportFrame {
                header: *header,
                finish,
                scope,
                endings,
            });
        }
    }
    frames.sort_unstable_by_key(|frame| frame.header);
    frames
}

fn cargo_report_firsts(
    required: &mut HashSet<usize>,
    closed: &[Option<usize>; 6],
    open: &[Option<usize>; 6],
    unclosed: bool,
) {
    for n in 0..6 {
        if let Some(report) = closed[n].or(if unclosed { open[n] } else { None }) {
            required.insert(report);
        }
    }
}

// A boundary can leave the current value unclosed. Keep the union of report
// eligibility across those prefixes, and the first choices of every prefix.
// Earlier completed values keep their data mask. No thread name changes a
// report's failure owner.
fn cargo_report_value_framings(
    lines: &[&str],
    endings: &[usize],
    name: &str,
    binary: Option<&str>,
) -> (Vec<bool>, HashSet<usize>) {
    let mut data = cargo_closed_value_lines(lines).0;
    let mut value = CargoValueQuoteState::default();
    let mut start = 0;
    let mut released = 0;
    let mut ends = endings.iter().copied().peekable();
    let mut first_closed = [None; 6];
    let mut first_open = [None; 6];
    let mut required = HashSet::new();
    let native = failure_key(name);
    let unknown_doc = binary.is_none() && name.contains(" (line ");
    let owner = if binary.map_or_else(
        || name.contains(" (line "),
        |binary| binary.trim_start().starts_with("Doc-tests "),
    ) {
        "main"
    } else {
        native
    };
    for (n, line) in lines.iter().enumerate() {
        let pending = value.quoted || value.has_pending_value();
        if !pending {
            start = n;
            first_open = [None; 6];
        }
        if ends.peek() == Some(&n) {
            ends.next();
            let unclosed = value.quoted || !value.containers.is_empty();
            if unclosed {
                data[start.max(released)..n].fill(false);
                released = n;
            }
            cargo_report_firsts(&mut required, &first_closed, &first_open, unclosed);
        }
        let in_value = pending || value.value_label(line).is_some();
        let primary = cargo_panic_matches(line, owner);
        let secondary = unknown_doc && cargo_panic_matches(line, native);
        let framed = n > 0 && lines[n - 1].trim().is_empty();
        let flags = [
            cargo_report_start(line),
            cargo_panic_names(line).next().is_some(),
            primary,
            secondary,
            framed && primary,
            framed && secondary,
        ];
        for (kind, matches) in flags.into_iter().enumerate() {
            if matches {
                if in_value {
                    first_open[kind].get_or_insert(n);
                } else {
                    first_closed[kind].get_or_insert(n);
                }
            }
        }
        cargo_value_quote_state(line, &mut value);
        if !value.quoted && !value.has_pending_value() {
            first_open = [None; 6];
        }
    }
    cargo_report_firsts(
        &mut required,
        &first_closed,
        &first_open,
        value.quoted || !value.containers.is_empty(),
    );
    (data, required)
}

fn cargo_merge_report_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, finish) in ranges {
        if start >= finish {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(finish);
        } else {
            merged.push((start, finish));
        }
    }
    merged
}

fn cargo_sibling_failure_report(
    output: &str,
    lines: &[&str],
    offsets: &[usize],
    frames: &[CargoSiblingReportFrame],
    (original, display_headers): (&[(usize, usize)], &[bool]),
    (name, binary): (&str, Option<&str>),
    owner_priority: &mut String,
) -> (String, usize, String) {
    let mut representative: HashMap<usize, &CargoSiblingReportFrame> = HashMap::new();
    let mut ranges = Vec::new();
    let mut allowed = HashSet::new();
    let mut required = HashSet::new();
    for frame in frames {
        // Prefer the earlier header when the value closes across a sibling.
        // Every alternative still contributes repair candidates below.
        representative
            .entry(frame.scope)
            .and_modify(|previous| {
                if !display_headers[previous.header] {
                    *previous = frame;
                }
            })
            .or_insert(frame);
        let start = frame.header + 1;
        ranges.push((start, frame.finish));
        let (data, firsts) =
            cargo_report_value_framings(&lines[start..frame.finish], &frame.endings, name, binary);
        allowed.extend(data.iter().enumerate().filter_map(|(n, data)| {
            (!data && cargo_report_start(lines[start + n])).then_some(start + n)
        }));
        required.extend(firsts.into_iter().map(|n| start + n));
    }
    // The selected reading remains possible, but never hides a sibling's
    // headed reading. Its text supplies repair candidates, not another
    // failure's displayed detail.
    for (start, finish) in original {
        ranges.push((*start, *finish));
        let (data, firsts) =
            cargo_report_value_framings(&lines[*start..*finish], &[], name, binary);
        allowed.extend(data.iter().enumerate().filter_map(|(n, data)| {
            (!data && cargo_report_start(lines[*start + n])).then_some(*start + n)
        }));
        required.extend(firsts.into_iter().map(|n| *start + n));
    }
    let ranges = cargo_merge_report_ranges(ranges);
    let parts: Vec<_> = ranges
        .iter()
        .map(|(start, finish)| &output[offsets[*start]..offsets[*finish]])
        .collect();
    let source: Vec<_> = ranges
        .iter()
        .flat_map(|(start, finish)| *start..*finish)
        .collect();
    let data: Vec<_> = source.iter().map(|n| !allowed.contains(n)).collect();
    let firsts: Vec<_> = source
        .iter()
        .enumerate()
        .filter_map(|(n, source)| required.contains(source).then_some(n))
        .collect();
    *owner_priority = cargo_owner_report_parts(&parts, name, binary, Some(&data), &firsts);
    let (count, priority) =
        cargo_report_candidate_parts_with_data(&parts, name, binary, Some(&data), &firsts);
    let mut chosen: Vec<_> = representative.values().copied().collect();
    chosen.sort_unstable_by_key(|frame| frame.header);
    let detail = chosen
        .iter()
        .map(|frame| {
            let finish = (frame.header + 1..frame.finish)
                .find(|n| {
                    display_headers[*n]
                        && cargo_detail_name(lines[*n])
                            .is_some_and(|other| failure_key(other) != failure_key(name))
                })
                .unwrap_or(frame.finish);
            join_block(&lines[frame.header + 1..finish])
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    (detail, count, priority)
}

fn cargo_report_start(line: &str) -> bool {
    cargo_panic_names(line).next().is_some()
        || line.trim_start().starts_with("Error:")
        || line
            .trim_start()
            .starts_with("note: test did not panic as expected")
}

fn cargo_failure_binary(binary: &str) -> Option<(&'static str, String)> {
    let binary = binary.trim_start();
    let (kind, path) = if let Some(target) = binary.strip_prefix("Running ") {
        let path = target
            .rsplit_once(" (")
            .and_then(|(_, path)| path.strip_suffix(')'))
            .unwrap_or(target);
        ("binary", path)
    } else {
        ("doctest", binary.strip_prefix("Doc-tests ")?)
    };
    let path = path.replace('\\', "/");
    let mut path = path.trim_start_matches("./").to_owned();
    if path.as_bytes().get(1) == Some(&b':') {
        let drive = path[..1].to_ascii_uppercase();
        path.replace_range(..1, &drive);
    }
    Some((kind, path))
}

fn cargo_binary_aliases(lines: &[&str]) -> HashMap<(&'static str, String), String> {
    let paths: HashSet<_> = lines
        .iter()
        .filter_map(|line| cargo_failure_binary(line))
        .collect();
    let absolute = |path: &str| {
        path.starts_with('/')
            || path.as_bytes().get(1) == Some(&b':') && path.as_bytes().get(2) == Some(&b'/')
    };
    paths
        .iter()
        .map(|(kind, path)| {
            // An explicit absolute path remains an identity. A relative
            // spelling aliases it only when the capture has one match.
            let canonical = if absolute(path) {
                path.clone()
            } else {
                let suffix = format!("/{path}");
                let mut matches = paths.iter().filter(|(other_kind, other)| {
                    kind == other_kind && absolute(other) && other.ends_with(&suffix)
                });
                let first = matches.next();
                match (first, matches.next()) {
                    (Some((_, first)), None) => first.clone(),
                    _ => path.clone(),
                }
            };
            ((*kind, path.clone()), canonical)
        })
        .collect()
}

/// Compare the selected framing with framings in which a captured section
/// remains open through a later compatible closing inventory. Every such
/// interval can contain printed complete runs, including genuine sequential
/// runs whose bytes are indistinguishable. Compatible nonoverlapping openings
/// form an acyclic sequence; search it for an actual framing without each
/// owner rather than letting one maximal opening hide another choice.
///
/// Counts and identity sets, rather than blank counts or report positions,
/// decide whether the alternative matters. Closed assertion values stay data.
pub(crate) fn cargo_ambiguity(output: &str, parsed: &ParsedTestOutput) -> Option<CargoAmbiguity> {
    analyze_cargo_ambiguity(output, parsed, None)
}

/// Test ownership across the same consistent framings used for failure tiers.
/// A line can be compiler output only when at least one framing leaves it
/// outside a test body. It is definite only when every framing does so.
pub(crate) struct CargoCompilerRegions {
    pub(crate) definite_test: Vec<bool>,
    pub(crate) possible_test: Vec<bool>,
}

pub(crate) fn cargo_compiler_regions(
    output: &str,
    parsed: &ParsedTestOutput,
) -> CargoCompilerRegions {
    let mut regions = CargoCompilerRegions {
        definite_test: parsed.detail_lines.clone(),
        possible_test: parsed.detail_lines.clone(),
    };
    let _ = analyze_cargo_ambiguity(output, parsed, Some(&mut regions));
    regions
}

fn analyze_cargo_ambiguity(
    output: &str,
    parsed: &ParsedTestOutput,
    compiler_regions: Option<&mut CargoCompilerRegions>,
) -> Option<CargoAmbiguity> {
    let lines: Vec<_> = output.lines().collect();
    let fallback = CargoStatusNames::default();
    let (_, headers) = cargo_detail_lines(&lines, &fallback);
    let status_names = CargoStatusNames::new(&lines, &headers, &parsed.failure_name_lines);
    let mut next_rerun = vec![None; lines.len()];
    let mut rerun = None;
    for (n, line) in lines.iter().enumerate().rev() {
        if cargo_rerun_target(line).is_some() {
            rerun = Some(*line);
        } else if cargo_suite_start(line) {
            rerun = None;
        }
        next_rerun[n] = rerun;
    }
    struct ClosingInventory<'a> {
        start: usize,
        finish: usize,
        rerun: Option<&'a str>,
        total: Option<u64>,
        counts: TestCounts,
        names: HashSet<&'a str>,
    }
    let mut endings = Vec::new();
    let mut inventories: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut list = None;
    let mut names = Vec::new();
    let mut quoted = vec![false; lines.len()];
    let mut passing_data = vec![false; lines.len()];
    let mut unclosed_value = false;
    let mut start = 0;
    while start < lines.len() {
        if !parsed.detail_lines[start] {
            start += 1;
            continue;
        }
        if !headers[start] {
            // Passing reports are captured data, including quotes and panic
            // text. They cannot open a failure value or a failure framing.
            quoted[start] = true;
            passing_data[start] = true;
            start += 1;
            continue;
        }
        let end = start
            + 1
            + parsed.detail_lines[start + 1..]
                .iter()
                .zip(&headers[start + 1..])
                .take_while(|(detail, header)| **detail && !**header)
                .count();
        // A printed value cannot authenticate ownership past this section.
        // Unclosed values leave both inventory readings available below.
        let (closed, unclosed) = cargo_closed_value_lines(&lines[start..end]);
        quoted[start..end].copy_from_slice(&closed);
        unclosed_value |= unclosed;
        start = end;
    }
    for (n, line) in lines.iter().enumerate() {
        if !quoted[n] {
            if *line == "failures:" {
                list = Some(n);
                names.clear();
            } else if let Some(name) = cargo_failure_name(line) {
                if list.is_some() {
                    names.push(failure_key(name));
                }
            } else if let Some(counts) = cargo_summary_counts(line) {
                if let Some(start) = list.take()
                    && names.len() as u64 == counts.failed
                {
                    for name in &names {
                        inventories.entry(name).or_default().push(endings.len());
                    }
                    endings.push(ClosingInventory {
                        start,
                        finish: n + 1,
                        rerun: next_rerun[n],
                        total: cargo_summary_running_total(line),
                        counts,
                        names: names.iter().copied().collect(),
                    });
                }
            } else if !line.trim().is_empty() {
                list = None;
            }
        }
    }
    let mut preceding_banners = Vec::with_capacity(lines.len());
    let mut preceding_counts = Vec::with_capacity(lines.len());
    let mut preceding_scope = Vec::with_capacity(lines.len());
    let mut count = None;
    let mut scope_start = 0;
    let mut expected_names: HashMap<usize, HashSet<&str>> = HashMap::new();
    let mut known_counts: HashMap<usize, TestCounts> = HashMap::new();
    let mut banner = None;
    let mut completions = vec![0_usize];
    let mut abort_prefixes = vec![0_usize];
    for (n, line) in lines.iter().enumerate() {
        if !parsed.detail_lines[n] && cargo_binary_identity(line).is_some() {
            banner = Some(*line);
            count = None;
            scope_start = n;
        }
        if !parsed.detail_lines[n]
            && let Some(running) = cargo_running_count(line.trim_start())
        {
            if count.is_some() {
                scope_start = n;
            }
            count = Some(running);
        }
        if !parsed.detail_lines[n]
            && let Some(name) = line
                .strip_prefix("test ")
                .and_then(|line| line.strip_suffix(" ... FAILED"))
        {
            expected_names
                .entry(scope_start)
                .or_default()
                .insert(failure_key(status_names.status_name(name)));
        }
        if !parsed.detail_lines[n] && line.starts_with("test ") {
            let known = known_counts.entry(scope_start).or_default();
            if line.ends_with(" ... ok") {
                known.passed += 1;
            } else if line.ends_with(" ... ignored") {
                known.ignored += 1;
            } else if line.ends_with(" ... FAILED") {
                known.failed += 1;
            }
        }
        preceding_banners.push(banner);
        preceding_counts.push(count);
        preceding_scope.push(scope_start);
        // Count once instead of scanning every later line for each owner.
        abort_prefixes.push(
            abort_prefixes[n]
                + usize::from(
                    !quoted[n]
                        && line
                            .trim_start()
                            .starts_with("process didn't exit successfully: "),
                ),
        );
        completions.push(
            completions[n]
                + usize::from(
                    !quoted[n]
                        && !parsed.detail_lines[n]
                        && (cargo_summary_counts(line).is_some()
                            || cargo_suite_start(line)
                            || *line == "failures:"
                            || cargo_rerun_target(line).is_some()
                            || cargo_failed_target_count(line).is_some()),
                ),
        );
        if !parsed.detail_lines[n] && cargo_summary_counts(line).is_some() {
            banner = None;
            count = None;
            scope_start = n + 1;
        }
    }
    let mut origins = CargoFramingOrigins::default();
    let mut candidate_headers = headers.clone();
    let mut display_headers = vec![false; lines.len()];
    let mut sibling_origins = CargoFramingOrigins::default();
    let sibling_boundaries = if !parsed.failures.is_empty() {
        let _ = parse_cargo_with_origins(output, Some(&mut origins));
        cargo_sibling_headers(
            &lines,
            parsed,
            &origins,
            &preceding_scope,
            &expected_names,
            &mut candidate_headers,
            &mut display_headers,
        )
    } else {
        Vec::new()
    };
    // Keep the selected reading and the reading bounded by every
    // corroborated sibling, including headers inside a printed value.
    let sibling_framing = (!sibling_boundaries.is_empty())
        .then(|| {
            parse_cargo_framed_with_origins(
                output,
                &lines,
                &status_names,
                parsed.detail_lines.clone(),
                candidate_headers.clone(),
                parsed.failure_name_lines.clone(),
                Some(&mut sibling_origins),
            )
        })
        .flatten();
    for n in &sibling_boundaries {
        quoted[*n] = false;
    }
    let mut header_positions: HashMap<&str, Vec<usize>> = HashMap::new();
    for (n, line) in lines.iter().enumerate() {
        if !quoted[n]
            && let Some(name) = cargo_detail_name(line)
        {
            header_positions
                .entry(failure_key(name))
                .or_default()
                .push(n);
        }
    }
    let mut compatible_endings = HashMap::new();
    let mut compatible_closing = |n: usize, end: &ClosingInventory<'_>| {
        if end.start <= n {
            return false;
        }
        *compatible_endings
            .entry((
                preceding_scope[n],
                preceding_banners[n],
                preceding_counts[n],
                end.start,
            ))
            .or_insert_with(|| {
                preceding_banners[n]
                    .zip(end.rerun)
                    .is_none_or(|(banner, rerun)| cargo_rerun_matches_binary(rerun, banner))
                    && preceding_counts[n]
                        .zip(end.total)
                        .is_none_or(|(declared, total)| declared == total)
                    && known_counts.get(&preceding_scope[n]).is_none_or(|known| {
                        end.counts.passed >= known.passed
                            && end.counts.failed >= known.failed
                            && end.counts.ignored >= known.ignored
                    })
                    && expected_names
                        .get(&preceding_scope[n])
                        .is_none_or(|expected| expected.is_subset(&end.names))
                    && end.names.iter().all(|name| {
                        header_positions.get(name).is_some_and(|positions| {
                            positions
                                .get(
                                    positions
                                        .partition_point(|position| *position < preceding_scope[n]),
                                )
                                .is_some_and(|position| *position < end.start)
                        })
                    })
            })
    };
    let mut alternative_details = parsed.detail_lines.clone();
    let headers_for_candidates = candidate_headers;
    let mut alternative_headers = headers;
    let mut alternative_names = parsed.failure_name_lines.clone();
    let mut changed = false;
    for (n, line) in lines.iter().enumerate() {
        if quoted[n] || !alternative_headers[n] {
            continue;
        }
        let Some(name) = cargo_detail_name(line) else {
            continue;
        };
        let Some(end) = inventories.get(failure_key(name)).and_then(|ends| {
            ends.iter()
                .rev()
                .map(|index| &endings[*index])
                .find(|end| compatible_closing(n, end))
                .map(|end| end.start)
        }) else {
            continue;
        };
        let inner_ending = inventories.get(failure_key(name)).is_some_and(|ends| {
            ends.iter()
                .map(|index| &endings[*index])
                .any(|inner| inner.start < end && compatible_closing(n, inner))
        });
        let abort_prefix = abort_prefixes[end] > abort_prefixes[n + 1];
        if !inner_ending && !abort_prefix {
            continue;
        }
        // Only competing selected boundaries affect the owner tiers. Ordinary
        // sibling headers do not close a captured section by themselves.
        let competes = completions[end] > completions[n + 1];
        if !competes {
            continue;
        }
        changed = true;
        for i in n + 1..end {
            alternative_details[i] = true;
            alternative_headers[i] = false;
            alternative_names[i] = false;
        }
    }
    let alternative = changed
        .then(|| {
            parse_cargo_framed(
                output,
                &lines,
                &status_names,
                alternative_details,
                alternative_headers,
                alternative_names,
            )
        })
        .flatten();
    let binary_aliases = cargo_binary_aliases(&lines);
    let key = |name: &str, binary: &Option<String>| {
        (
            binary
                .as_deref()
                .and_then(cargo_failure_binary)
                .map(|(kind, path)| {
                    let canonical = binary_aliases
                        .get(&(kind, path.clone()))
                        .cloned()
                        .unwrap_or(path);
                    format!("{kind}:{canonical}")
                }),
            failure_key(name).to_owned(),
        )
    };
    let mut observed_failures = HashMap::new();
    let mut observed_binary = None;
    for (n, line) in lines.iter().enumerate() {
        if parsed.detail_lines[n] {
            continue;
        }
        if !parsed.failure_name_lines[n] && cargo_binary_identity(line).is_some() {
            observed_binary = Some((*line).to_owned());
        }
        let status = line
            .strip_prefix("test ")
            .and_then(|line| line.strip_suffix(" ... FAILED"))
            .map(|name| status_names.status_name(name));
        let listed = parsed.failure_name_lines[n]
            .then(|| cargo_failure_name(line))
            .flatten();
        for (kind, name) in [(0, status), (1, listed)] {
            if let Some(name) = name {
                observed_failures
                    .entry(key(name, &observed_binary))
                    .or_insert([0_usize; 2])[kind] += 1;
            }
        }
        if !parsed.failure_name_lines[n] && cargo_summary_counts(line).is_some() {
            observed_binary = None;
        }
    }
    // A complete-looking ending can also introduce a partial following run.
    // Keep its framed identities as possible even when a later inconsistent
    // inventory makes the selected parser retain them as printed text.
    struct Opening {
        start: usize,
        ending: usize,
        identity: (Option<String>, String),
    }
    let mut body_ranges: HashMap<_, Vec<(usize, usize)>> = HashMap::new();
    let mut openings = Vec::new();
    let mut candidate_endings = vec![false; lines.len()];
    for (n, line) in lines
        .iter()
        .enumerate()
        .filter(|(n, _)| !quoted[*n] && headers_for_candidates[*n])
    {
        let Some(name) = cargo_detail_name(line) else {
            continue;
        };
        if let Some(ends) = inventories.get(failure_key(name)) {
            let mut first_closing = None;
            for index in ends {
                let end = &endings[*index];
                if !compatible_closing(n, end) {
                    continue;
                }
                candidate_endings[end.start] = true;
                let first = *first_closing.get_or_insert(end.start);
                let abort_prefix = abort_prefixes[end.start] > abort_prefixes[n + 1];
                if (first < end.start || abort_prefix)
                    && completions[end.start] > completions[n + 1]
                {
                    openings.push(Opening {
                        start: n + 1,
                        ending: *index,
                        identity: key(name, &preceding_banners[n].map(str::to_owned)),
                    });
                }
            }
        }
    }
    for opening in &openings {
        body_ranges
            .entry(opening.identity.clone())
            .or_default()
            .push((opening.start, endings[opening.ending].start));
    }
    let mut next_boundary = vec![lines.len(); lines.len()];
    let mut following = lines.len();
    for (n, line) in lines.iter().enumerate().rev() {
        next_boundary[n] = following;
        if !quoted[n]
            && (cargo_detail_name(line).is_some()
                || cargo_binary_identity(line).is_some()
                || candidate_endings[n])
        {
            following = n;
        }
    }
    let mut raw_candidates = std::collections::BTreeMap::new();
    let mut candidate_binary = None;
    let mut candidate_run = false;
    let mut seen_in_run = HashSet::new();
    for (n, line) in lines.iter().enumerate() {
        // Quoting captured text does not authenticate an aborted child run.
        // Keep those observed identities possible; the selected parser still
        // treats assertion values as data for definite ownership.
        if passing_data[n] {
            continue;
        }
        if candidate_endings[n]
            || parsed.detail_lines[n]
                && line
                    .trim_start()
                    .starts_with("process didn't exit successfully: ")
        {
            candidate_run = true;
            candidate_binary = None;
            seen_in_run.clear();
            continue;
        }
        if !candidate_run {
            continue;
        }
        if parsed.detail_lines[n] && cargo_suite_start(line) {
            changed = true;
        }

        if cargo_binary_identity(line).is_some() {
            candidate_binary = Some((*line).to_owned());
            seen_in_run.clear();
        }
        let header = cargo_detail_name(line);
        let status = line
            .strip_prefix("test ")
            .and_then(|line| line.strip_suffix(" ... FAILED"))
            .map(|name| status_names.status_name(name));
        let Some(name) = header.or(status) else {
            continue;
        };
        let identity = key(name, &candidate_binary);
        if header.is_some() {
            body_ranges
                .entry(identity.clone())
                .or_default()
                .push((n + 1, next_boundary[n]));
        }
        let fresh = seen_in_run.insert(identity.clone());
        let detail = header.map_or_else(String::new, |_| lines[n + 1..next_boundary[n]].join("\n"));
        let entry: &mut (String, Option<String>, usize, String) = raw_candidates
            .entry(identity)
            .or_insert_with(|| (name.to_owned(), candidate_binary.clone(), 0, String::new()));
        if fresh {
            entry.2 += 1;
        }
        if !detail.is_empty() && !entry.3.contains(&detail) {
            entry.3.push_str(&detail);
            entry.3.push('\n');
        }
    }
    let mut definite_keys: HashSet<_> = parsed
        .failures
        .iter()
        .zip(&parsed.failure_binaries)
        .map(|(failure, binary)| key(&failure.name, binary))
        .collect();
    if let Some(alternative) = &alternative {
        let keys: HashSet<_> = alternative
            .failures
            .iter()
            .zip(&alternative.failure_binaries)
            .map(|(failure, binary)| key(&failure.name, binary))
            .collect();
        definite_keys.retain(|identity| keys.contains(identity));
    }
    let mut witnesses = Vec::new();
    if let Some(framing) = sibling_framing {
        let keys: HashSet<_> = framing
            .failures
            .iter()
            .zip(&framing.failure_binaries)
            .map(|(failure, binary)| key(&failure.name, binary))
            .collect();
        definite_keys.retain(|identity| keys.contains(identity));
        witnesses.push(framing);
    }
    let framing_for = |choices: &[usize]| {
        let mut details = parsed.detail_lines.clone();
        let mut headers = headers_for_candidates.clone();
        let mut names = parsed.failure_name_lines.clone();
        for index in choices {
            let opening = &openings[*index];
            for n in opening.start..endings[opening.ending].start {
                details[n] = true;
                headers[n] = false;
                names[n] = false;
            }
        }
        parse_cargo_framed(output, &lines, &status_names, details, headers, names)
    };
    // A shorter closing may introduce an identity absent from both the
    // selected and maximal framings. Retain that identity as possible too.
    let mut known_keys: HashSet<_> = parsed
        .failures
        .iter()
        .zip(&parsed.failure_binaries)
        .map(|(failure, binary)| key(&failure.name, binary))
        .collect();
    if let Some(alternative) = &alternative {
        known_keys.extend(
            alternative
                .failures
                .iter()
                .zip(&alternative.failure_binaries)
                .map(|(failure, binary)| key(&failure.name, binary)),
        );
    }
    known_keys.extend(raw_candidates.keys().cloned());
    for (index, opening) in openings.iter().enumerate() {
        let ending = &endings[opening.ending];
        if ending
            .names
            .iter()
            .all(|name| known_keys.contains(&(opening.identity.0.clone(), (*name).to_owned())))
        {
            continue;
        }
        if let Some(witness) = framing_for(&[index]) {
            let keys: HashSet<_> = witness
                .failures
                .iter()
                .zip(&witness.failure_binaries)
                .map(|(failure, binary)| key(&failure.name, binary))
                .collect();
            let changes = keys.iter().any(|identity| !known_keys.contains(identity))
                || definite_keys
                    .iter()
                    .any(|identity| !keys.contains(identity));
            known_keys.extend(keys.iter().cloned());
            definite_keys.retain(|identity| keys.contains(identity));
            if changes {
                witnesses.push(witness);
            }
        }
    }
    if !openings.is_empty() || !sibling_boundaries.is_empty() {
        if origins.details.is_empty() {
            let _ = parse_cargo_with_origins(output, Some(&mut origins));
        }
        for (start, finish, binary, name) in origins.details.iter().chain(&sibling_origins.details)
        {
            body_ranges
                .entry(key(name, binary))
                .or_default()
                .push((*start, *finish));
        }
    }
    if !openings.is_empty() && !definite_keys.is_empty() {
        // A maximal opening can hide another opening. Search the acyclic
        // sequence of nonoverlapping choices for each still-definite owner.
        // Keep short compatible closings too: they can leave a later opening
        // available, while the last closing would hide it.
        let mut positions: HashMap<_, Vec<usize>> = HashMap::new();
        for (line, binary, name) in &origins.failures {
            let identity = key(name, binary);
            if definite_keys.contains(&identity) {
                positions.entry(identity).or_default().push(*line);
            }
        }
        let mut starts: HashMap<_, Vec<usize>> = HashMap::new();
        for (index, opening) in openings.iter().enumerate() {
            starts.entry(opening.start).or_default().push(index);
        }
        let first_opening = openings
            .iter()
            .map(|opening| opening.start)
            .min()
            .unwrap_or(0);
        let mut identities: Vec<_> = definite_keys.iter().cloned().collect();
        identities.sort_unstable();
        #[derive(Clone, Copy)]
        struct Step {
            from: usize,
            opening: Option<usize>,
        }
        for identity in identities {
            if !definite_keys.contains(&identity) {
                continue;
            }
            let Some(positions) = positions.get(&identity) else {
                continue;
            };
            if positions.iter().any(|line| *line < first_opening) {
                continue;
            }
            let mut blocked = vec![false; lines.len()];
            for line in positions {
                blocked[*line] = true;
            }
            let mut previous = vec![None; lines.len() + 1];
            previous[0] = Some(Step {
                from: 0,
                opening: None,
            });
            for n in 0..lines.len() {
                if previous[n].is_none() {
                    continue;
                }
                if !blocked[n] && previous[n + 1].is_none() {
                    previous[n + 1] = Some(Step {
                        from: n,
                        opening: None,
                    });
                }
                if let Some(choices) = starts.get(&n) {
                    for index in choices {
                        let opening = &openings[*index];
                        let ending = &endings[opening.ending];
                        if opening.identity.0 == identity.0
                            && ending.names.contains(identity.1.as_str())
                        {
                            continue;
                        }
                        if previous[ending.finish].is_none() {
                            previous[ending.finish] = Some(Step {
                                from: n,
                                opening: Some(*index),
                            });
                        }
                    }
                }
            }
            if previous[lines.len()].is_none() {
                continue;
            }
            let mut choices = Vec::new();
            let mut at = lines.len();
            while at > 0 {
                let Some(step) = previous[at] else {
                    break;
                };
                if let Some(index) = step.opening {
                    choices.push(index);
                }
                at = step.from;
            }
            if at != 0 {
                continue;
            }
            if let Some(witness) = framing_for(&choices) {
                let keys: HashSet<_> = witness
                    .failures
                    .iter()
                    .zip(&witness.failure_binaries)
                    .map(|(failure, binary)| key(&failure.name, binary))
                    .collect();
                if !keys.contains(&identity) {
                    definite_keys.retain(|identity| keys.contains(identity));
                    witnesses.push(witness);
                }
            }
        }
    }
    let mut entries: Vec<(bool, CargoFailureOccurrence)> = Vec::new();
    let mut indexes: HashMap<(Option<String>, String), usize> = HashMap::new();
    let mut original_details: Vec<Vec<&str>> = Vec::new();
    let mut report_ambiguous = unclosed_value || !sibling_boundaries.is_empty();
    for (source, framing) in std::iter::once((0, parsed))
        .chain(alternative.as_ref().map(|alt| (1, alt)))
        .chain(witnesses.iter().map(|witness| (2, witness)))
    {
        let mut framing_occurrences = HashMap::new();
        for (failure, binary) in framing.failures.iter().zip(&framing.failure_binaries) {
            let identity = key(&failure.name, binary);
            let appearances = framing_occurrences.entry(identity.clone()).or_insert(0);
            *appearances += 1;
            if let Some(index) = indexes.get(&identity).copied() {
                let (_, entry): &mut (bool, CargoFailureOccurrence) = &mut entries[index];
                entry.occurrences = entry.occurrences.max(*appearances);
                if source == 0 {
                    original_details[index].push(&failure.detail);
                } else if original_details[index]
                    .iter()
                    .all(|detail| failure.detail.contains(detail))
                {
                    // The open-section framing already contains these same
                    // bytes. Replace the selection, rather than duplicating
                    // reports and inflating the panic-candidate count.
                    entry.failure.detail = format!(
                        "{}{}",
                        binary
                            .as_ref()
                            .map_or(String::new(), |binary| format!("{binary}\n")),
                        failure.detail
                    );
                    continue;
                }
                if !entry.failure.detail.contains(&failure.detail) {
                    entry
                        .failure
                        .detail
                        .push_str(&format!("\n{}", failure.detail));
                }
                continue;
            }
            let definite = source == 0 && definite_keys.contains(&identity);
            let (report_candidates, priority) =
                cargo_report_candidates(&failure.detail, &failure.name, binary.as_deref());
            report_ambiguous |= report_candidates > 1;
            let detail = format!(
                "{}{}",
                binary
                    .as_ref()
                    .map_or(String::new(), |binary| format!("{binary}\n")),
                failure.detail
            );
            indexes.insert(identity, entries.len());
            original_details.push(vec![&failure.detail]);
            entries.push((
                definite,
                CargoFailureOccurrence {
                    binary: binary.clone(),
                    failure: TestFailure {
                        name: failure.name.clone(),
                        detail,
                    },
                    occurrences: *appearances,
                    report_candidates,
                    repair_candidates: priority,
                },
            ));
        }
    }
    let first_header = headers_for_candidates.iter().position(|header| *header);
    let mut raw_candidates: Vec<_> = raw_candidates.into_iter().collect();
    raw_candidates.sort_unstable_by(|(first, _), (second, _)| first.cmp(second));
    for (identity, (name, binary, occurrences, detail)) in raw_candidates {
        if let Some(index) = indexes.get(&identity).copied() {
            let initial = first_header.is_some_and(|n| {
                let binary = preceding_banners[n].map(str::to_owned);
                let first = key(cargo_detail_name(lines[n]).unwrap_or_default(), &binary);
                first == identity
                    || first.0 == identity.0
                        && expected_names
                            .get(&preceding_scope[n])
                            .is_some_and(|names| names.contains(identity.1.as_str()))
            });
            let appearances = occurrences + usize::from(initial);
            if appearances > entries[index].1.occurrences {
                changed = true;
                entries[index].1.occurrences = appearances;
            }
        } else {
            changed = true;
            entries.push((
                false,
                CargoFailureOccurrence {
                    binary: binary.clone(),
                    failure: TestFailure {
                        name,
                        detail: format!(
                            "{}{}",
                            binary
                                .as_ref()
                                .map_or(String::new(), |binary| format!("{binary}\n")),
                            detail
                        ),
                    },
                    occurrences,
                    report_candidates: 0,
                    repair_candidates: String::new(),
                },
            ));
        }
    }
    if let Some(regions) = compiler_regions {
        // Union the possible body ranges without repeatedly walking overlapping
        // alternatives. The selected framing alone is not ownership proof.
        let mut starts = vec![0_usize; lines.len() + 1];
        let mut finishes = vec![0_usize; lines.len() + 1];
        for ranges in body_ranges.values() {
            for (start, finish) in ranges {
                starts[*start] += 1;
                finishes[*finish] += 1;
            }
        }
        let mut depth = 0;
        for n in 0..lines.len() {
            depth += starts[n];
            depth -= finishes[n];
            regions.possible_test[n] |= depth > 0;
        }
        // A compatible closing inventory can leave Cargo-level output before
        // the next suite even when the selected framing keeps that text in a
        // longer test body. Such diagnostics are possible, never definite.
        let mut cargo_starts = vec![false; lines.len() + 1];
        for ending in &endings {
            if candidate_endings[ending.start] {
                cargo_starts[ending.finish] = true;
            }
        }
        let mut in_cargo = false;
        for (n, line) in lines.iter().enumerate() {
            in_cargo |= cargo_starts[n]
                || parsed.detail_lines[n]
                    && !quoted[n]
                    && line
                        .trim_start()
                        .starts_with("process didn't exit successfully: ");
            // A later suite banner is still outside a captured test body.
            // Only its actual failure section re-establishes test ownership.
            if !quoted[n] && cargo_detail_name(line).is_some() {
                in_cargo = false;
            }
            if in_cargo {
                regions.definite_test[n] = false;
            }
        }
    }
    let mut offsets = vec![0];
    if !body_ranges.is_empty() {
        for line in output.split_inclusive('\n') {
            offsets.push(offsets.last().copied().unwrap_or(0) + line.len());
        }
    }
    let report_headers: Vec<_> = headers_for_candidates
        .iter()
        .enumerate()
        .filter_map(|(n, header)| header.then_some(n))
        .collect();
    let sibling_frames = cargo_sibling_report_frames(
        &lines,
        parsed,
        &origins,
        &preceding_scope,
        &expected_names,
        &sibling_boundaries,
    );
    let mut frames_by_owner: HashMap<_, Vec<_>> = HashMap::new();
    for frame in sibling_frames {
        if let Some(name) = cargo_detail_name(lines[frame.header]) {
            let binary = preceding_banners[frame.header].map(str::to_owned);
            frames_by_owner
                .entry(key(name, &binary))
                .or_default()
                .push(frame);
        }
    }
    let mut owner_report_priorities = Vec::with_capacity(entries.len());
    for (_, entry) in &mut entries {
        if let Some([statuses, listed]) =
            observed_failures.get(&key(&entry.failure.name, &entry.binary))
        {
            entry.occurrences = entry.occurrences.max(*statuses).max(*listed);
        }
        let identity = key(&entry.failure.name, &entry.binary);
        if let Some(frames) = frames_by_owner.get(&identity) {
            let original: Vec<_> = origins
                .details
                .iter()
                .filter(|(_, _, binary, name)| key(name, binary) == identity)
                .map(|(start, finish, _, _)| (*start, *finish))
                .collect();
            let mut owner_priority = String::new();
            let (detail, count, priority) = cargo_sibling_failure_report(
                output,
                &lines,
                &offsets,
                frames,
                (&original, &display_headers),
                (&entry.failure.name, entry.binary.as_deref()),
                &mut owner_priority,
            );
            entry.failure.detail = format!(
                "{}{}",
                entry
                    .binary
                    .as_ref()
                    .map_or(String::new(), |binary| format!("{binary}\n")),
                detail
            );
            entry.report_candidates = count;
            entry.repair_candidates = priority;
            owner_report_priorities.push(owner_priority);
            report_ambiguous |= count > 1;
            continue;
        }
        let owner_priority;
        let (count, priority) = if let Some(ranges) = body_ranges.get_mut(&identity) {
            // An alternative framing may keep a captured section open
            // across later suites. That affects ownership certainty,
            // but each corroborated sibling still owns its own report.
            // Keep the wider ranges above for compiler ownership only.
            let mut separated = false;
            for (start, finish) in ranges.iter_mut() {
                if let Some(header) =
                    report_headers.get(report_headers.partition_point(|header| *header < *start))
                    && *header < *finish
                {
                    *finish = *header;
                    separated = true;
                }
            }
            // Merge physical source ranges before scanning reports: the same
            // report can belong to several framings, but is one candidate.
            ranges.sort_unstable();
            let mut merged: Vec<(usize, usize)> = Vec::new();
            for (start, finish) in ranges.iter().copied() {
                if let Some(last) = merged.last_mut()
                    && start <= last.1
                {
                    last.1 = last.1.max(finish);
                } else {
                    merged.push((start, finish));
                }
            }
            let parts: Vec<_> = merged
                .iter()
                .map(|(start, finish)| &output[offsets[*start]..offsets[*finish]])
                .collect();
            if separated {
                let detail = parts
                    .iter()
                    .map(|part| join_block(&part.lines().collect::<Vec<_>>()))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                entry.failure.detail = format!(
                    "{}{}",
                    entry
                        .binary
                        .as_ref()
                        .map_or(String::new(), |binary| format!("{binary}\n")),
                    detail
                );
            }
            owner_priority = cargo_owner_report_parts(
                &parts,
                &entry.failure.name,
                entry.binary.as_deref(),
                None,
                &[],
            );
            cargo_report_candidate_parts(&parts, &entry.failure.name, entry.binary.as_deref())
        } else {
            owner_priority = cargo_owner_report_parts(
                &[&entry.failure.detail],
                &entry.failure.name,
                entry.binary.as_deref(),
                None,
                &[],
            );
            cargo_report_candidates(
                &entry.failure.detail,
                &entry.failure.name,
                entry.binary.as_deref(),
            )
        };
        entry.report_candidates = count;
        entry.repair_candidates = priority;
        owner_report_priorities.push(owner_priority);
        report_ambiguous |= count > 1;
    }
    if !changed && !report_ambiguous {
        return None;
    }
    let owner_report_priorities = entries
        .iter()
        .zip(owner_report_priorities)
        .filter_map(|((definite, _), priority)| definite.then_some(priority))
        .collect();
    let (definite, possible): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|(definite, _)| *definite);
    Some(CargoAmbiguity {
        owner_report_priorities,
        definite_failures: definite.into_iter().map(|(_, entry)| entry).collect(),
        possible_failures: possible.into_iter().map(|(_, entry)| entry).collect(),
        disclosure: CARGO_DISCLOSURE.to_owned(),
        printed_framing: {
            let mut seen = HashSet::new();
            lines
                .iter()
                .enumerate()
                .filter_map(|(n, line)| {
                    let following_binary = cargo_detail_name(line).is_some()
                        && lines
                            .get(n + 1)
                            .is_some_and(|next| cargo_binary_identity(next).is_some());
                    if quoted[n]
                        || !(parsed.failure_name_lines[n]
                            || line.starts_with("test result: FAILED")
                            || cargo_rerun_target(line).is_some()
                            || following_binary)
                    {
                        return None;
                    }
                    let text = if following_binary {
                        format!("{line}\n{}", lines[n + 1])
                    } else {
                        (*line).to_owned()
                    };
                    if seen.insert(text.clone()) {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect()
        },
    })
}

fn cargo_failure_identity(label: &str, entry: &CargoFailureOccurrence) -> String {
    let mut out = format!(
        "{label}: {} ({} occurrences)\n",
        entry.failure.name, entry.occurrences
    );
    if let Some(binary) = &entry.binary {
        let _ = writeln!(out, "{binary}");
    }
    out
}

// Keep source ownership while choosing the reports used in a small view.
// Rendered candidate text can contain quoted values and cannot supply that mask.
fn cargo_owner_report_parts(
    parts: &[&str],
    name: &str,
    binary: Option<&str>,
    source_data: Option<&[bool]>,
    required: &[usize],
) -> String {
    let lines: Vec<_> = parts.iter().flat_map(|part| part.lines()).collect();
    let mut data = source_data.map_or_else(
        || {
            parts
                .iter()
                .flat_map(|part| cargo_closed_value_lines(&part.lines().collect::<Vec<_>>()).0)
                .collect()
        },
        <[bool]>::to_vec,
    );
    let doctest = binary.map_or_else(
        || name.contains(" (line "),
        |binary| binary.trim_start().starts_with("Doc-tests "),
    );
    let own_panic = |line: &str| {
        cargo_panic_matches(line, failure_key(name)) || doctest && cargo_panic_matches(line, "main")
    };
    let should_panic = name.ends_with(" - should panic");
    for (n, line) in lines.iter().enumerate() {
        if cargo_panic_names(line).next().is_some() && !own_panic(line)
            || should_panic && line.trim_start().starts_with("Error:")
        {
            data[n] = true;
        }
    }
    let required: Vec<_> = required.iter().copied().filter(|n| !data[*n]).collect();
    let (count, priority) =
        cargo_report_candidate_parts_preferred(parts, name, binary, Some(&data), &required, true);
    if count > 1
        && let Some((_, reports)) = priority.split_once('\n')
    {
        reports.to_owned()
    } else {
        priority
    }
}

/// Selected reports precede the possible-failure index. Printed framing stays
/// in the full capture and cannot spend the definite failure's repair budget.
fn cargo_definite_failure_body(entry: &CargoFailureOccurrence, budget: usize) -> String {
    cargo_definite_failure_body_fitted(entry, budget, false)
}

fn cargo_definite_failure_body_fitted(
    entry: &CargoFailureOccurrence,
    budget: usize,
    exact: bool,
) -> String {
    if entry.repair_candidates.is_empty() {
        return cargo_failure_identity("definite failure", entry);
    }
    let mut text = entry.repair_candidates.as_str();
    let mut out = format!(
        "definite failure: {} ({} occurrences)\n",
        entry.failure.name, entry.occurrences
    );
    if entry.report_candidates > 1
        && let Some((disclosure, reports)) = text.split_once('\n')
    {
        let _ = writeln!(out, "{disclosure}");
        text = reports;
    }
    if let Some(reports) = text.strip_suffix(CARGO_BODY_SHORTENED) {
        out.push_str(CARGO_BODY_SHORTENED);
        text = reports;
    }
    if let Some(binary) = &entry.binary {
        let _ = writeln!(out, "{binary}");
        text = text
            .strip_prefix(binary)
            .and_then(|text| text.strip_prefix('\n'))
            .unwrap_or(text);
    }
    let _ = writeln!(out, "test {} ... FAILED", entry.failure.name);
    let available = budget
        .saturating_sub(
            crate::provider_request_text_projection_bytes(&out)
                + crate::provider_request_text_projection_bytes(CARGO_BODY_SHORTENED)
                + 4,
        )
        .min(4096);
    let mut snippet = cargo_excerpt(text, available);
    while crate::provider_request_text_projection_bytes(&snippet) > available && !snippet.is_empty()
    {
        let length = if exact {
            let excess = crate::provider_request_text_projection_bytes(&snippet)
                .saturating_sub(available)
                .max(1);
            snippet.len().saturating_sub(excess)
        } else {
            snippet.len() * 3 / 4
        };
        snippet.truncate(snippet.floor_char_boundary(length));
    }
    out.push_str(&snippet);
    out.push('\n');
    if snippet.len() < text.len() {
        out.push_str(CARGO_BODY_SHORTENED);
    }
    out
}

fn cargo_priority_failure_body(
    entry: &CargoFailureOccurrence,
    primary: &str,
    budget: usize,
    keep_context: bool,
) -> String {
    let mut prioritized = entry.clone();
    let mut text = String::new();
    let mut reports = entry.repair_candidates.as_str();
    if entry.report_candidates > 1
        && let Some((disclosure, body)) = reports.split_once('\n')
    {
        let _ = writeln!(
            text,
            "{}; see full output",
            disclosure.split(';').next().unwrap_or(disclosure)
        );
        reports = body;
    }
    text.push_str(primary);
    text.push('\n');
    if keep_context {
        text.push_str(reports);
    }
    prioritized.repair_candidates = text;
    cargo_definite_failure_body_fitted(&prioritized, budget, true)
}

/// Select definite repair bodies before bounded identity indexes. The caller
/// reserves its paging hint; the disclosure and exact omissions are reserved here.
fn bounded_cargo_failure_index(ambiguity: &CargoAmbiguity, header: &str, budget: usize) -> String {
    let mut out = header.to_owned();
    let tiers = [
        ("definite", &ambiguity.definite_failures),
        ("possible", &ambiguity.possible_failures),
    ];
    let mut remaining = [tiers[0].1.len(), tiers[1].1.len()];
    let omissions = |counts: [usize; 2]| -> String {
        tiers
            .iter()
            .zip(counts)
            .filter(|(_, count)| *count > 0)
            .map(|((label, _), count)| {
                format!("{count} more {label} failures omitted; see full output\n")
            })
            .collect()
    };
    let mut retained_bodies = vec![false; ambiguity.definite_failures.len()];
    let share_reports = crate::provider_request_text_projection_bytes(&out)
        + ambiguity
            .definite_failures
            .iter()
            .map(|entry| {
                crate::provider_request_text_projection_bytes(&cargo_definite_failure_body(
                    entry,
                    usize::MAX,
                ))
            })
            .sum::<usize>()
        + crate::provider_request_text_projection_bytes(&omissions([0, remaining[1]]))
        > budget
        && !ambiguity.owner_report_priorities.is_empty()
        && {
            let reserved = crate::provider_request_text_projection_bytes(&out)
                + crate::provider_request_text_projection_bytes(&omissions([
                    remaining[0].saturating_sub(1),
                    remaining[1],
                ]));
            let per_owner = budget.saturating_sub(reserved) / remaining[0].max(1);
            ambiguity
                .definite_failures
                .iter()
                .zip(&ambiguity.owner_report_priorities)
                .all(|(entry, primary)| {
                    let basic = primary.lines().take(2).collect::<Vec<_>>().join("\n");
                    let body = cargo_priority_failure_body(entry, &basic, usize::MAX, false);
                    crate::provider_request_text_projection_bytes(&body)
                        + 2 * crate::provider_request_text_projection_bytes(CARGO_BODY_SHORTENED)
                        + 4
                        <= per_owner
                })
        };
    // Whole reports first, then shortened reports, then bare identities.
    for shorten in [false, true] {
        if share_reports && !shorten {
            continue;
        }
        for (n, entry) in ambiguity.definite_failures.iter().enumerate() {
            if retained_bodies[n] {
                continue;
            }
            let after = [remaining[0] - 1, remaining[1]];
            let reserved = crate::provider_request_text_projection_bytes(&out)
                + crate::provider_request_text_projection_bytes(&omissions(after));
            let body_budget = if shorten {
                let available = budget.saturating_sub(reserved);
                if share_reports {
                    // Every remaining owner gets a report allowance before
                    // earlier owners can spend it on additional candidates.
                    available / remaining[0].max(1)
                } else {
                    available
                }
            } else {
                usize::MAX
            };
            let body = if share_reports
                && ambiguity.definite_failures.len() > 1
                && let Some(primary) = ambiguity
                    .owner_report_priorities
                    .get(n)
                    .filter(|text| !text.is_empty())
            {
                cargo_priority_failure_body(entry, primary, body_budget, true)
            } else {
                cargo_definite_failure_body(entry, body_budget)
            };
            if reserved + crate::provider_request_text_projection_bytes(&body) <= budget {
                out.push_str(&body);
                retained_bodies[n] = true;
                remaining = after;
            }
        }
    }
    for (tier, (label, entries)) in tiers.iter().enumerate() {
        for (n, entry) in entries.iter().enumerate() {
            if tier == 0 && retained_bodies[n] {
                continue;
            }
            let identity = cargo_failure_identity(&format!("{label} failure"), entry);
            let mut after = remaining;
            after[tier] -= 1;
            let cost = crate::provider_request_text_projection_bytes(&out)
                + crate::provider_request_text_projection_bytes(&identity)
                + crate::provider_request_text_projection_bytes(&omissions(after));
            if cost > budget {
                break;
            }
            out.push_str(&identity);
            remaining = after;
        }
    }
    out.push_str(&omissions(remaining));
    out
}

pub(crate) fn render_cargo_ambiguity(ambiguity: &CargoAmbiguity, budget: usize) -> String {
    let mut out = format!(
        "cargo test: {} definite failures; {} possible failures; totals unknown\n{}\n",
        ambiguity.definite_failures.len(),
        ambiguity.possible_failures.len(),
        ambiguity.disclosure
    );
    let header_len = out.len();
    let entries: Vec<_> = [
        ("definite failure", &ambiguity.definite_failures),
        ("possible failure", &ambiguity.possible_failures),
    ]
    .into_iter()
    .flat_map(|(label, entries)| entries.iter().map(move |entry| (label, entry)))
    .collect();
    // Reserve the identity index before captured text. When it exceeds the
    // output cap, retain whole entries and disclose exact omissions by tier.
    for (label, entry) in &entries {
        let _ = writeln!(
            out,
            "{label}: {} ({} occurrences)",
            entry.failure.name, entry.occurrences
        );
        if let Some(binary) = &entry.binary {
            let _ = writeln!(out, "{binary}");
        }
    }
    let definite_repair_reserve = ambiguity
        .definite_failures
        .iter()
        .map(|entry| {
            // The normal view also adds a numbered repair heading.
            crate::provider_request_text_projection_bytes(&cargo_definite_failure_body(
                entry,
                usize::MAX,
            )) + 64
        })
        .sum::<usize>();
    if crate::provider_request_text_projection_bytes(&out) + definite_repair_reserve > budget {
        return bounded_cargo_failure_index(ambiguity, &out[..header_len], budget);
    }
    let mut printed = String::new();
    let mut printed_available = (budget / 3)
        .min(4096)
        .min(budget.saturating_sub(
            crate::provider_request_text_projection_bytes(&out) + definite_repair_reserve,
        ))
        .saturating_sub(128);
    let mut omitted = 0;
    for line in &ambiguity.printed_framing {
        let cost = crate::provider_request_text_projection_bytes(line) + 2;
        if cost <= printed_available {
            printed_available -= cost;
            printed.push_str(line);
            printed.push('\n');
        } else {
            omitted += line.lines().count();
        }
    }
    if !printed.is_empty() {
        printed = format!("printed test output (totals unknown):\n```text\n{printed}```\n");
        if omitted > 0 {
            let _ = writeln!(printed, "{omitted} more printed lines; see full output");
        }
    }
    let mut available = budget.saturating_sub(
        crate::provider_request_text_projection_bytes(&out)
            + crate::provider_request_text_projection_bytes(&printed),
    );
    for (n, (label, entry)) in entries.iter().enumerate() {
        let mut heading = format!("repair candidates for failure owner {}:\n", n + 1);
        let mut text = if entry.repair_candidates.is_empty() {
            entry.failure.detail.as_str()
        } else {
            entry.repair_candidates.as_str()
        };
        if entry.report_candidates > 1
            && let Some((disclosure, reports)) = text.split_once('\n')
        {
            let _ = writeln!(heading, "{disclosure}");
            text = reports;
        }
        if let Some(reports) = text.strip_suffix(CARGO_BODY_SHORTENED) {
            heading.push_str(CARGO_BODY_SHORTENED);
            text = reports;
        }
        if let Some(binary) = &entry.binary {
            let _ = writeln!(heading, "{binary}");
            text = text
                .strip_prefix(binary)
                .and_then(|text| text.strip_prefix('\n'))
                .unwrap_or(text);
        }
        if *label == "definite failure" {
            let _ = writeln!(heading, "test {} ... FAILED", entry.failure.name);
        } else {
            let _ = writeln!(heading, "possible failure: {}", entry.failure.name);
        }
        let heading_cost = crate::provider_request_text_projection_bytes(&heading);
        let cap = if *label == "definite failure" {
            available.saturating_sub(heading_cost).min(4096)
        } else {
            available.saturating_sub(heading_cost) / (entries.len() - n)
        };
        let mut snippet = cargo_excerpt(text, cap.min(4096));
        while crate::provider_request_text_projection_bytes(&snippet) + 2 > cap
            && !snippet.is_empty()
        {
            snippet.truncate(snippet.floor_char_boundary(snippet.len() * 3 / 4));
        }
        if !snippet.is_empty() {
            out.push_str(&heading);
            out.push_str(&snippet);
            out.push('\n');
            available = available.saturating_sub(
                heading_cost + crate::provider_request_text_projection_bytes(&snippet) + 2,
            );
        }
    }
    out.push_str(&printed);
    out
}

pub(crate) struct ParsedTestOutput {
    pub(crate) counts: Option<TestCounts>,
    pub(crate) failures: Vec<TestFailure>,
    // Cargo-only presentation context; no persisted or public format change.
    pub(crate) failure_binaries: Vec<Option<String>>,
    // Shared framing for counting and both Rust presentation scanners.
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
            && let Some(mut parsed) = (spec.parse)(&stripped)
        {
            let cargo_ambiguity = (spec.format == TestOutputFormat::CargoTest)
                .then(|| cargo_ambiguity(&stripped, &parsed))
                .flatten();
            if let Some(ambiguity) = cargo_ambiguity {
                return TestRunSummary {
                    format: spec.format,
                    counts: None,
                    failures: ambiguity
                        .definite_failures
                        .iter()
                        .map(|entry| entry.failure.clone())
                        .collect(),
                    cargo_ambiguity: Some(ambiguity),
                };
            }
            add_public_failure_context(&mut parsed);
            return TestRunSummary {
                format: spec.format,
                counts: parsed.counts,
                failures: parsed.failures,
                cargo_ambiguity: None,
            };
        }
    }
    TestRunSummary::unknown()
}

// Context belongs in public summaries, not in the parser's stdout data.
// Keeping it separate prevents identity-only entries from outranking real
// bodies and keeps quoted copies of a binary header intact.
fn add_public_failure_context(parsed: &mut ParsedTestOutput) {
    for (failure, binary) in parsed.failures.iter_mut().zip(&parsed.failure_binaries) {
        if let Some(binary) = binary {
            failure.detail = format!("{binary}\n{}", failure.detail);
        }
    }
}

// ---------------------------------------------------------------- cargo test

fn detect_cargo(output: &str) -> bool {
    if output.lines().any(|line| {
        line.starts_with("test result: ") || line.trim_start().starts_with("test result: ")
    }) {
        return true;
    }
    if detect_other_test_format(output) {
        return false;
    }
    let mut after_failures = false;
    let has_failure_list = output.lines().any(|line| {
        if line == "failures:" {
            after_failures = true;
        } else if after_failures && !line.trim().is_empty() {
            after_failures = false;
            return cargo_failure_name(line).is_some();
        }
        false
    });
    // A lost footer does not erase the suite and failure-header framing.
    has_failure_list
        || (output.lines().any(|line| cargo_detail_name(line).is_some())
            && output.lines().any(cargo_suite_start))
}

fn detect_other_test_format(output: &str) -> bool {
    TEST_OUTPUT_PARSERS
        .iter()
        .skip(1)
        .any(|spec| (spec.detect)(output))
}

fn cargo_detail_name(line: &str) -> Option<&str> {
    let inner = line.strip_prefix("---- ")?.strip_suffix(" ----")?;
    Some(match inner.rsplit_once(' ') {
        Some((name, "stdout" | "stderr")) => name,
        _ => inner,
    })
}

fn cargo_failure_name(line: &str) -> Option<&str> {
    let name = line.strip_prefix("    ")?;
    (!name.trim().is_empty()).then_some(name)
}

// These candidates only disambiguate native names from interleaved status
// prefixes. Shared detail/list framing still decides ownership and counts.
#[derive(Default)]
struct CargoStatusNames<'a> {
    names: HashSet<&'a str>,
    lengths: HashSet<usize>,
}

impl<'a> CargoStatusNames<'a> {
    fn new(lines: &[&'a str], headers: &[bool], name_lines: &[bool]) -> Self {
        let names: HashSet<_> = lines
            .iter()
            .enumerate()
            .filter_map(|(n, line)| {
                if headers[n] {
                    cargo_detail_name(line)
                } else if name_lines[n] {
                    cargo_failure_name(line)
                } else {
                    None
                }
            })
            .map(failure_key)
            .collect();
        let lengths = names.iter().map(|name| name.len()).collect();
        Self { names, lengths }
    }

    fn status_name<'b>(&self, mut name: &'b str) -> &'b str {
        loop {
            let key = failure_key(name);
            // Avoid hashing long unrelated prefixes at every delimiter.
            if self.lengths.contains(&key.len()) && self.names.contains(key) {
                return name;
            }
            let Some((_, suffix)) = name.split_once(" ... test ") else {
                return name;
            };
            name = suffix;
        }
    }
}

fn cargo_name_lines(
    lines: &[&str],
    detail_lines: &[bool],
    status_names: &CargoStatusNames<'_>,
) -> Vec<bool> {
    let mut names = vec![false; lines.len()];
    let mut in_names = false;
    let mut known = HashSet::new();
    for (n, line) in lines.iter().copied().enumerate() {
        if detail_lines.get(n).is_some_and(|owned| *owned) {
            continue;
        }
        if line == "failures:" {
            in_names = true;
            continue;
        }
        if in_names && let Some(name) = cargo_failure_name(line) {
            let doctest = name
                .rsplit_once(" (line ")
                .and_then(|(_, line)| line.strip_suffix(')'))
                .is_some_and(|line| !line.is_empty() && line.bytes().all(|ch| ch.is_ascii_digit()));
            // Cargo's next binary header has five leading spaces. A known
            // identity or doctest path still owns that spelling in a list.
            if !line.starts_with("     Running ") || known.contains(failure_key(name)) || doctest {
                names[n] = true;
                continue;
            }
        }
        if !line.trim().is_empty() {
            in_names = false;
        }
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            known.insert(failure_key(status_names.status_name(name)));
        } else if line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ")
            || line.starts_with("test result: ")
        {
            known.clear();
        }
    }
    names
}

fn failure_key(name: &str) -> &str {
    name.strip_suffix(" - should panic").unwrap_or(name)
}

fn cargo_panic_names(line: &str) -> impl Iterator<Item = &str> {
    let rest = line.strip_prefix("thread '").unwrap_or("");
    rest.match_indices('\'').filter_map(move |(name_end, _)| {
        let after = &rest[name_end + 1..];
        if after.starts_with(" panicked at ") {
            return Some(&rest[..name_end]);
        }
        // Newer Rust includes the numeric thread ID after the closing quote.
        // Apostrophes within the name are data, including in doctest paths.
        if let Some(pid) = after.strip_prefix(" (")
            && let Some(end) = pid.find(|ch: char| !ch.is_ascii_digit())
            && end > 0
            && pid[end..].starts_with(") panicked at ")
        {
            return Some(&rest[..name_end]);
        }
        None
    })
}

pub(crate) fn cargo_panic_matches(line: &str, owner: &str) -> bool {
    cargo_panic_names(line).any(|name| failure_key(name) == failure_key(owner))
}

#[derive(Default)]
pub(crate) struct CargoValueQuoteState {
    pub(crate) quoted: bool,
    raw_hashes: Option<usize>,
    awaiting_value: bool,
    containers: Vec<char>,
}

impl CargoValueQuoteState {
    pub(crate) fn has_pending_value(&self) -> bool {
        self.awaiting_value || !self.containers.is_empty()
    }

    pub(crate) fn value_label<'a>(&self, line: &'a str) -> Option<&'a str> {
        if self.quoted || !self.containers.is_empty() {
            return None;
        }
        let trimmed = line.trim_start();
        trimmed
            .strip_prefix("left:")
            .or_else(|| trimmed.strip_prefix("right:"))
    }
}

/// Only a closed printed value can hide framing or a failure report. An
/// unfinished value ends with its captured section and admits both readings.
pub(crate) fn cargo_closed_value_lines(lines: &[&str]) -> (Vec<bool>, bool) {
    let mut state = CargoValueQuoteState::default();
    let mut data = vec![false; lines.len()];
    let mut start = 0;
    for (n, line) in lines.iter().enumerate() {
        let pending = state.quoted || state.has_pending_value();
        if !pending {
            start = n;
        }
        data[n] = pending || state.value_label(line).is_some();
        cargo_value_quote_state(line, &mut state);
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
fn cargo_character_value_len(value: &str) -> Option<usize> {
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

fn cargo_raw_value_hashes(before_quote: &str) -> Option<usize> {
    let prefix = before_quote.trim_end_matches('#');
    let before_r = prefix.strip_suffix('r')?;
    let before_prefix = before_r.strip_suffix(['b', 'c']).unwrap_or(before_r);
    if before_prefix.ends_with(|ch: char| ch.is_alphanumeric() || ch == '_') {
        return None;
    }
    Some(before_quote.len() - prefix.len())
}

pub(crate) fn cargo_value_quote_state(line: &str, state: &mut CargoValueQuoteState) {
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
                    && let Some(len) = cargo_character_value_len(&line[n..])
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
                        state.raw_hashes = cargo_raw_value_hashes(&line[..n]);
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

fn cargo_running_count(line: &str) -> Option<u64> {
    line.strip_prefix("running ")
        .and_then(|rest| {
            rest.strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))
        })
        .and_then(|count| count.parse().ok())
}

fn cargo_suite_start(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("Running ")
        || line.starts_with("Doc-tests ")
        || cargo_running_count(line).is_some()
}

fn cargo_summary_counts(line: &str) -> Option<TestCounts> {
    let rest = line.trim_start().strip_prefix("test result: ")?;
    let (_verdict, tallies) = rest.split_once(". ")?;
    let mut counts = TestCounts::default();
    let mut fields = 0;
    for part in tallies.split(';') {
        let mut words = part.split_whitespace();
        let Some(count) = words.next().and_then(|word| word.parse::<u64>().ok()) else {
            continue;
        };
        match words.next() {
            Some("passed") => {
                counts.passed = count;
                fields |= 1;
            }
            Some("failed") => {
                counts.failed = count;
                fields |= 2;
            }
            Some("ignored") => {
                counts.ignored = count;
                fields |= 4;
            }
            _ => {}
        }
    }
    (fields == 7).then_some(counts)
}

#[derive(Clone, Copy, Default)]
enum CargoAbortTrailer<'a> {
    #[default]
    None,
    Rerun,
    Cause,
    Exited(&'a str),
}

impl<'a> CargoAbortTrailer<'a> {
    fn observe(&mut self, line: &'a str) {
        *self = match (*self, line) {
            (_, line) if cargo_rerun_target(line).is_some() => Self::Rerun,
            (Self::Rerun, "Caused by:") => Self::Cause,
            (Self::Cause, line)
                if line
                    .trim_start()
                    .starts_with("process didn't exit successfully: ") =>
            {
                line.trim_start()
                    .strip_prefix("process didn't exit successfully: `")
                    .and_then(|rest| rest.split_once('`'))
                    .map_or(Self::None, |(command, _)| Self::Exited(command))
            }
            (state, line) if line.trim().is_empty() => state,
            _ => Self::None,
        };
    }

    fn belongs_to(self, binary: Option<&str>) -> bool {
        let (Self::Exited(command), Some(binary)) = (self, binary) else {
            return false;
        };
        let command = command.trim_start_matches("./");
        let binary = binary.trim_start_matches("./");
        for quote in [None, Some('\''), Some('"')] {
            let command = match quote {
                Some(quote) => command.strip_prefix(quote),
                None => Some(command),
            };
            let Some(rest) = command.and_then(|command| command.strip_prefix(binary)) else {
                continue;
            };
            let rest = match quote {
                Some(quote) => rest.strip_prefix(quote),
                None => Some(rest),
            };
            if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)) {
                return true;
            }
        }
        // Captures can omit the executable in a Running banner. Its target
        // name still has to agree with the process Cargo lost. Arguments are
        // part of Cargo's command display, not part of the executable name.
        !binary.contains(['/', '\\'])
            && command
                .split_ascii_whitespace()
                .next()
                .and_then(|executable| executable.rsplit(['/', '\\']).next())
                == Some(binary)
    }
}

fn cargo_binary_identity(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if let Some(target) = line.strip_prefix("Running ") {
        if let Some((_, executable)) = target.rsplit_once(" (") {
            return executable.strip_suffix(')');
        }
        return target.rsplit('/').next()?.strip_suffix(".rs");
    }
    line.strip_prefix("Doc-tests ")
}

fn cargo_rerun_options(line: &str) -> Option<&str> {
    line.strip_prefix("error: test failed, to rerun pass `")
        .or_else(|| line.strip_prefix("error: doctest failed, to rerun pass `"))
        .and_then(|rest| rest.strip_suffix('`'))
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct CargoTarget<'a> {
    kind: &'a str,
    name: Option<&'a str>,
    package: Option<&'a str>,
}

fn cargo_target_options(options: &str) -> Option<CargoTarget<'_>> {
    let mut options = options.split_ascii_whitespace();
    let mut target = None;
    let mut package = None;
    while let Some(option) = options.next() {
        let name = match option {
            "-p" | "--package" => {
                let spec = options.next()?;
                if package.is_some() || spec.starts_with('-') {
                    return None;
                }
                package = Some(spec);
                continue;
            }
            "--doc" | "--lib" => None,
            "--bin" | "--example" | "--test" | "--bench" => {
                let name = options.next()?;
                if name.starts_with('-') {
                    return None;
                }
                Some(name)
            }
            _ => return None,
        };
        if target.replace((option, name)).is_some() {
            return None;
        }
    }
    target.map(|(kind, name)| CargoTarget {
        kind,
        name,
        package,
    })
}

fn cargo_rerun_target(line: &str) -> Option<CargoTarget<'_>> {
    cargo_rerun_options(line).and_then(cargo_target_options)
}

fn cargo_rerun_matches_binary(line: &str, banner: &str) -> bool {
    let Some(CargoTarget { kind, name, .. }) = cargo_rerun_target(line) else {
        return false;
    };
    let banner = banner.trim_start();
    let target = banner.strip_prefix("Running ");
    let unit = target.is_some_and(|target| target.starts_with("unittests "));
    match kind {
        "--doc" => banner.starts_with("Doc-tests "),
        "--lib" => unit,
        "--bin" | "--example" | "--test" | "--bench" => {
            let Some(name) = name else {
                return false;
            };
            if target.is_none() || kind == "--bin" && !unit || kind == "--test" && unit {
                return false;
            }
            let Some(binary) =
                cargo_binary_identity(banner).and_then(|binary| binary.rsplit(['/', '\\']).next())
            else {
                return false;
            };
            let binary = binary.strip_suffix(".exe").unwrap_or(binary);
            let normalized = name.replace('-', "_");
            let matches_name = |binary: &str| binary == name || binary == normalized;
            matches_name(binary)
                || binary.rsplit_once('-').is_some_and(|(binary, hash)| {
                    matches_name(binary)
                        && hash.len() == 16
                        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        }
        _ => false,
    }
}

fn cargo_finished_profile(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("Finished `")
        .and_then(|rest| rest.split_once("` profile "))
        .is_some_and(|(profile, _)| !profile.is_empty() && !profile.contains('`'))
}

fn cargo_failed_target_count(line: &str) -> Option<usize> {
    let count = line
        .strip_prefix("error: ")?
        .strip_suffix(" targets failed:")
        .or_else(|| {
            line.strip_prefix("error: ")?
                .strip_suffix(" target failed:")
        })?
        .parse::<usize>()
        .ok()?;
    (count > 0).then_some(count)
}

/// Cargo's final target report belongs outside every test's captured output.
/// Earlier target reports can themselves be printed text. The final report
/// corroborates how many failed binaries actually ran in this Cargo run.
fn cargo_final_failed_targets<'a>(lines: &[&'a str]) -> Option<Vec<CargoTarget<'a>>> {
    let mut tail = lines.iter().rev().filter(|line| !line.trim().is_empty());
    let last = *tail.next()?;
    if let Some(target) = cargo_rerun_target(last) {
        return Some(vec![target]);
    }
    let mut targets = Vec::new();
    for line in std::iter::once(last).chain(tail.copied()) {
        if let Some(options) = line
            .strip_prefix("    `")
            .and_then(|line| line.strip_suffix('`'))
        {
            targets.push(cargo_target_options(options)?);
            continue;
        }
        let count = cargo_failed_target_count(line)?;
        if count != targets.len() {
            return None;
        }
        targets.reverse();
        return Some(targets);
    }
    None
}

fn cargo_summary_running_total(line: &str) -> Option<u64> {
    let counts = cargo_summary_counts(line)?;
    let mut total = counts
        .passed
        .checked_add(counts.failed)?
        .checked_add(counts.ignored)?;
    for field in line.split(';') {
        let mut words = field.split_whitespace();
        if let (Some(count), Some("measured")) = (words.next(), words.next()) {
            total = total.checked_add(count.parse::<u64>().ok()?)?;
        }
    }
    Some(total)
}

/// A printed suite cannot fence off its owner's returning footer when its
/// Cargo target disagrees with the actual ending. Captures without Cargo
/// endings retain the legacy partial-capture boundaries.
fn cargo_footer_boundaries(lines: &[&str], possible_names: &[bool]) -> Vec<usize> {
    struct Scope {
        start: usize,
        end: usize,
        coherent: bool,
        first_count: Option<usize>,
    }
    let starts: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(n, line)| {
            (!possible_names[n] && cargo_binary_identity(line).is_some()).then_some(n)
        })
        .collect();
    let counts: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(n, line)| {
            (!possible_names[n] && cargo_running_count(line.trim_start()).is_some()).then_some(n)
        })
        .collect();
    let reruns: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(n, line)| {
            (!possible_names[n] && cargo_rerun_target(line).is_some()).then_some(n)
        })
        .collect();
    let mut scopes = Vec::new();
    for (index, start) in starts.iter().copied().enumerate() {
        let next = starts.get(index + 1).copied().unwrap_or(lines.len());
        let first_rerun = reruns.partition_point(|n| *n <= start);
        let last_rerun = reruns.partition_point(|n| *n < next);
        let own_end = reruns[first_rerun..last_rerun]
            .iter()
            .find(|n| cargo_rerun_matches_binary(lines[**n], lines[start]));
        let end = own_end
            .and_then(|n| counts.get(counts.partition_point(|count| *count <= *n)))
            .copied()
            .filter(|count| *count < next)
            .unwrap_or(next);
        let ending = reruns.partition_point(|n| *n < end);
        let coherent = ending == first_rerun
            || cargo_rerun_matches_binary(lines[reruns[ending - 1]], lines[start]);
        scopes.push(Scope {
            start,
            end,
            coherent,
            first_count: counts
                .get(counts.partition_point(|n| *n <= start))
                .copied()
                .filter(|n| *n < end),
        });
    }
    let mut boundaries: Vec<_> = scopes
        .iter()
        .filter(|scope| scope.coherent)
        .map(|scope| scope.start)
        .collect();
    for count in counts {
        let scope = scopes
            .partition_point(|scope| scope.start <= count)
            .checked_sub(1)
            .and_then(|n| scopes.get(n))
            .filter(|scope| count < scope.end);
        if scope.is_none_or(|scope| scope.coherent && scope.first_count == Some(count)) {
            boundaries.push(count);
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

/// Cargo's native framing is stronger than the abbreviated legacy captures:
/// a failed binary ends with its inventory, tally and target's rerun line.
/// Work backwards so a printed banner whose ending returns to the outer
/// target stays inside that target, including when its final ending was lost.
/// Separate completed Cargo runs before using their target reports to resolve
/// printed binary boundaries. A normal rerun ending follows the real tally;
/// process-abort text and returning test output cannot finish a Cargo run.
fn cargo_native_boundaries(
    lines: &[&str],
    possible_names: &[bool],
) -> Option<(Vec<bool>, Vec<bool>)> {
    // Without a tally or final target report there is no completed run to
    // separate. Keep compiler output and interrupted captures on the direct path.
    if !lines
        .iter()
        .any(|line| line.starts_with("test result: ") || cargo_failed_target_count(line).is_some())
    {
        return cargo_native_run_boundaries(lines, possible_names);
    }
    let mut starts = vec![0];
    let content: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(n, line)| (!line.trim().is_empty()).then_some(n))
        .collect();
    let has_inventory = |summary_index: usize| {
        let Some(counts) = cargo_summary_counts(lines[content[summary_index]]) else {
            return false;
        };
        let mut inventory = content[..summary_index].iter().rev();
        for _ in 0..counts.failed {
            if inventory
                .next()
                .is_none_or(|n| cargo_failure_name(lines[*n]).is_none())
            {
                return false;
            }
        }
        // Libtest leaves two empty lines before its closing inventory. A
        // printed list with one empty line has not ended the captured detail.
        counts.failed > 0
            && inventory.next().is_some_and(|n| {
                lines[*n] == "failures:"
                    && (*n == 0
                        || *n > 1
                            && lines[*n - 1].trim().is_empty()
                            && lines[*n - 2].trim().is_empty())
            })
    };
    let mut completed = None;
    let mut active_binary = None;
    let mut tallied = false;
    let mut target_report = None;
    for (index, n) in content.iter().copied().enumerate() {
        let line = lines[n];
        if possible_names[n] {
            continue;
        }
        let binary = cargo_binary_identity(line);
        if completed.is_some() {
            let next = line.trim_start();
            let banner = binary.is_some();
            if cargo_finished_profile(next)
                || next.starts_with("Compiling ")
                || cargo_running_count(next).is_some()
                || banner && active_binary == binary
            {
                starts.push(n);
                completed = None;
                active_binary = None;
            } else if banner
                || cargo_detail_name(line).is_some()
                || line.starts_with("thread '")
                || line == "failures:"
                || line == "Caused by:"
                || next.starts_with("process didn't exit successfully: ")
            {
                // A different binary can be another target of this same run.
                // Returning details or an abort still belong to the owner.
                completed = None;
            }
        }
        if binary.is_some()
            || cargo_running_count(line.trim_start()).is_some()
            || cargo_detail_name(line).is_some()
            || line.starts_with("thread '")
            || line == "failures:"
        {
            tallied = false;
        }
        if cargo_summary_counts(line).is_some() {
            tallied = has_inventory(index);
        }
        if cargo_rerun_target(line).is_some() && tallied {
            completed = Some(n);
            tallied = false;
        }
        // --no-fail-fast ends with a counted target list. Count its rows once;
        // shell scripts may print progress before the next Cargo run.
        if let Some(count) = cargo_failed_target_count(line) {
            target_report = Some((count, 0));
        } else if let Some((expected, seen)) = target_report {
            let target = line
                .strip_prefix("    `")
                .and_then(|line| line.strip_suffix('`'))
                .and_then(cargo_target_options);
            if target.is_some() {
                let seen = seen + 1;
                target_report = (seen < expected).then_some((expected, seen));
                if seen == expected {
                    // Once the report ends, later shell text cannot undo
                    // this completed Cargo run.
                    completed = Some(n);
                }
            } else {
                target_report = None;
            }
        }
        if binary.is_some() {
            active_binary = binary;
        }
    }
    starts.push(lines.len());
    let mut boundaries = vec![false; lines.len()];
    let mut completions = vec![false; lines.len()];
    for range in starts.windows(2) {
        let (start, end) = (range[0], range[1]);
        let (run_boundaries, run_completions) =
            cargo_native_run_boundaries(&lines[start..end], &possible_names[start..end])?;
        boundaries[start..end].copy_from_slice(&run_boundaries);
        completions[start..end].copy_from_slice(&run_completions);
    }
    Some((boundaries, completions))
}

fn cargo_native_run_boundaries(
    lines: &[&str],
    possible_names: &[bool],
) -> Option<(Vec<bool>, Vec<bool>)> {
    let first_detail = lines
        .iter()
        .position(|line| cargo_detail_name(line).is_some())
        .unwrap_or(lines.len());
    let first_banner = lines[..first_detail]
        .iter()
        .find(|line| cargo_binary_identity(line).is_some());
    let native = lines[..first_detail]
        .iter()
        .any(|line| cargo_finished_profile(line))
        || first_banner.is_none()
        || first_banner.is_some_and(|line| {
            cargo_binary_identity(line).is_some_and(|identity| {
                identity
                    .strip_suffix(".exe")
                    .unwrap_or(identity)
                    .rsplit_once('-')
                    .is_some_and(|(_, suffix)| {
                        suffix.len() == 16 && suffix.bytes().all(|ch| ch.is_ascii_hexdigit())
                    })
            })
        })
        || first_banner.is_some_and(|line| line.trim_start().starts_with("Doc-tests "))
            && lines.get(first_detail).is_some_and(|line| {
                cargo_detail_name(line).is_some_and(|name| name.contains(" (line "))
            });
    if !native {
        return None;
    }
    struct Scope<'a> {
        start: usize,
        banner: Option<&'a str>,
        count: Option<u64>,
        count_line: Option<usize>,
        first_header: Option<&'a str>,
        summary: Option<(usize, TestCounts, u64, Vec<&'a str>)>,
        rerun: Option<(usize, &'a str)>,
        exit: CargoAbortTrailer<'a>,
        last_content: Option<usize>,
    }
    impl<'a> Scope<'a> {
        fn binary_key(&self) -> Option<&'a str> {
            let binary = cargo_binary_identity(self.banner?)?
                .rsplit(['/', '\\'])
                .next()?;
            let binary = binary.strip_suffix(".exe").unwrap_or(binary);
            let (_, hash) = binary.rsplit_once('-')?;
            (hash.len() == 16 && hash.bytes().all(|ch| ch.is_ascii_hexdigit())).then_some(binary)
        }

        fn failed(&self) -> bool {
            self.summary
                .as_ref()
                .is_some_and(|(_, counts, ..)| counts.failed > 0)
                || self.rerun.is_some_and(|(rerun, _)| {
                    self.summary
                        .as_ref()
                        .is_none_or(|(summary, ..)| rerun > *summary)
                })
        }

        fn absorb(&mut self, following: Self) {
            self.first_header = self.first_header.or(following.first_header);
            self.summary = following.summary;
            self.rerun = following.rerun;
            self.exit = following.exit;
            self.last_content = following.last_content;
        }

        fn complete(&self) -> bool {
            if self
                .exit
                .belongs_to(self.banner.and_then(cargo_binary_identity))
                && self.rerun.is_some_and(|(_, line)| {
                    self.banner
                        .is_some_and(|banner| cargo_rerun_matches_binary(line, banner))
                })
            {
                return true;
            }
            let Some((summary, counts, total, inventory)) = &self.summary else {
                return false;
            };
            if self.count.is_some_and(|count| count != *total)
                || counts.failed != inventory.len() as u64
                || self
                    .first_header
                    .is_some_and(|name| !inventory.contains(&name))
            {
                return false;
            }
            // A partial or legacy capture can end at the complete tally.
            // It still cannot return to captured text after that ending.
            self.rerun.is_none() && self.last_content == Some(*summary)
                || self.rerun.is_some_and(|(rerun, line)| {
                    rerun > *summary
                        && self.last_content == Some(rerun)
                        && self
                            .banner
                            .is_none_or(|banner| cargo_rerun_matches_binary(line, banner))
                })
        }
    }
    let mut scopes: Vec<Scope<'_>> = Vec::new();
    let mut inventory = None;
    let mut cargo_tail = false;
    for (n, line) in lines.iter().enumerate() {
        let banner = (!possible_names[n])
            .then(|| cargo_binary_identity(line))
            .flatten()
            .map(|_| *line);
        let count = (!possible_names[n])
            .then(|| cargo_running_count(line.trim_start()))
            .flatten();
        if banner.is_some()
            || count.is_some() && scopes.last().is_none_or(|scope| scope.count.is_some())
        {
            scopes.push(Scope {
                start: n,
                banner,
                count: None,
                count_line: None,
                first_header: None,
                summary: None,
                rerun: None,
                exit: CargoAbortTrailer::default(),
                last_content: None,
            });
            inventory = None;
            cargo_tail = false;
        }
        let Some(scope) = scopes.last_mut() else {
            continue;
        };
        if !line.trim().is_empty() {
            if cargo_failed_target_count(line).is_some() {
                cargo_tail = true;
            } else if !(cargo_tail && line.starts_with("    `") && line.ends_with('`')) {
                scope.last_content = Some(n);
                cargo_tail = false;
            }
        }
        if count.is_some() {
            scope.count = count;
            scope.count_line = Some(n);
        }
        if let Some(name) = cargo_detail_name(line) {
            scope.first_header.get_or_insert(failure_key(name));
        }
        if *line == "failures:" {
            // Redaction can give distinct tests the same visible name. The
            // tally corroborates list entries, not distinct visible names.
            inventory = Some(Vec::new());
        } else if let Some(name) = cargo_failure_name(line) {
            if let Some(names) = &mut inventory {
                names.push(failure_key(name));
            }
        } else if let Some(counts) = cargo_summary_counts(line) {
            scope.summary = cargo_summary_running_total(line)
                .map(|total| (n, counts, total, inventory.take().unwrap_or_default()));
        } else if !line.trim().is_empty() {
            inventory = None;
        }
        if cargo_rerun_target(line).is_some() {
            scope.rerun = Some((n, line));
        }
        scope.exit.observe(line);
    }
    let mut retained = Vec::new();
    while let Some(scope) = scopes.pop() {
        if scope.complete() || scopes.is_empty() {
            retained.push(scope);
        } else if let Some(previous) = scopes.last_mut() {
            previous.absorb(scope);
        }
    }
    retained.reverse();
    let mut accepted: Vec<Scope<'_>> = Vec::new();
    let mut binaries = HashMap::new();
    for mut scope in retained {
        let repeated = scope
            .binary_key()
            .and_then(|key| binaries.get(key))
            .copied();
        let pending = accepted
            .last()
            .filter(|previous| !previous.complete())
            .map(|_| accepted.len() - 1);
        if let Some(start) = repeated.into_iter().chain(pending).min() {
            // Cargo does not run this same compiled binary again within an
            // invocation. A return to it keeps the intervening text owned,
            // even when that text prints its exact process and test count.
            let mut returning = accepted.split_off(start);
            for (offset, previous) in returning.iter().enumerate() {
                if let Some(key) = previous.binary_key()
                    && binaries.get(key) == Some(&(start + offset))
                {
                    binaries.remove(key);
                }
            }
            let mut previous = returning.remove(0);
            for printed in returning {
                previous.absorb(printed);
            }
            previous.absorb(scope);
            scope = previous;
        }
        if scope.first_header.is_some()
            && let Some(key) = scope.binary_key()
        {
            binaries.insert(key, accepted.len());
        }
        accepted.push(scope);
    }
    if let Some(targets) = cargo_final_failed_targets(lines)
        && accepted.iter().filter(|scope| scope.failed()).count() > targets.len()
    {
        let mut endings: HashMap<_, _> = targets.iter().map(|target| (*target, None)).collect();
        for (n, scope) in accepted.iter().enumerate() {
            if scope.failed()
                && scope.complete()
                && let Some((_, line)) = scope.rerun
                && let Some(target) = cargo_rerun_target(line)
                && let Some(ending) = endings.get_mut(&target)
            {
                *ending = Some(n);
            }
        }
        if endings.len() == targets.len()
            && let Some(mut endings) = endings.into_values().collect::<Option<Vec<_>>>()
        {
            endings.sort_unstable();
            if endings.last().copied() == accepted.iter().rposition(Scope::failed) {
                // Each failed Cargo target has one final corroborated ending.
                // Earlier printed frames stay with its first failure owner;
                // successful targets between those endings stay independent.
                let mut endings = endings.into_iter().peekable();
                let mut corroborated = Vec::with_capacity(accepted.len());
                let mut pending: Option<Scope<'_>> = None;
                for (n, scope) in accepted.into_iter().enumerate() {
                    if let Some(owner) = pending.as_mut() {
                        owner.absorb(scope);
                    } else if scope.failed() {
                        pending = Some(scope);
                    } else {
                        corroborated.push(scope);
                    }
                    if endings.peek() == Some(&n) {
                        endings.next();
                        if let Some(owner) = pending.take() {
                            corroborated.push(owner);
                        }
                    }
                }
                accepted = corroborated;
            }
        }
    }
    let mut boundaries = vec![false; lines.len()];
    let mut completions = vec![false; lines.len()];
    for scope in accepted {
        boundaries[scope.start] = true;
        if scope.complete()
            && let Some((summary, ..)) = scope.summary
        {
            completions[summary] = true;
        }
        // The count belongs to the banner's frame, not a second binary.
        if scope.banner.is_some()
            && let Some(count) = scope.count_line
        {
            boundaries[count] = true;
        }
    }
    Some((boundaries, completions))
}

/// Libtest stdout is unescaped data. A delimiter alone is not a boundary:
/// a closing list must be followed by a summary, next suite, or capture's end and
/// corroborate the outer failures. Other detail headers must belong to that
/// inventory. An abort trailer must identify the current binary before a next
/// suite can end an interrupted owner. Printed Cargo banners are still data.
/// Assertion strings can contain even corroborated delimiters.
fn cargo_detail_lines(
    lines: &[&str],
    status_names: &CargoStatusNames<'_>,
) -> (Vec<bool>, Vec<bool>) {
    let possible_names = cargo_name_lines(lines, &[], status_names);
    let native = cargo_native_boundaries(lines, &possible_names);
    let suite_boundary = |n: usize| {
        !possible_names[n]
            && cargo_suite_start(lines[n])
            && native.as_ref().is_none_or(|(boundaries, _)| boundaries[n])
    };
    let mut returning_footers = vec![false; lines.len()];
    let mut introduced_positions: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut unmatched_panics: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut scope_starts = vec![0; lines.len()];
    let mut scope_start = 0;
    let mut independent_headers = vec![false; lines.len()];
    let mut panic_owners = vec![None; lines.len()];
    let mut after_summary = false;
    let mut pending_summary = None;
    let mut scope_summary = None;
    let mut preceding_detail = None;
    let mut seen_headers = HashSet::new();
    let mut inventory = None;
    let mut pending_inventory_complete = false;
    for (n, line) in lines.iter().enumerate() {
        let suite_start = suite_boundary(n);
        if suite_start {
            scope_start = n;
        }
        scope_starts[n] = scope_start;
        if *line == "failures:" {
            returning_footers[n] = after_summary;
            inventory = Some(Vec::new());
        } else if let Some(name) = cargo_failure_name(line) {
            if let Some(names) = &mut inventory {
                names.push(failure_key(name));
            }
        } else if !line.trim().is_empty() && cargo_summary_counts(line).is_none() {
            inventory = None;
        }
        if !possible_names[n]
            && let Some(counts) = cargo_summary_counts(line)
        {
            pending_inventory_complete = inventory.take().is_some_and(|names| {
                names.len() as u64 == counts.failed
                    && names.iter().all(|name| seen_headers.contains(name))
            });
            after_summary = true;
            pending_summary = Some(n);
        } else if !possible_names[n]
            && (suite_start || line.starts_with("test ") || cargo_detail_name(line).is_some())
        {
            after_summary = false;
            if suite_start {
                pending_summary = None;
                scope_summary = None;
                preceding_detail = None;
                seen_headers.clear();
            } else if let Some(name) = cargo_detail_name(line) {
                let key = failure_key(name);
                // Test output cannot authenticate its own ending. Native
                // Cargo needs this target's complete list, tally and rerun.
                let pending_owner = pending_summary.is_some()
                    && native.as_ref().map_or_else(
                        || {
                            !pending_inventory_complete
                                && preceding_detail.is_some_and(|(_, owner, _)| owner == key)
                        },
                        |(_, completions)| {
                            preceding_detail.is_some()
                                && !pending_summary.is_some_and(|summary| completions[summary])
                        },
                    );
                if !pending_owner {
                    introduced_positions.entry(key).or_default().push(n);
                }
                if let Some(summary) = pending_summary.take()
                    && !pending_owner
                {
                    independent_headers[n] = true;
                    scope_summary = Some(summary);
                }
                preceding_detail = Some((n, key, scope_summary));
                seen_headers.insert(key);
            } else if let Some(name) = line
                .strip_prefix("test ")
                .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            {
                introduced_positions
                    .entry(failure_key(status_names.status_name(name)))
                    .or_default()
                    .push(n);
            }
        }
        panic_owners[n] = preceding_detail;
        for name in cargo_panic_names(line) {
            let name = failure_key(name);
            if preceding_detail.is_none_or(|(_, owner, _)| owner != name) {
                unmatched_panics.entry(name).or_default().push(n);
            }
        }
    }
    let mut following_detail = vec![lines.len(); lines.len()];
    let mut next_detail = lines.len();
    let mut following_header = vec![None; lines.len()];
    let mut following_boundary = vec![lines.len(); lines.len()];
    let mut following_cargo_boundary = vec![lines.len(); lines.len()];
    let mut final_summary = vec![None; lines.len()];
    let mut panic_positions: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut next_header = None;
    let mut next_boundary = lines.len();
    let mut next_cargo_boundary = lines.len();
    let mut last_summary = None;
    for (n, line) in lines.iter().enumerate().rev() {
        following_detail[n] = next_detail;
        if cargo_detail_name(line).is_some() {
            next_detail = n;
        }
        following_header[n] = next_header;
        following_boundary[n] = next_boundary;
        following_cargo_boundary[n] = next_cargo_boundary;
        let cargo_boundary = suite_boundary(n);
        if cargo_boundary {
            last_summary = None;
        } else if last_summary.is_none() && cargo_summary_counts(line).is_some() {
            last_summary = Some(n);
        }
        final_summary[n] = last_summary;
        if cargo_boundary || independent_headers[n] {
            next_header = None;
            next_boundary = n;
            if cargo_boundary {
                next_cargo_boundary = n;
            }
        } else if let Some(name) = cargo_detail_name(line) {
            next_header = Some(failure_key(name));
        } else if cargo_panic_names(line).next().is_some() {
            for name in cargo_panic_names(line) {
                panic_positions
                    .entry(failure_key(name))
                    .or_default()
                    .push(n);
            }
        }
    }
    for positions in panic_positions.values_mut() {
        positions.reverse();
    }
    let has_later_panic = |name: &str, start: usize, end: usize| {
        panic_positions.get(name).is_some_and(|positions| {
            positions
                .get(positions.partition_point(|position| *position <= start))
                .is_some_and(|position| {
                    // A matching detail after a completed earlier suite can
                    // own this panic even when its Cargo banner was lost.
                    // Printed sibling headers without that match cannot
                    // detach the still-pending outer panic from its owner.
                    *position < end
                        && !panic_owners[*position].is_some_and(|(header, owner, summary)| {
                            header > start
                                && owner == name
                                && summary.is_some_and(|summary| summary > start)
                        })
                })
        })
    };
    let mut lists = Vec::new();
    let mut list_reruns = HashMap::new();
    let mut list_totals = HashMap::new();
    let last_content = lines.iter().rposition(|line| !line.trim().is_empty());
    let mut terminal_list = None;
    for (start, line) in lines.iter().enumerate() {
        if *line != "failures:" {
            continue;
        }
        let mut end = start + 1;
        while end < lines.len() && lines[end].trim().is_empty() {
            end += 1;
        }
        let mut names = HashSet::new();
        while end < lines.len() {
            let Some(name) = cargo_failure_name(lines[end]) else {
                break;
            };
            names.insert(failure_key(name));
            end += 1;
        }
        while end < lines.len() && lines[end].trim().is_empty() {
            end += 1;
        }
        let matching_summary = end < lines.len()
            && lines[end]
                .strip_prefix("test result: FAILED. ")
                .is_some_and(|tallies| {
                    tallies.split(';').any(|field| {
                        field
                            .trim()
                            .strip_suffix(" failed")
                            .and_then(|count| count.parse::<usize>().ok())
                            .is_some_and(|count| count >= names.len())
                    })
                });
        let following_suite =
            end < lines.len() && !possible_names[end] && cargo_suite_start(lines[end]);
        if !names.is_empty()
            && (end == lines.len() || matching_summary || following_suite)
            && !names
                .iter()
                .any(|name| has_later_panic(name, start, following_cargo_boundary[start]))
            && following_header[start].is_none_or(|header| !names.contains(header))
        {
            lists.push((start, names));
            if matching_summary {
                list_totals.insert(start, cargo_summary_running_total(lines[end]));
                if last_content == Some(end) {
                    terminal_list = Some(start);
                }
                let mut rerun = end + 1;
                while rerun < lines.len() && lines[rerun].is_empty() {
                    rerun += 1;
                }
                if let Some(line) = lines.get(rerun) {
                    list_reruns.insert(start, *line);
                }
            }
        }
    }
    let mut owned = vec![false; lines.len()];
    let mut headers = vec![false; lines.len()];
    let mut expected = HashSet::new();
    let mut owner = None;
    let mut binary = None;
    let mut binary_banner = None;
    let mut declared_count = None;
    let mut seen_count = false;
    let mut closing = None;
    let mut unmatched_exit = false;
    let mut quoted_value = CargoValueQuoteState::default();
    let mut abort_trailer = CargoAbortTrailer::default();
    let mut successes = false;
    let list_has_name = |start: usize, name: &str| {
        lists
            .binary_search_by_key(&start, |(start, _)| *start)
            .ok()
            .is_some_and(|n| lists[n].1.contains(name))
    };
    let returning_lists: Vec<_> = lists
        .iter()
        .enumerate()
        .filter_map(|(n, (start, names))| {
            // A printed partial suite need not reach its own summary. A
            // still-unmatched named panic corroborates its owner's returning
            // list inside this Cargo scope, even before any inner tally.
            let owner_panic = names.iter().any(|name| {
                unmatched_panics.get(name).is_some_and(|positions| {
                    positions
                        .get(positions.partition_point(|position| *position < scope_starts[*start]))
                        .is_some_and(|position| *position < *start)
                })
            });
            (returning_footers[*start] || owner_panic).then_some(n)
        })
        .collect();
    let footer_boundaries = list_reruns
        .values()
        .any(|line| cargo_rerun_target(line).is_some())
        .then(|| cargo_footer_boundaries(lines, &possible_names));
    let closing_list = |after: usize,
                        expected: &HashSet<&str>,
                        banner: Option<&str>,
                        count: Option<u64>| {
        let next = lists.partition_point(|(start, _)| *start <= after);
        let first = next
            + lists[next..]
                .iter()
                .position(|(_, names)| expected.is_subset(names))?;
        let start = lists[first].0;
        // A returning list can corroborate the still-open owner only until
        // that name is introduced again. Do not borrow a later real binary's
        // footer, even when its own output also prints Cargo transcripts.
        let introduced = expected
            .iter()
            .filter_map(|name| {
                let positions = introduced_positions.get(name)?;
                positions
                    .get(positions.partition_point(|position| *position <= start))
                    .copied()
            })
            .min()
            .unwrap_or(lines.len());
        let selected = if expected.is_empty() {
            // Bootstrap native-name corroboration from the nearest scope;
            // no owner exists yet to justify a returning-footer search.
            first
        } else {
            let next_return = returning_lists.partition_point(|n| lists[*n].0 <= start);
            returning_lists[next_return..]
                .iter()
                .copied()
                .take_while(|n| lists[*n].0 < introduced)
                .filter(|n| expected.is_subset(&lists[*n].1))
                .last()
                .unwrap_or(first)
        };
        let boundary = following_boundary[lists[selected].0];
        let scope_end = lists.partition_point(|(start, _)| following_boundary[*start] <= boundary);
        let owner_end = lists.partition_point(|(start, _)| *start < introduced);
        let fallback = lists[selected..scope_end.min(owner_end)]
            .iter()
            .rfind(|(_, names)| expected.is_subset(names))
            .map_or(lists[selected].0, |(start, _)| *start);
        if expected.is_empty() {
            return Some(fallback);
        }
        let compatible = |start: &usize| match (count, list_totals.get(start).copied().flatten()) {
            (Some(declared), Some(total)) => declared == total,
            _ => true,
        };
        let own_footer = |start: &usize| {
            compatible(start)
                && list_totals.get(start).is_some_and(Option::is_some)
                && list_reruns.get(start).is_some_and(|line| {
                    banner.map_or_else(
                        || cargo_rerun_target(line).is_some(),
                        |banner| cargo_rerun_matches_binary(line, banner),
                    )
                })
        };
        let boundary = if own_footer(&fallback) {
            following_cargo_boundary[fallback]
        } else {
            footer_boundaries
                .as_ref()
                .and_then(|boundaries| {
                    boundaries.get(boundaries.partition_point(|start| *start <= fallback))
                })
                .copied()
                .unwrap_or(lines.len())
        };
        let begin = lists.partition_point(|(start, _)| *start < fallback);
        let end = lists.partition_point(|(start, _)| *start < boundary);
        // A repeated header is still data when a later list and tally close
        // this same Cargo target. Its own ending wins over printed text.
        lists[begin..end]
            .iter()
            .rfind(|(start, names)| expected.is_subset(names) && own_footer(start))
            .map(|(start, _)| *start)
            .or_else(|| compatible(&fallback).then_some(fallback))
            .or_else(|| {
                lists[begin..end]
                    .iter()
                    .rfind(|(start, names)| expected.is_subset(names) && compatible(start))
                    .map(|(start, _)| *start)
            })
            // A capture may have inconsistent opening counts. They help
            // choose between footers but cannot erase its only final tally.
            .or(Some(fallback))
    };
    for (n, line) in lines.iter().enumerate() {
        // --show-output prints passing reports before the failure section.
        // Their headers and even successful should_panic panics are test
        // output, never failure owners. A success inventory is owned too.
        if owner.is_none() && *line == "successes:" {
            successes = true;
        }
        if successes {
            // Passing output can print section names and detail headers too.
            // Only this binary's FAILED names can start failure reports.
            let failure_boundary = *line == "failures:" && {
                let next_name = lines
                    .get(following_detail[n])
                    .and_then(|line| cargo_detail_name(line))
                    .map(failure_key);
                next_name.is_some_and(|name| expected.contains(name))
                    || final_summary[n]
                        .and_then(|summary| cargo_summary_counts(lines[summary]))
                        .is_none_or(|counts| counts.failed > 0)
                        && {
                            let inventory = closing_list(
                                n.saturating_sub(1),
                                &expected,
                                binary_banner,
                                declared_count,
                            );
                            inventory == Some(n)
                                || next_name.is_some_and(|name| {
                                    inventory.is_some_and(|end| list_has_name(end, name))
                                })
                        }
            };
            let summary_boundary =
                final_summary[n] == Some(n) && following_detail[n] >= following_cargo_boundary[n];
            if failure_boundary || summary_boundary {
                successes = false;
            } else {
                owned[n] = true;
                continue;
            }
        }
        let running_count = cargo_running_count(line.trim_start());
        // The process must be this binary's, and a matching final inventory,
        // tally and Cargo rerun must not return to the still-open binary.
        // Diagnostic phrases and repeated detail headers provide no proof.
        let interrupted_binary = abort_trailer.belongs_to(binary)
            && !closing.is_some_and(|end| {
                list_reruns.get(&end).is_some_and(|rerun| {
                    binary_banner.is_some_and(|banner| cargo_rerun_matches_binary(rerun, banner))
                        && !cargo_rerun_matches_binary(rerun, line)
                })
            });
        if owner.is_some()
            && !quoted_value.quoted
            && !quoted_value.has_pending_value()
            && matches!(abort_trailer, CargoAbortTrailer::Exited(_))
            && interrupted_binary
            && (following_detail[n] < closing.unwrap_or(lines.len()) || closing.is_none())
            && owner.is_none_or(|name| {
                let Some(next_detail) = lines.get(following_detail[n]) else {
                    return true;
                };
                let end = if cargo_detail_name(next_detail)
                    .is_some_and(|next| failure_key(next) == name)
                {
                    // Only the corroborated process exit above permits a
                    // repeated name in the following binary to own its panic.
                    following_detail[n]
                } else {
                    let introduced = introduced_positions
                        .get(name)
                        .and_then(|positions| {
                            positions.get(positions.partition_point(|position| *position <= n))
                        })
                        .copied()
                        .unwrap_or(lines.len());
                    closing.unwrap_or(lines.len()).min(introduced)
                };
                !has_later_panic(name, n, end)
            })
            && !possible_names[n]
            && native.as_ref().is_none_or(|(boundaries, _)| boundaries[n])
            && (line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests "))
        {
            // A killed test binary cannot print its final list or tally.
            // Its Cargo trailer corroborates this next suite independently
            // of the previous inventory, including equal test names.
            owner = None;
            closing = None;
            expected.clear();
            abort_trailer = CargoAbortTrailer::default();
            quoted_value = CargoValueQuoteState::default();
            unmatched_exit = false;
        }
        let corroborated_closing = closing == Some(n)
            && list_totals
                .get(&n)
                .copied()
                .flatten()
                .is_some_and(|total| declared_count.is_none_or(|declared| declared == total))
            && list_reruns.get(&n).is_some_and(|next| {
                binary_banner.map_or_else(
                    || cargo_rerun_target(next).is_some(),
                    |banner| cargo_rerun_matches_binary(next, banner),
                ) || cargo_suite_start(next)
                    || next.trim_start().starts_with("Compiling ")
                    || next.trim_start().starts_with("Checking ")
            });
        if owner.is_some() && corroborated_closing {
            // The binary's inventory, tally and Cargo ending bound its test
            // output even when a printed quote or container never closes.
            quoted_value = CargoValueQuoteState::default();
        }
        if owner.is_some()
            && (quoted_value.quoted || quoted_value.has_pending_value())
            && closing == Some(n)
        {
            closing = closing_list(n, &expected, binary_banner, declared_count);
        }
        if owner.is_some()
            && !quoted_value.quoted
            && closing == Some(n)
            && unmatched_exit
            && terminal_list != Some(n)
            && !list_reruns.get(&n).is_some_and(|rerun| {
                binary_banner.map_or_else(
                    || cargo_rerun_target(rerun).is_some(),
                    |banner| cargo_rerun_matches_binary(rerun, banner),
                )
            })
        {
            // A different process's printed exit cannot certify this owner's
            // footer. Retain the section until its own ending or terminal
            // tally returns; a lost ending leaves its totals unknown.
            closing = closing_list(n, &expected, binary_banner, declared_count);
        }
        if owner.is_some() && !quoted_value.quoted && closing == Some(n) {
            owner = None;
            closing = None;
            abort_trailer = CargoAbortTrailer::default();
            binary = None;
            binary_banner = None;
            declared_count = None;
            seen_count = false;
            unmatched_exit = false;
        }
        // Preserve the selected reading of a printed value here. The
        // ambiguity analysis also considers corroborated sibling headers
        // while a quote is open, so this reading cannot hide their reports.
        if !quoted_value.quoted
            && let Some(name) = cargo_detail_name(line)
        {
            let key = failure_key(name);
            let corroborated = expected.contains(key)
                || closing.is_some_and(|end| list_has_name(end, key))
                // The preliminary legacy-prefix pass may have shortened a
                // native name. Its suite's final list still corroborates the
                // full header, including subsequent binaries' native names.
                || (closing.is_none()
                    && key.contains(" ... test ")
                    && closing_list(n, &HashSet::new(), binary_banner, declared_count)
                        .is_some_and(|end| list_has_name(end, key)));
            // A corroborated sibling can report Error: or a should_panic
            // note without any panic, or immediately follow such a note.
            if owner.is_none()
                || (owner != Some(key)
                    && corroborated
                    // Printed sibling headers and panics remain the current
                    // test's output when its own panic still follows.
                    && owner.is_none_or(|name| {
                        !has_later_panic(name, n, closing.unwrap_or(following_boundary[n]))
                    }))
            {
                if !expected.contains(key)
                    && let Some((_, suffix)) = key.rsplit_once(" ... test ")
                {
                    // Replace the preliminary shortened spelling once its
                    // real header is accepted. Otherwise a later partial
                    // binary can stay trapped inside this owner's detail.
                    expected.remove(failure_key(suffix));
                }
                expected.insert(key);
                if owner.is_none() || closing.is_none() {
                    closing = closing_list(n, &expected, binary_banner, declared_count);
                }
                owner = Some(key);
                headers[n] = true;
                quoted_value = CargoValueQuoteState::default();
                abort_trailer = CargoAbortTrailer::default();
                unmatched_exit = false;
            }
        }
        owned[n] = owner.is_some();
        if !owned[n]
            && !possible_names[n]
            && let Some(identity) = cargo_binary_identity(line)
        {
            binary = Some(identity);
            binary_banner = Some(*line);
            declared_count = None;
            seen_count = false;
        } else if !owned[n] && !possible_names[n] && running_count.is_some() {
            if seen_count {
                binary = None;
                binary_banner = None;
            }
            declared_count = if seen_count { None } else { running_count };
            seen_count = true;
        } else if !owned[n] && !possible_names[n] && cargo_summary_counts(line).is_some() {
            // A later headerless suite has no corroborated executable. Do
            // not let it borrow a completed binary's process identity.
            binary = None;
            binary_banner = None;
            declared_count = None;
            seen_count = false;
        }
        if owned[n] {
            if !quoted_value.quoted {
                abort_trailer.observe(line);
                if !quoted_value.has_pending_value()
                    && matches!(abort_trailer, CargoAbortTrailer::Exited(_))
                    && !abort_trailer.belongs_to(binary)
                {
                    unmatched_exit = true;
                }
            }
            // Track quotes only in libtest's multiline assertion values;
            // ordinary stdout quotes do not change framing state.
            cargo_value_quote_state(line, &mut quoted_value);
        } else if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            .or_else(|| line.strip_suffix(" --- FAILED"))
        {
            expected.insert(failure_key(status_names.status_name(name)));
        } else if line.starts_with("test result: ")
            || line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ")
            || running_count.is_some()
        {
            expected.clear();
        }
    }
    (owned, headers)
}

type CargoFailureOrigin = (usize, Option<String>, String);
type CargoDetailOrigin = (usize, usize, Option<String>, String);

#[derive(Default)]
struct CargoFramingOrigins {
    failures: Vec<CargoFailureOrigin>,
    details: Vec<CargoDetailOrigin>,
}

pub(crate) fn parse_cargo(output: &str) -> Option<ParsedTestOutput> {
    parse_cargo_with_origins(output, None)
}

fn parse_cargo_with_origins(
    output: &str,
    origins: Option<&mut CargoFramingOrigins>,
) -> Option<ParsedTestOutput> {
    let lines: Vec<_> = output.lines().collect();
    // First frame with the legacy last-prefix rule. Only names accepted by
    // that framing can disambiguate a native path containing the delimiter;
    // quoted data must not corroborate its own invented status prefix.
    let fallback_names = CargoStatusNames::default();
    let (rough_details, rough_headers) = cargo_detail_lines(&lines, &fallback_names);
    let rough_names = cargo_name_lines(&lines, &rough_details, &fallback_names);
    let status_names = CargoStatusNames::new(&lines, &rough_headers, &rough_names);
    let (detail_lines, detail_headers) = cargo_detail_lines(&lines, &status_names);
    let failure_name_lines = cargo_name_lines(&lines, &detail_lines, &status_names);
    parse_cargo_framed_with_origins(
        output,
        &lines,
        &status_names,
        detail_lines,
        detail_headers,
        failure_name_lines,
        origins,
    )
}

fn parse_cargo_framed(
    output: &str,
    lines: &[&str],
    status_names: &CargoStatusNames<'_>,
    detail_lines: Vec<bool>,
    detail_headers: Vec<bool>,
    failure_name_lines: Vec<bool>,
) -> Option<ParsedTestOutput> {
    parse_cargo_framed_with_origins(
        output,
        lines,
        status_names,
        detail_lines,
        detail_headers,
        failure_name_lines,
        None,
    )
}

fn parse_cargo_framed_with_origins(
    output: &str,
    lines: &[&str],
    status_names: &CargoStatusNames<'_>,
    detail_lines: Vec<bool>,
    detail_headers: Vec<bool>,
    failure_name_lines: Vec<bool>,
    mut origins: Option<&mut CargoFramingOrigins>,
) -> Option<ParsedTestOutput> {
    let mut counts = TestCounts::default();
    let mut any_summary = false;
    let mut counts_overflow = false;
    let mut suite_open = false;
    let mut suite_started = false;
    let mut missing_summary = false;
    let mut unreported_failures = false;
    for (n, (line, in_detail)) in lines.iter().copied().zip(&detail_lines).enumerate() {
        if *in_detail || failure_name_lines[n] {
            continue;
        }
        let trimmed = line.trim_start();
        if line == "failures:" {
            unreported_failures = true;
        }
        if trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ") {
            missing_summary |= suite_open || unreported_failures;
            suite_open = true;
            suite_started = false;
        } else if cargo_running_count(trimmed).is_some() {
            missing_summary |= suite_open && suite_started;
            suite_open = true;
            suite_started = true;
        } else if line.starts_with("test ")
            && [" ... ok", " ... ignored", " ... FAILED"]
                .iter()
                .any(|suffix| line.ends_with(*suffix))
        {
            suite_open = true;
            suite_started = true;
        }
        let Some(suite) = cargo_summary_counts(line) else {
            continue;
        };
        match (
            counts.passed.checked_add(suite.passed),
            counts.failed.checked_add(suite.failed),
            counts.ignored.checked_add(suite.ignored),
        ) {
            (Some(passed), Some(failed), Some(ignored)) => {
                counts = TestCounts {
                    passed,
                    failed,
                    ignored,
                };
            }
            _ => counts_overflow = true,
        }
        any_summary = true;
        suite_open = false;
        suite_started = false;
        unreported_failures = false;
    }
    // A bare list is a useful partial libtest capture, but must not steal a
    // recognized runner's stdout when no original Cargo framing survived.
    if !any_summary
        && !suite_open
        && !detail_headers.iter().any(|header| *header)
        && detect_other_test_format(output)
    {
        return None;
    }
    // Match by suite AND name. Equal names in different binaries are separate
    // failures; indexed lookups also avoid quadratic many-failure parsing.
    let mut details: HashMap<(usize, String), String> = HashMap::new();
    let mut detail_names = Vec::new();
    let mut names = Vec::new();
    let mut binaries = vec![None];
    let mut suite = 0;
    let mut suite_ended = false;
    let mut suite_depth = 0_usize;
    let mut ended_list = false;
    let mut current: Option<(String, Vec<&str>)> = None;
    let mut current_start = 0;
    for (line_number, line) in lines.iter().copied().enumerate() {
        let in_detail = detail_lines[line_number];
        if in_detail && !detail_headers[line_number] && current.is_none() {
            // Passing output has no failure owner. Its printed summaries and
            // banners cannot split this binary or introduce failure names.
            continue;
        }
        if !in_detail && let Some((name, block)) = current.take() {
            if let Some(origins) = origins.as_mut() {
                origins.details.push((
                    current_start,
                    line_number,
                    binaries[suite].clone(),
                    name.clone(),
                ));
            }
            detail_names.push((suite, name.clone()));
            let text = details.entry((suite, name)).or_default();
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&join_block(&block));
        }
        if failure_name_lines[line_number]
            && let Some(name) = cargo_failure_name(line)
        {
            names.push((suite, name.to_owned()));
            if let Some(origins) = origins.as_mut() {
                origins
                    .failures
                    .push((line_number, binaries[suite].clone(), name.to_owned()));
            }
            ended_list = true;
            continue;
        }
        if current.is_none()
            && (line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests "))
        {
            binaries.push(Some(line.to_owned()));
            suite = binaries.len() - 1;
            suite_ended = false;
            suite_depth = 0;
            ended_list = false;
        } else if current.is_none()
            && (suite_ended || ended_list && suite_depth <= 1)
            && (line.starts_with("running ")
                || line.starts_with("test ")
                || line == "failures:"
                || detail_headers[line_number])
        {
            binaries.push(None);
            suite = binaries.len() - 1;
            suite_ended = false;
            suite_depth = 0;
            ended_list = false;
        }
        if current.is_none() {
            if cargo_running_count(line).is_some() {
                suite_depth = suite_depth.saturating_add(1);
            } else if line.starts_with("test result: ") {
                // A child libtest completion leaves its parent binary open.
                // After the outer completion, a later headerless invocation
                // gets a distinct unknown context instead of the old header.
                suite_depth = suite_depth.saturating_sub(1);
                suite_ended = suite_depth == 0;
                ended_list = suite_ended;
            } else if suite_depth == 0
                && line.starts_with("test ")
                && [" ... ok", " ... ignored", " ... FAILED"]
                    .iter()
                    .any(|suffix| line.ends_with(suffix))
            {
                suite_depth = 1;
            }
        }
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            && current.is_none()
        {
            // Child tests may print without a newline while their parent
            // prints its status. Prefer a corroborated native name (which
            // can itself contain this delimiter), then the last test prefix.
            let name = status_names.status_name(name);
            names.push((suite, name.to_owned()));
            if let Some(origins) = origins.as_mut() {
                origins
                    .failures
                    .push((line_number, binaries[suite].clone(), name.to_owned()));
            }
        }
        if detail_headers[line_number]
            && let Some(name) = cargo_detail_name(line)
        {
            if let Some((name, block)) = current.take() {
                if let Some(origins) = origins.as_mut() {
                    origins.details.push((
                        current_start,
                        line_number,
                        binaries[suite].clone(),
                        name.clone(),
                    ));
                }
                detail_names.push((suite, name.clone()));
                let text = details.entry((suite, name)).or_default();
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&join_block(&block));
            }
            if let Some(origins) = origins.as_mut() {
                origins
                    .failures
                    .push((line_number, binaries[suite].clone(), name.to_owned()));
            }
            current_start = line_number + 1;
            current = Some((name.to_owned(), Vec::new()));
            continue;
        }
        if !in_detail && line == "failures:" {
            continue;
        }
        if let Some((_, block)) = current.as_mut() {
            block.push(line);
        }
    }
    if let Some((name, block)) = current.take() {
        if let Some(origins) = origins.as_mut() {
            origins.details.push((
                current_start,
                lines.len(),
                binaries[suite].clone(),
                name.clone(),
            ));
        }
        detail_names.push((suite, name.clone()));
        details
            .entry((suite, name))
            .or_default()
            .push_str(&join_block(&block));
    }
    // Partial and interleaved captures can lose individual status lines.
    // Framed details still identify failures, even if other statuses survived.
    names.extend(detail_names);
    let mut seen = HashSet::new();
    let mut failures = Vec::new();
    let mut failure_binaries = Vec::new();
    for (suite, name) in names {
        let lookup = name.strip_suffix(" - should panic").unwrap_or(&name);
        if !seen.insert((suite, lookup.to_owned())) {
            continue;
        }
        let detail = details
            .remove(&(suite, lookup.to_owned()))
            .unwrap_or_default();
        failures.push(TestFailure { name, detail });
        failure_binaries.push(binaries[suite].clone());
    }
    if !(any_summary
        || !failures.is_empty()
        || output
            .lines()
            .any(|line| line.starts_with("test ") && line.contains("has been running for over "))
        || (suite_open && output.lines().any(|line| line.trim_start() == "Caused by:")))
    {
        return None;
    }
    Some(ParsedTestOutput {
        counts: (any_summary
            && !counts_overflow
            && !missing_summary
            && !suite_open
            && !unreported_failures)
            .then_some(counts),
        failures,
        failure_binaries,
        detail_lines,
        failure_name_lines,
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
        failure_binaries: Vec::new(),
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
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
        failure_binaries: Vec::new(),
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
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
    Some(ParsedTestOutput {
        counts,
        failures,
        failure_binaries: Vec::new(),
        detail_lines: Vec::new(),
        failure_name_lines: Vec::new(),
    })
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
    // Stored summaries omit transient report choices. Rebuild those choices
    // only when this capture agrees with the supplied summary.
    let refreshed = summary
        .cargo_ambiguity
        .as_ref()
        .filter(|ambiguity| {
            !ambiguity.definite_failures.is_empty() && ambiguity.owner_report_priorities.is_empty()
        })
        .and_then(|_| {
            let fresh = summarize_test_output(safe_output);
            (fresh == *summary).then_some(fresh)
        });
    let summary = refreshed.as_ref().unwrap_or(summary);
    if let Some(ambiguity) = &summary.cargo_ambiguity {
        let compiler = crate::rust_output::compiler_for_test_output(
            safe_output,
            TEST_RUN_FAILURE_DETAIL_MAX_BYTES / 4,
        );
        let compiler_cost = compiler.as_ref().map_or(0, |text| {
            crate::provider_request_text_projection_bytes(text)
        });
        let mut out = render_cargo_ambiguity(
            ambiguity,
            TEST_RUN_FAILURE_DETAIL_MAX_BYTES.saturating_sub(compiler_cost + 512),
        );
        if let Some(compiler) = compiler {
            out.push_str(&compiler);
            out.push('\n');
        }
        if context.capture_retained {
            out.push_str(&capture_paging_hint(
                context.call_id,
                context.output_bytes,
                context.source_unavailable_bytes_at_least,
            ));
            out.push('\n');
        }
        return out;
    }
    let mut out = String::new();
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
    let complete_inline = context.limit_reached.is_none()
        && context.source_unavailable_bytes_at_least == 0
        && safe_output.len() <= PROCESS_INLINE_RETENTION_BYTES;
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
    if !summary.failures.is_empty() {
        let mut section = String::from("failing tests (verbatim):\n");
        for failure in summary.failures.iter().take(TEST_RUN_MAX_LISTED_FAILURES) {
            let _ = writeln!(section, "--- {} ---", failure.name);
            if failure.detail.is_empty() {
                section.push_str("(no per-test output captured; page the capture)\n");
            } else {
                section.push_str(&failure.detail);
                section.push('\n');
            }
        }
        if summary.failures.len() > TEST_RUN_MAX_LISTED_FAILURES {
            let _ = writeln!(
                section,
                "[... {} more failing tests; page the capture for the rest]",
                summary.failures.len() - TEST_RUN_MAX_LISTED_FAILURES
            );
        }
        // Long printed output must not spend the report allowance before
        // the owner's Result error or should_panic note. A quoted header in
        // front of such a report also needs an explicit owner index.
        let needs_index = summary.failures.iter().any(|failure| {
            let lines: Vec<_> = failure.detail.lines().collect();
            let data = cargo_closed_value_lines(&lines).0;
            let printed_header = lines
                .iter()
                .zip(&data)
                .any(|(line, data)| *data && cargo_detail_name(line).is_some());
            (printed_header || section.len() > TEST_RUN_FAILURE_DETAIL_MAX_BYTES)
                && lines.iter().zip(&data).any(|(line, data)| {
                    !data
                        && (line.trim_start().starts_with("Error:")
                            || line
                                .trim_start()
                                .starts_with("note: test did not panic as expected"))
                })
        });
        if summary.format == TestOutputFormat::CargoTest
            && needs_index
            && let Some(mut parsed) = parse_cargo(&strip_ansi(safe_output))
        {
            let total = parsed.failures.len();
            parsed.failures.truncate(TEST_RUN_MAX_LISTED_FAILURES);
            parsed
                .failure_binaries
                .truncate(TEST_RUN_MAX_LISTED_FAILURES);
            out.push_str("failing test reports:\n");
            out.push_str(&crate::rust_output::compact_failures(
                &parsed,
                &[],
                parsed.failures.len(),
                TEST_RUN_FAILURE_DETAIL_MAX_BYTES.saturating_sub(256),
            ));
            out.push('\n');
            if total > TEST_RUN_MAX_LISTED_FAILURES {
                let _ = writeln!(
                    out,
                    "[... {} more failing tests; page the capture for the rest]",
                    total - TEST_RUN_MAX_LISTED_FAILURES
                );
            }
        } else {
            match elide_text_head_tail(
                &section,
                TEST_RUN_FAILURE_DETAIL_MAX_BYTES,
                "test_run_failure_detail",
            ) {
                Some(elided) => out.push_str(&elided.text),
                None => out.push_str(&section),
            }
        }
    } else if summary.counts.is_some_and(|counts| counts.failed > 0) {
        out.push_str(
            "failing-test details were not found in the recognized output sections; page the capture\n",
        );
    }
    if complete_inline {
        out.push_str("full output (complete):\n");
        out.push_str(safe_output);
        if !safe_output.ends_with('\n') {
            out.push('\n');
        }
        return out;
    }
    if summary.format == TestOutputFormat::Unknown || silent_failure {
        out.push_str("output tail:\n");
        match elide_text_head_tail(
            safe_output,
            TEST_RUN_UNKNOWN_TAIL_MAX_BYTES,
            "test_run_unknown_format_tail",
        ) {
            Some(elided) => out.push_str(&elided.text),
            None => out.push_str(safe_output),
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    if context.capture_retained {
        out.push_str(&capture_paging_hint(
            context.call_id,
            context.output_bytes,
            context.source_unavailable_bytes_at_least,
        ));
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod ambiguity_contract_tests {
    use super::{parse_cargo, summarize_test_output};

    #[test]
    fn completed_cargo_runs_keep_independent_parsed_failures() {
        // The ambiguity classifier needs all observed occurrences before it
        // determines which identities are definite or possible. A later run's
        // binary map or counted target report cannot consume an earlier run.
        for raw in [
            include_str!("../tests/fixtures/test_output_cargo_runs/fresh-repeat-fail-fail.raw"),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/fresh-repeat-different-feature.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/fresh-repeat-fail-fail-crlf.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/fresh-repeat-different-feature-crlf.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-cached-release-features.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-cached-release-features-crlf.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-cached-custom-features.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-cached-custom-features-crlf.raw"
            ),
        ] {
            let parsed = parse_cargo(raw).expect("real sequential Cargo runs");
            assert_eq!(parsed.failures.len(), 2);
            assert_eq!(parsed.counts.expect("observed tallies").failed, 2);
            for failure in &parsed.failures {
                assert_eq!(failure.detail.matches("thread '").count(), 1);
            }
        }
    }

    #[test]
    fn completed_workspace_runs_keep_independent_parsed_failures() {
        // These workspace captures include a printed Cargo transcript. Each
        // real run still contributes one intact observed failure report.
        for raw in [
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-workspace-blank-ending.raw"
            ),
            include_str!(
                "../tests/fixtures/test_output_cargo_runs/sibling-workspace-blank-ending-crlf.raw"
            ),
        ] {
            let parsed = parse_cargo(raw).expect("real sequential Cargo runs");
            assert_eq!(parsed.failures.len(), 2);
            assert_eq!(parsed.counts.expect("observed tallies").failed, 2);
            for failure in &parsed.failures {
                assert_eq!(failure.detail.matches("thread '").count(), 1);
            }
        }
    }

    #[test]
    fn selected_failure_reports_preserve_their_ending_and_repair_context() {
        // These normalized legacy inputs come from the existing ownership
        // tests. Selected reports must remain intact before the separate
        // ambiguity classifier compares possible framings of the same bytes.
        for (label, raw, headerless) in [
            (
                "completed before headerless",
                include_str!(
                    "../tests/fixtures/test_output_selected_framing/completed-before-headerless.raw"
                ),
                true,
            ),
            (
                "pending container",
                include_str!(
                    "../tests/fixtures/test_output_selected_framing/pending-container.raw"
                ),
                false,
            ),
            (
                "printed abort",
                include_str!("../tests/fixtures/test_output_selected_framing/printed-abort.raw"),
                false,
            ),
            (
                "returning footer",
                include_str!("../tests/fixtures/test_output_selected_framing/returning-footer.raw"),
                false,
            ),
            (
                "returning inventory",
                include_str!(
                    "../tests/fixtures/test_output_selected_framing/returning-inventory.raw"
                ),
                false,
            ),
            (
                "terminal tally",
                include_str!("../tests/fixtures/test_output_selected_framing/terminal-tally.raw"),
                false,
            ),
            (
                "printed blank ending",
                include_str!(
                    "../tests/fixtures/test_output_cargo_runs/sibling-printed-blank-completed-run.raw"
                ),
                false,
            ),
            (
                "printed unseparated ending",
                include_str!(
                    "../tests/fixtures/test_output_cargo_runs/sibling-printed-completed-run.raw"
                ),
                false,
            ),
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = raw.replace('\n', newline);
                let parsed = parse_cargo(&raw).expect("libtest report");
                assert_eq!(
                    parsed.counts,
                    Some(super::TestCounts {
                        passed: 0,
                        failed: 1,
                        ignored: 0
                    }),
                    "{label} {newline:?}"
                );
                assert_eq!(parsed.failures.len(), 1, "{label} {newline:?}");
                let failure = &parsed.failures[0];
                assert_eq!(failure.name, "actual", "{label}");
                assert_eq!(failure.detail.matches("thread '").count(), 1, "{label}");
                assert_eq!(
                    failure.detail.matches("REAL_REPAIR_MARKER").count(),
                    1,
                    "{label}"
                );
                assert_eq!(parsed.failure_binaries.len(), 1, "{label}");
                assert_eq!(parsed.failure_binaries[0].is_none(), headerless, "{label}");
            }
        }
    }

    #[test]
    fn a_headerless_report_does_not_reopen_the_completed_report() {
        // Synthetic partial legacy output: a completed report followed by a
        // second report whose Cargo banner and opening count were lost.
        let raw = include_str!(
            "../tests/fixtures/test_output_selected_framing/headerless-after-completed.raw"
        );
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            let parsed = parse_cargo(&raw).expect("two observed reports");
            assert_eq!(
                parsed.counts,
                Some(super::TestCounts {
                    passed: 0,
                    failed: 2,
                    ignored: 0
                })
            );
            assert_eq!(parsed.failures.len(), 2);
            assert_eq!(parsed.failure_binaries.len(), 2);
            assert!(parsed.failure_binaries[0].is_some());
            assert!(parsed.failure_binaries[1].is_none());
            for (failure, own, other) in [
                (
                    &parsed.failures[0],
                    "FIRST_REPAIR_MARKER",
                    "FOLLOWING_REPAIR_MARKER",
                ),
                (
                    &parsed.failures[1],
                    "FOLLOWING_REPAIR_MARKER",
                    "FIRST_REPAIR_MARKER",
                ),
            ] {
                assert_eq!(failure.name, "actual");
                assert_eq!(failure.detail.matches("thread '").count(), 1);
                assert!(failure.detail.contains(own));
                assert!(!failure.detail.contains(other));
            }
        }
    }

    #[test]
    fn later_binary_reports_keep_their_own_repair_context() {
        // Derived from returning_footer_detection_keeps_independent_binary_inventories:
        // the second binary also prints a nested libtest example.
        let raw =
            include_str!("../tests/fixtures/test_output_selected_framing/later-binary-reports.raw");
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            let parsed = parse_cargo(&raw).expect("two binary reports");
            assert_eq!(
                parsed.counts,
                Some(super::TestCounts {
                    passed: 0,
                    failed: 2,
                    ignored: 0
                })
            );
            assert_eq!(parsed.failures.len(), 2);
            assert_eq!(parsed.failure_binaries.len(), 2);
            for (n, own, other, binary) in [
                (
                    0,
                    "src/first.rs:7:5:",
                    "src/second.rs:7:5:",
                    "Running tests/first.rs",
                ),
                (
                    1,
                    "src/second.rs:7:5:",
                    "src/first.rs:7:5:",
                    "Running tests/second.rs",
                ),
            ] {
                assert_eq!(parsed.failures[n].name, "shared");
                assert!(parsed.failures[n].detail.contains(own));
                assert!(!parsed.failures[n].detail.contains(other));
                assert!(
                    parsed.failure_binaries[n]
                        .as_deref()
                        .is_some_and(|value| value.trim() == binary)
                );
            }
        }
    }

    #[test]
    fn definite_failure_index_obeys_caps_and_exact_omission_counts() {
        let raw = include_str!("../tests/fixtures/test_output_ambiguity/300-possible-failures.raw");
        let mut ambiguity = summarize_test_output(raw).cargo_ambiguity.expect("tiers");
        ambiguity
            .definite_failures
            .append(&mut ambiguity.possible_failures);
        for budget in [512, 1024, 3072, 12 * 1024, 64 * 1024] {
            let view = super::render_cargo_ambiguity(&ambiguity, budget);
            assert!(crate::provider_request_text_projection_bytes(&view) <= budget);
            assert!(view.contains(&ambiguity.disclosure));
            let shown = view
                .lines()
                .filter(|line| {
                    line.starts_with("definite failure: ") && line.ends_with(" occurrences)")
                })
                .count();
            let omitted = ambiguity.definite_failures.len() - shown;
            if omitted > 0 {
                assert!(view.contains(&format!(
                    "{omitted} more definite failures omitted; see full output"
                )));
            } else {
                assert!(!view.contains("more definite failures omitted"));
            }
            assert!(!view.contains("possible failure:"));
        }
    }

    #[test]
    fn quoted_test_output_keeps_the_shared_ownership_mask() {
        let raw = include_str!("../tests/fixtures/test_output_ownership/quoted.raw");
        let parsed = parse_cargo(raw).expect("Cargo capture");
        assert_eq!(parsed.failures.len(), 1);
        assert_eq!(parsed.failures[0].name, "actual");
        let mut checked = 0;
        for (n, line) in raw.lines().enumerate() {
            if line.contains("process didn't exit successfully:")
                || line.trim_start() == "Running tests/printed.rs"
                || line == "test invented ... FAILED"
            {
                assert!(parsed.detail_lines[n], "captured line remains data: {line}");
                assert!(!parsed.failure_name_lines[n]);
                checked += 1;
            }
        }
        assert_eq!(checked, 3);
        let summary = summarize_test_output(raw);
        assert_eq!(summary.counts, None);
        assert_eq!(summary.failures.len(), 1);
        assert!(
            summary
                .cargo_ambiguity
                .expect("quoted text is untrusted invocation evidence")
                .possible_failures
                .iter()
                .any(|entry| entry.failure.name == "invented")
        );
    }
}
