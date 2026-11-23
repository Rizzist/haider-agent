#![allow(clippy::expect_used)]

use haider_tools::{
    TestFailure, TestRunRenderContext, TestRunSummary, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};
use serde_json::Value;
use std::{collections::HashMap, path::Path};

const VIEWS: [&str; 3] = ["foreground", "digest", "test-run"];
const FORMS: [&str; 16] = [
    "left: \"R22_UNCLOSED",
    "right: \"R22_UNCLOSED",
    "left: r###\"R22_UNCLOSED",
    "left: Some(\"R22_UNCLOSED",
    "left: \"R22_UNCLOSED\ncontinued printed value",
    "left: [R22_UNCLOSED",
    "right: {R22_UNCLOSED",
    "left: (R22_UNCLOSED",
    "left: \"R22_UNCLOSED\\",
    "left:\n    [\n        r###\"R22_UNCLOSED",
    "left: b\"R22_UNCLOSED",
    "right: br##\"R22_UNCLOSED",
    "left: Some([Ok(b\"R22_UNCLOSED",
    "left: \"R22_ESCAPED\\\"still open",
    "left: \"R22_CLOSE_IN_LATER_TEST",
    "left: r###\"R22_CLOSE_IN_LATER_TEST",
];

fn rows() -> Vec<Value> {
    serde_json::from_str(include_str!(
        "fixtures/test_output_sibling_values/expectations.json"
    ))
    .expect("recorded wave owner identities")
}

fn raw(row: &Value) -> String {
    // read_to_string preserves CRLF; fixture hashes separately prove the bytes.
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_output_sibling_values")
            .join(row["raw"].as_str().expect("capture")),
    )
    .expect("real Cargo capture")
}

fn owner(name: &str) -> &str {
    name.strip_suffix(" - should panic").unwrap_or(name)
}

fn failures(summary: &TestRunSummary) -> Vec<&TestFailure> {
    summary
        .failures
        .iter()
        .chain(
            summary
                .cargo_ambiguity
                .iter()
                .flat_map(|a| a.possible_failures.iter().map(|e| &e.failure)),
        )
        .collect()
}

fn views(raw: &str, summary: &TestRunSummary) -> [String; 3] {
    [
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("digest")
            .0,
        render_test_run_output(
            summary,
            raw,
            &TestRunRenderContext {
                call_id: "sibling-value",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
    ]
}

// Read the product's failure sections, excluding the public raw-output fallback.
// Numbered repair sections refer to the preceding definite/possible owner index.
fn owner_reports(text: &str) -> HashMap<String, String> {
    let text = text.split("\nfull output (").next().expect("view prefix");
    let mut result: HashMap<String, String> = HashMap::new();
    let mut index = Vec::new();
    let mut current = None;
    let numbered = text.contains("repair candidates for failure owner ");
    for line in text.lines() {
        let identity = line
            .strip_prefix("definite failure: ")
            .or_else(|| line.strip_prefix("possible failure: "))
            .and_then(|s| s.rsplit_once(" ("))
            .map(|(name, _)| owner(name).to_owned());
        if let Some(name) = &identity {
            index.push(name.clone());
        }
        if let Some(number) = line.strip_prefix("repair candidates for failure owner ") {
            let n: usize = number.trim_end_matches(':').parse().expect("owner number");
            current = index.get(n - 1).cloned();
        } else if !numbered {
            let header = line
                .strip_prefix("---- ")
                .and_then(|s| {
                    s.strip_suffix(" stdout ----")
                        .or_else(|| s.strip_suffix(" stderr ----"))
                })
                .or_else(|| {
                    line.strip_prefix("--- ")
                        .and_then(|s| s.strip_suffix(" ---"))
                })
                .or_else(|| {
                    line.strip_prefix("test ")
                        .and_then(|s| s.strip_suffix(" ... FAILED"))
                });
            if let Some(name) = header {
                current = Some(owner(name).to_owned());
            } else if identity.is_some() {
                current = identity;
            }
        }
        if line.starts_with("printed test output (") || line.starts_with("possible compiler ") {
            current = None;
        }
        if let Some(name) = &current {
            result
                .entry(name.clone())
                .or_default()
                .push_str(&format!("{line}\n"));
        }
    }
    result
}

fn compare_reports(
    reports: &HashMap<String, String>,
    expected: &Value,
    missing: &Value,
    case: &str,
) -> usize {
    let mut checked = 0;
    for (name, markers) in expected.as_object().expect("owner identities") {
        for marker in markers.as_array().expect("repair identities") {
            if missing[name]
                .as_array()
                .is_some_and(|xs| xs.contains(marker))
            {
                continue;
            }
            let marker = marker.as_str().expect("location or repair message");
            assert!(
                reports.get(name).is_some_and(|body| body.contains(marker)),
                "{case}: {name} lost its own {marker}; reports={reports:?}"
            );
            checked += 1;
        }
    }
    checked
}

fn check(raw: &str, row: &Value, case: &str) -> usize {
    let summary = summarize_test_output(raw);
    let mut reports: HashMap<String, String> = HashMap::new();
    for failure in failures(&summary) {
        reports
            .entry(owner(&failure.name).to_owned())
            .or_default()
            .push_str(&failure.detail);
    }
    let mut checked = compare_reports(
        &reports,
        &row["expected"],
        &row["wave"]["missing_owner_detail"],
        case,
    );
    // A report retained under a different failure is still an ownership loss.
    for (name, markers) in row["expected"].as_object().expect("owners") {
        for (other, body) in &reports {
            if other == name {
                continue;
            }
            for marker in markers.as_array().expect("markers") {
                assert!(
                    !body.contains(marker.as_str().expect("marker")),
                    "{case}: moved {name}'s report into {other}"
                );
            }
        }
    }
    for ((view, text), expected) in VIEWS
        .into_iter()
        .zip(views(raw, &summary))
        .zip(VIEWS.map(|v| &row["wave"]["views"][v]["missing"]))
    {
        for marker in row["compiler_views"][view]
            .as_array()
            .expect("wave compiler identities")
        {
            assert!(
                text.contains(marker.as_str().expect("compiler marker")),
                "{case} {view}: lost compiler identity {marker}"
            );
        }
        // The adapter may retain the complete native transcript after its
        // one-line summary. That is the same complete-source case as `raw`,
        // and quoted headers must not be reinterpreted as physical owners.
        let normalized = raw.replace("\r\n", "\n");
        let complete_native = text.split_once('\n').is_some_and(|(header, body)| {
            header.starts_with("cargo test:")
                && body.replace("\r\n", "\n").trim_end_matches('\n')
                    == normalized.trim_end_matches('\n')
        });
        if text == raw
            || complete_native
            || text
                .split_once("full output (raw text):\n")
                .is_some_and(|(_, full)| full == raw)
        {
            continue;
        }
        checked += compare_reports(
            &owner_reports(&text),
            &row["expected"],
            expected,
            &format!("{case} {view}"),
        );
    }
    checked
}

#[test]
fn astra_sibling_reports_stay_with_their_own_failure_in_every_view() {
    let rows = rows();
    for row in &rows {
        check(&raw(row), row, row["raw"].as_str().expect("case"));
    }
    assert_eq!(rows.len(), 108);
}

#[test]
fn a_later_closing_quote_cannot_suppress_the_disclosure() {
    for row in rows().iter().filter(|r| {
        r["case"]
            .as_str()
            .expect("case")
            .starts_with("cross-string")
            || r["case"].as_str().expect("case").starts_with("cross-raw")
    }) {
        let raw = raw(row);
        let summary = summarize_test_output(&raw);
        assert!(
            summary.cargo_ambiguity.is_some(),
            "{}: later test closes earlier quote",
            row["case"]
        );
        for text in views(&raw, &summary) {
            assert!(
                text.contains("totals and Cargo run count are unknown")
                    && text.contains("task_output")
            );
        }
    }
}

#[test]
fn generated_owner_specific_differential_preserves_locations_and_messages() {
    let mut cases = 0;
    let mut compared = 0;
    for row in rows().iter().filter(|r| {
        let case = r["case"].as_str().expect("case");
        case.starts_with("ordinary")
            || case.starts_with("string-stderr")
            || case.starts_with("string-split")
    }) {
        let original = raw(row).replacen("left: \"R7_UNCLOSED", "R22 ordinary value", 1);
        let newline = if original.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        for name in row["expected"].as_object().expect("owners").keys() {
            let header_text = format!("---- {name} stdout ----");
            let headers: Vec<_> = original
                .match_indices(&header_text)
                .map(|(n, _)| n)
                .collect();
            assert!(!headers.is_empty(), "owner header: {name}");
            for header in headers {
                let after_header = header + original[header..].find('\n').expect("newline") + 1;
                let end = original[after_header..]
                    .find("\n---- ")
                    .map_or(original.len(), |n| after_header + n);
                let body = &original[after_header..end];
                let report = body
                    .find("thread '")
                    .or_else(|| body.find("Error:"))
                    .or_else(|| body.find("note: test did not panic"))
                    .expect("owner report")
                    + after_header;
                let report_lines = if original[report..].starts_with("thread '") {
                    2
                } else {
                    1
                };
                let after_message = report
                    + original[report..]
                        .split_inclusive('\n')
                        .take(report_lines)
                        .map(str::len)
                        .sum::<usize>();
                for (form, value) in FORMS.into_iter().enumerate() {
                    for (position, offset) in [after_header, report, after_message]
                        .into_iter()
                        .enumerate()
                    {
                        let mut closing_offsets = vec![None];
                        if form >= 14
                            && let Some(next) = original[after_header..].find("\n---- ")
                        {
                            let next = after_header + next + 1;
                            let next_body =
                                next + original[next..].find('\n').expect("sibling newline") + 1;
                            let next_end = original[next_body..]
                                .find("\n---- ")
                                .map_or(original.len(), |n| next_body + n);
                            let body = &original[next_body..next_end];
                            let report = body
                                .find("thread '")
                                .or_else(|| body.find("Error:"))
                                .or_else(|| body.find("note: test did not panic"));
                            let mut offsets = vec![next_body];
                            if let Some(report) = report {
                                let report = next_body + report;
                                offsets.push(report);
                                let lines = if original[report..].starts_with("thread '") {
                                    2
                                } else {
                                    1
                                };
                                offsets.push(
                                    report
                                        + original[report..]
                                            .split_inclusive('\n')
                                            .take(lines)
                                            .map(str::len)
                                            .sum::<usize>(),
                                );
                            }
                            offsets.sort_unstable();
                            offsets.dedup();
                            closing_offsets = offsets.into_iter().map(Some).collect();
                        }
                        for closing_offset in closing_offsets {
                            let mut generated = original.clone();
                            if let Some(closing_offset) = closing_offset {
                                generated.insert_str(
                                    closing_offset,
                                    &format!(
                                        "{}{newline}",
                                        if form == 14 { "\"" } else { "\"###" }
                                    ),
                                );
                            }
                            generated.insert_str(
                                offset,
                                &format!("{}{newline}{newline}", value.replace('\n', newline)),
                            );
                            let case = format!(
                                "{} owner={name} header={header} form={form} position={position} close={closing_offset:?}",
                                row["case"]
                            );
                            compared += check(&generated, row, &case);
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(cases >= 1_000, "every control owner and insertion position");
    assert!(
        compared >= cases * 8,
        "every view must check owner-specific repairs"
    );
    eprintln!(
        "owner-specific differential: {cases} inputs; {compared} owner/location/message comparisons"
    );
}

#[test]
fn owner_specific_differential_rejects_names_only_and_moved_reports() {
    let expected = serde_json::json!({"first": ["first.rs:1:2", "FIRST_REPAIR"], "second": ["Error: SECOND_RESULT"]});
    for reports in [
        HashMap::from([
            ("first".to_owned(), "first second".to_owned()),
            ("second".to_owned(), "second".to_owned()),
        ]),
        HashMap::from([
            (
                "first".to_owned(),
                "first.rs:1:2 FIRST_REPAIR Error: SECOND_RESULT".to_owned(),
            ),
            ("second".to_owned(), "second".to_owned()),
        ]),
    ] {
        assert!(
            std::panic::catch_unwind(|| compare_reports(
                &reports,
                &expected,
                &Value::Null,
                "missing repair"
            ))
            .is_err(),
            "names alone cannot satisfy the differential"
        );
    }
}

#[test]
fn unclosed_values_inside_panic_messages_keep_the_following_repair() {
    let mut cases = 0;
    for row in rows()
        .iter()
        .filter(|r| matches!(r["case"].as_str(), Some("ordinary" | "ordinary-crlf")))
    {
        let original = raw(row);
        let newline = if original.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        for name in row["expected"].as_object().expect("owners").keys() {
            let report = original
                .find(&format!("thread '{name}'"))
                .expect("panic header");
            let after_report = report + original[report..].find('\n').expect("newline") + 1;
            for (form, value) in FORMS.into_iter().enumerate() {
                let mut generated = original.clone();
                generated.insert_str(
                    after_report,
                    &format!("{}{newline}{newline}", value.replace('\n', newline)),
                );
                check(
                    &generated,
                    row,
                    &format!("interposed message {name} form={form}"),
                );
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 64);
}

#[test]
fn later_binary_reports_belong_to_their_possible_owner() {
    let mut cases = 0;
    for (name, binary, location) in [
        (
            "fresh-repeat-different-feature",
            Some("astra_r3_real-db559f71b53833fa"),
            "src/lib.rs:24:5:",
        ),
        ("fresh-repeat-quiet", None, "src/lib.rs:24:5:"),
        (
            "sibling-cached-custom-features",
            Some("sol_r16_cached_profiles-4f583660f506aa86"),
            "src/lib.rs:24:5:",
        ),
        (
            "sibling-cached-release-features",
            Some("sol_r16_cached_profiles-a0dc532811c03762"),
            "src/lib.rs:24:5:",
        ),
        (
            "sibling-workspace-blank-ending",
            Some("second-ba91159d5e7e64c8"),
            "second/src/lib.rs:24:5:",
        ),
        (
            "sibling-workspace-printed-libraries",
            Some("second-ba91159d5e7e64c8"),
            "second/src/lib.rs:1:23:",
        ),
    ] {
        for ending in ["", "-crlf"] {
            let raw = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/test_output_cargo_runs")
                    .join(format!("{name}{ending}.raw")),
            )
            .expect("real multi-run capture");
            let summary = summarize_test_output(&raw);
            let ambiguity = summary
                .cargo_ambiguity
                .as_ref()
                .expect("alternative captured section remains open");
            let index = ambiguity
                .possible_failures
                .iter()
                .position(|entry| {
                    entry.failure.name == "actual"
                        && binary.map_or_else(
                            || entry.binary.is_none(),
                            |binary| entry.binary.as_ref().is_some_and(|b| b.contains(binary)),
                        )
                })
                .expect("later possible owner with its own binary");
            let later = &ambiguity.possible_failures[index];
            assert!(
                later.failure.detail.contains("REAL_REPAIR_MARKER run2")
                    && later.failure.detail.contains(location),
                "{name}: later owner's report"
            );
            assert!(
                ambiguity
                    .definite_failures
                    .iter()
                    .all(|entry| !entry.failure.detail.contains("REAL_REPAIR_MARKER run2")),
                "{name}: later report moved into a definite owner"
            );
            for text in views(&raw, &summary) {
                let text = text
                    .split("\nfull output (")
                    .next()
                    .expect("summary prefix");
                let heading = format!(
                    "repair candidates for failure owner {}:",
                    ambiguity.definite_failures.len() + index + 1
                );
                let body = text
                    .split_once(&heading)
                    .expect("possible owner's repair section")
                    .1
                    .split("repair candidates for failure owner ")
                    .next()
                    .expect("repair body")
                    .split("printed test output (")
                    .next()
                    .expect("report before printed framing");
                assert!(
                    body.contains("possible failure: actual")
                        && body.contains("REAL_REPAIR_MARKER run2")
                        && body.contains(location),
                    "{name}: possible owner lost its repair\n{text}"
                );
                if let Some(binary) = binary {
                    assert!(body.contains(binary), "{name}: wrong report binary");
                }
            }
            cases += 1;
        }
    }
    assert_eq!(cases, 12);
}

#[test]
fn printed_earlier_panic_cannot_hide_a_siblings_repair_or_disclosure() {
    for case in [
        "printed-owner",
        "printed-owner-crlf",
        "close-and-printed-owner",
        "close-and-printed-owner-crlf",
    ] {
        let raw = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/test_output_sibling_values")
                .join(format!("lookahead-{case}.raw")),
        )
        .expect("real Cargo capture");
        let row = serde_json::json!({
            "expected": {"a_first": ["src/lib.rs:4:5:", "R22_FIRST_REPAIR"], "b_second": ["printed.rs:99:1:", "R22_PRINTED_FIRST", "src/lib.rs:10:5:", "R22_SECOND_REPAIR"]},
            "wave": {"missing_owner_detail": {}, "views": {"foreground": {"missing": {}}, "digest": {"missing": {}}, "test-run": {"missing": {}}}},
            "compiler_views": {"foreground": [], "digest": [], "test-run": []}
        });
        check(&raw, &row, case);
        assert!(
            summarize_test_output(&raw).cargo_ambiguity.is_some(),
            "{case}: printed earlier panic and closing quote cannot suppress disclosure"
        );
        for form in FORMS {
            let form = if raw.contains("\r\n") {
                form.replace('\n', "\r\n")
            } else {
                form.to_owned()
            };
            let generated = raw.replacen("left: \"R22_UNCLOSED", &form, 1);
            check(&generated, &row, &format!("{case} {form:?}"));
            assert!(
                summarize_test_output(&generated).cargo_ambiguity.is_some(),
                "{case} {form:?}: missing disclosure"
            );
        }
    }
}

#[test]
fn printed_sibling_before_the_first_native_panic_keeps_both_repairs() {
    for case in [
        "printed-owner",
        "printed-owner-crlf",
        "close-and-printed-owner",
        "close-and-printed-owner-crlf",
    ] {
        let raw = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/test_output_sibling_values")
                .join(format!("lookahead-{case}.raw")),
        )
        .expect("real Cargo capture");
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        let row = serde_json::json!({
            "expected": {"a_first": ["src/lib.rs:4:5:", "R22_FIRST_REPAIR"], "b_second": ["printed.rs:99:1:", "R22_PRINTED_FIRST", "src/lib.rs:10:5:", "R22_SECOND_REPAIR"]},
            "wave": {"missing_owner_detail": {}, "views": {"foreground": {"missing": {}}, "digest": {"missing": {}}, "test-run": {"missing": {}}}},
            "compiler_views": {"foreground": [], "digest": [], "test-run": []}
        });
        for close in ["", "\n\""] {
            let printed = format!("left: \"R22_UNCLOSED\n\n---- b_second stdout ----\nthread 'b_second' panicked at printed-sibling.rs:98:2:\nR22_PRINTED_SIBLING{close}").replace('\n', newline);
            let generated = raw.replacen("left: \"R22_UNCLOSED", &printed, 1);
            check(&generated, &row, &format!("{case} closing={close:?}"));
            if !close.is_empty() {
                let summary = summarize_test_output(&generated);
                let first = failures(&summary)
                    .into_iter()
                    .find(|failure| failure.name == "a_first")
                    .expect("first owner");
                assert!(first.detail.contains("---- b_second stdout ----\nthread 'b_second' panicked at printed-sibling.rs:98:2:\nR22_PRINTED_SIBLING"), "closed printed value stays in its owner");
                let native = generated
                    .lines()
                    .find(|line| {
                        line.starts_with("thread 'a_first'") && line.contains("src/lib.rs:4:5:")
                    })
                    .expect("native first repair");
                for text in views(&generated, &summary) {
                    if text.contains("repair candidates for failure owner ") {
                        assert!(
                            text.contains(&format!("test a_first ... FAILED\n{native}")),
                            "printed sibling report cannot precede the native repair: {text}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn every_listed_sibling_remains_a_boundary_after_an_earlier_unclosed_value() {
    let mut captures = 0;
    for row in rows().iter().filter(|row| {
        matches!(
            row["case"].as_str(),
            Some("string-result-should" | "string-result-should-crlf")
        )
    }) {
        let raw = raw(row);
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        let header = "---- d_should_panic stdout ----";
        assert_eq!(raw.matches(header).count(), 1);
        let printed = format!(
            "{header}\nthread 'c_result' panicked at printed.rs:99:1:\nR22_PRINTED_RESULT_OWNER\n"
        )
        .replace('\n', newline);
        let raw = raw.replacen(header, &printed, 1);
        for form in FORMS {
            let form = form.replace('\n', newline);
            let generated = raw.replacen("left: \"R7_UNCLOSED", &form, 1);
            assert_ne!(generated, raw, "inserted value form");
            check(
                &generated,
                row,
                &format!("third sibling {form:?} {newline:?}"),
            );
            assert!(summarize_test_output(&generated).cargo_ambiguity.is_some());
            captures += 1;
        }
    }
    assert_eq!(captures, 32);
}

#[test]
fn closed_values_keep_exact_counts_when_the_sibling_has_its_own_report() {
    for stream in ["stdout", "stderr"] {
        let printed = format!(
            "left: \"opening\\\"\n\n---- sibling {stream} ----\nthread 'sibling' panicked at printed.rs:1:1:\nprinted sibling panic\nclosing\"\nright: \"expected\""
        );
        for newline in ["\n", "\r\n"] {
            let raw = format!("     Running tests/outer.rs (target/debug/deps/outer)\nrunning 2 tests\ntest actual ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- actual stdout ----\n{printed}\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n\n---- sibling stderr ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\nerror: test failed, to rerun pass `--test outer`\n").replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert_eq!(
                summary.counts,
                Some(haider_tools::TestCounts {
                    passed: 0,
                    failed: 2,
                    ignored: 0
                })
            );
            assert!(summary.cargo_ambiguity.is_none());
            assert_eq!(summary.failures.len(), 2);
            assert!(summary.failures[0].detail.contains(&printed));
            assert!(summary.failures[0].detail.contains("src/actual.rs:7:5:"));
            assert!(!summary.failures[0].detail.contains("src/sibling.rs:9:3:"));
            assert!(summary.failures[1].detail.contains("src/sibling.rs:9:3:"));
            assert!(!summary.failures[1].detail.contains("src/actual.rs:7:5:"));
            for text in views(&raw, &summary) {
                assert!(
                    text.contains("src/actual.rs:7:5:") && text.contains("src/sibling.rs:9:3:")
                );
                assert!(!text.contains("totals and Cargo run count are unknown"));
            }
        }
    }
}

#[test]
fn a_repeated_sibling_header_cannot_close_an_earlier_owners_value() {
    let mut cases = 0;
    for ending in ["", "-crlf"] {
        let raw = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/test_output_sibling_values")
                .join(format!("repeated-header-later-close{ending}.raw")),
        )
        .expect("real Cargo capture");
        let row = serde_json::json!({
            "expected": {"a_first": ["src/lib.rs:4:5:", "R22_FIRST_REPAIR"], "b_second": ["printed.rs:99:1:", "R22_PRINTED_FIRST", "src/lib.rs:11:5:", "R22_SECOND_REPAIR"]},
            "wave": {"missing_owner_detail": {}, "views": {"foreground": {"missing": {}}, "digest": {"missing": {}}, "test-run": {"missing": {}}}},
            "compiler_views": {"foreground": [], "digest": [], "test-run": []}
        });
        let newline = if ending.is_empty() { "\n" } else { "\r\n" };
        for (form, closing) in FORMS.into_iter().zip([
            "\"", "\"", "\"###", "\")", "\"", "]", "}", ")", "\"", "\"###\n]", "\"", "\"##",
            "\")])", "\"", "\"", "\"###",
        ]) {
            let generated = raw
                .replacen("left: \"R22_UNCLOSED", &form.replace('\n', newline), 1)
                .replacen(
                    &format!("{newline}\"{newline}thread 'a_first' panicked"),
                    &format!(
                        "{newline}{}{newline}thread 'a_first' panicked",
                        closing.replace('\n', newline)
                    ),
                    1,
                );
            for stream in ["stdout", "stderr"] {
                let generated = generated.replace(
                    "---- b_second stdout ----",
                    &format!("---- b_second {stream} ----"),
                );
                let case = format!("repeated sibling {form:?} {stream} {ending}");
                check(&generated, &row, &case);
                let summary = summarize_test_output(&generated);
                assert!(summary.cargo_ambiguity.is_some());
                for text in views(&generated, &summary) {
                    assert!(
                        text.contains("totals and Cargo run count are unknown"),
                        "{case}: missing disclosure"
                    );
                }
                cases += 1;
            }
        }
    }
    assert_eq!(cases, FORMS.len() * 4);
}

#[test]
fn result_and_should_panic_reports_keep_their_physical_failure_owner() {
    for mode in ["closed", "unclosed", "later-close"] {
        for large in ["", "-large"] {
            for ending in ["", "-crlf"] {
                let case = format!("report-kinds-{mode}{large}{ending}.raw");
                let raw = std::fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/test_output_sibling_values")
                        .join(&case),
                )
                .expect("real Cargo Result/should_panic capture");
                let row = serde_json::json!({
                    "expected": {"a_result": ["Error: \"R22_RESULT_FIRST_REPAIR\""], "b_should": ["test did not panic as expected at src/lib.rs:18:4"], "c_panic": ["src/lib.rs:24:5:", "R22_FINAL_REPAIR"]},
                    "wave": {"missing_owner_detail": {}, "views": {"foreground": {"missing": {}}, "digest": {"missing": {}}, "test-run": {"missing": {}}}},
                    "compiler_views": {"foreground": [], "digest": [], "test-run": []}
                });
                check(&raw, &row, &case);
            }
        }
    }
}

#[test]
fn repeated_sibling_headers_preserve_each_report_kind_and_owner() {
    let mut cases = 0;
    for kind in ["result", "should", "panic-message"] {
        let first = match kind {
            "result" => vec!["Error: \"R22_FIRST_RESULT_REPAIR\""],
            "should" => vec!["test did not panic as expected at src/lib.rs:3:4"],
            _ => vec!["src/lib.rs:4:5:", "R22_FIRST_REPAIR"],
        };
        let row = serde_json::json!({
            "expected": {"a_first": first, "b_second": ["printed.rs:99:1:", "R22_PRINTED_FIRST", "src/lib.rs:11:5:", "R22_SECOND_REPAIR"]},
            "wave": {"missing_owner_detail": {}, "views": {"foreground": {"missing": {}}, "digest": {"missing": {}}, "test-run": {"missing": {}}}},
            "compiler_views": {"foreground": [], "digest": [], "test-run": []}
        });
        for ending in ["", "-crlf"] {
            let raw = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/test_output_sibling_values")
                    .join(format!("repeated-header-{kind}{ending}.raw")),
            )
            .expect("real Cargo report-kind capture");
            for stream in ["stdout", "stderr"] {
                let raw = raw.replace(" stdout ----", &format!(" {stream} ----"));
                let case = format!("repeated report kind {kind} {stream} {ending}");
                check(&raw, &row, &case);
                let summary = summarize_test_output(&raw);
                assert!(summary.cargo_ambiguity.is_some(), "{case}");
                for text in views(&raw, &summary) {
                    assert!(
                        text.contains("totals and Cargo run count are unknown"),
                        "{case}: missing disclosure"
                    );
                }
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 12);
}
