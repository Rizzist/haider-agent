#![allow(clippy::expect_used)]

use haider_tools::{
    TestRunRenderContext, TestRunSummary, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};
use serde_json::Value;
use std::path::Path;

const VIEWS: [&str; 3] = ["foreground", "digest", "test-run"];
const FORMS: [&str; 10] = [
    "left: \"R21_UNCLOSED",
    "right: \"R21_UNCLOSED",
    "left: r###\"R21_UNCLOSED",
    "left: Some(\"R21_UNCLOSED",
    "left: \"R21_UNCLOSED\ncontinued printed value",
    "left: [R21_UNCLOSED",
    "right: {R21_UNCLOSED",
    "left: (R21_UNCLOSED",
    "left: \"R21_UNCLOSED\\",
    "left:\n    [\n        r###\"R21_UNCLOSED",
];

fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_unclosed_values")
}

fn expectations() -> Vec<Value> {
    serde_json::from_str(include_str!(
        "fixtures/test_output_unclosed_values/expectations.json"
    ))
    .expect("recorded wave identities")
}

fn views(raw: &str) -> [String; 3] {
    let summary = summarize_test_output(raw);
    views_from_summary(raw, &summary)
}

fn views_from_summary(raw: &str, summary: &TestRunSummary) -> [String; 3] {
    [
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("digest")
            .0,
        render_test_run_output(
            summary,
            raw,
            &TestRunRenderContext {
                call_id: "unclosed-value",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
    ]
}

fn compare_views(actual: &[String; 3], expected: &Value, case: &str) -> usize {
    let mut compared = 0;
    for (view, text) in VIEWS.into_iter().zip(actual) {
        for marker in expected["views"][view]
            .as_array()
            .expect("compiler identities")
            .iter()
            .chain(
                expected["view_owners"][view]
                    .as_array()
                    .expect("failure identities"),
            )
        {
            let marker = marker.as_str().expect("identity");
            assert!(
                text.contains(marker),
                "{case} {view}: lost {marker}\n{text}"
            );
            compared += 1;
        }
    }
    compared
}

fn compare_owners(raw: &str, row: &Value, case: &str) -> TestRunSummary {
    let summary = summarize_test_output(raw);
    let mut names: Vec<_> = summary
        .failures
        .iter()
        .map(|failure| failure.name.as_str())
        .collect();
    if let Some(ambiguity) = &summary.cargo_ambiguity {
        names.extend(
            ambiguity
                .possible_failures
                .iter()
                .map(|entry| entry.failure.name.as_str()),
        );
    }
    for name in row["owners"].as_array().expect("wave owners") {
        assert!(
            names.contains(&name.as_str().expect("owner")),
            "{case}: lost owner {name}"
        );
    }
    for (name, binary) in row["binaries"].as_object().expect("binary identities") {
        let binary = binary.as_str().expect("binary banner");
        let matches = |failure: &haider_tools::TestFailure| {
            failure.name == *name && failure.detail.contains(binary)
        };
        assert!(
            summary.failures.iter().any(matches)
                || summary.cargo_ambiguity.as_ref().is_some_and(|ambiguity| {
                    ambiguity
                        .possible_failures
                        .iter()
                        .any(|entry| matches(&entry.failure))
                }),
            "{case}: lost binary for {name}: {binary}"
        );
    }
    // Repeated runs of the same identity share an ambiguity entry and its
    // alternative report ranges. A distinct later owner must stay separate.
    if row["owners"]
        .as_array()
        .expect("wave owners")
        .iter()
        .any(|name| name == "second_failure")
        && let Some(first) = summary
            .failures
            .iter()
            .find(|failure| failure.name == "actual")
    {
        assert!(
            !first.detail.contains("R6_SECOND_REPAIR") && !first.detail.contains("error[E0425]"),
            "{case}: test output extends past its corroborated tally"
        );
    }
    summary
}

#[test]
fn astra_unclosed_values_keep_compiler_and_failure_identities() {
    let rows = expectations();
    for row in &rows {
        let name = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        let summary = compare_owners(&raw, row, name);
        compare_views(&views_from_summary(&raw, &summary), row, name);
    }
    assert_eq!(rows.len(), 106);
}

#[test]
fn unclosed_values_keep_the_first_owners_location_and_repair() {
    let mut checked = 0;
    for row in expectations() {
        let name = row["raw"].as_str().expect("capture");
        if !name.starts_with("class-") || !name.contains("-tests") {
            continue;
        }
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        for (view, text) in VIEWS.into_iter().zip(views(&raw)) {
            assert!(
                text.contains("src/lib.rs:27:5:") && text.contains("R6_REAL_REPAIR"),
                "{name} {view}: first owner repair\n{text}"
            );
            checked += 1;
        }
        let summary = summarize_test_output(&raw);
        let first = summary
            .failures
            .iter()
            .find(|failure| failure.name == "actual")
            .expect("first owner");
        assert!(
            !first.detail.contains("R6_SECOND_REPAIR"),
            "{name}: later owner swallowed"
        );
    }
    assert_eq!(checked, 48);
}

#[test]
fn generated_unclosed_values_never_lose_wave_identities_in_any_view() {
    let mut cases = 0;
    let mut compared = 0;
    for row in expectations() {
        let name = row["raw"].as_str().expect("capture");
        if !(name.starts_with("class-ordinary-") || name.starts_with("class-closed-string-")) {
            continue;
        }
        // Every generated input adds an unclosed value. Its compiler and
        // failure identities must remain visible in every text view, even
        // when the original public view omitted a compiler failure.
        let mut expected = row.clone();
        for view in VIEWS {
            expected["views"][view] = row["views"]["foreground"].clone();
            expected["view_owners"][view] = row["owners"].clone();
        }
        // Read bytes directly so LF and CRLF inputs stay distinct.
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        for (owner, repair) in [
            ("actual", "R6_REAL_REPAIR"),
            ("second_failure", "R6_SECOND_REPAIR"),
        ] {
            let header = raw
                .find(&format!("---- {owner} stdout ----"))
                .expect("test section");
            let after_header = header + raw[header..].find('\n').expect("header newline") + 1;
            let panic = raw[after_header..]
                .find(&format!("thread '{owner}'"))
                .expect("real panic")
                + after_header;
            let after_message = raw[panic..].find(repair).expect("repair") + panic;
            let after_message =
                after_message + raw[after_message..].find('\n').expect("message newline") + 1;
            for (form, value) in FORMS.into_iter().enumerate() {
                for (position, offset) in
                    [after_header, panic, after_message].into_iter().enumerate()
                {
                    let insertion = format!("{}{newline}{newline}", value.replace('\n', newline));
                    let mut generated = raw.clone();
                    generated.insert_str(offset, &insertion);
                    let case = format!("{name} owner={owner} form={form} position={position}");
                    let summary = compare_owners(&generated, &row, &case);
                    compared +=
                        compare_views(&views_from_summary(&generated, &summary), &expected, &case);
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 720);
    assert!(
        compared >= 4_000,
        "every view must compare its recorded identities"
    );
}

#[test]
fn generated_differential_rejects_a_missing_comparison_on_each_view() {
    let row = serde_json::json!({
        "views": {"foreground": ["error[E0425]"], "digest": ["error[E0425]"], "test-run": ["error[E0425]"]},
        "view_owners": {"foreground": ["second_failure"], "digest": ["second_failure"], "test-run": ["second_failure"]}
    });
    for (missing, view) in VIEWS.into_iter().enumerate() {
        let actual = std::array::from_fn(|n| {
            if n == missing {
                String::new()
            } else {
                "error[E0425] second_failure".to_owned()
            }
        });
        assert!(
            std::panic::catch_unwind(|| compare_views(&actual, &row, "missing view")).is_err(),
            "missing {} comparison",
            view
        );
    }
}

#[test]
fn unclosed_values_leave_quoted_inventories_available_for_ambiguity() {
    let original =
        include_str!("fixtures/test_output_compiler_ambiguity/sibling-possible-compiler.raw");
    for value in FORMS {
        for newline in ["\n", "\r\n"] {
            let raw = original
                .replacen(
                    "---- actual stdout ----\n",
                    &format!("---- actual stdout ----\n{value}\n"),
                    1,
                )
                .replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert!(
                summary.cargo_ambiguity.is_some(),
                "unclosed value must admit the inner inventory"
            );
            for (view, text) in VIEWS.into_iter().zip(views(&raw)) {
                let (_, possible) = text
                    .split_once("possible compiler failure (")
                    .expect("uncertain compiler ownership");
                assert!(
                    possible.contains("error[E0999]")
                        && possible.contains("printed-compiler.rs:40:2"),
                    "{view}: possible compiler identity\n{text}"
                );
                assert!(
                    text.contains("src/lib.rs:13:5:") && text.contains("R20_REAL_REPAIR"),
                    "{view}: real owner repair\n{text}"
                );
            }
        }
    }
}

#[test]
fn ordinary_and_closed_values_keep_their_exact_failure_counts() {
    let mut cases = 0;
    for row in expectations() {
        let name = row["raw"].as_str().expect("capture");
        if !(name.starts_with("class-ordinary-") || name.starts_with("class-closed-string-")) {
            continue;
        }
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real control");
        let summary = summarize_test_output(&raw);
        assert!(
            summary.cargo_ambiguity.is_none(),
            "{name}: control became ambiguous"
        );
        let counts = summary.counts.expect("known control totals");
        assert_eq!(
            (counts.passed, counts.failed, counts.ignored),
            (1, 2, 0),
            "{name}"
        );
        assert_eq!(summary.failures.len(), 2, "{name}");
        cases += 1;
    }
    assert_eq!(cases, 12);
}

#[test]
fn empty_printed_values_keep_the_next_failure_owner() {
    let quoted = "src/has\"quote.rs - doctest (line 7)";
    for newline in ["\n", "\r\n"] {
        for separator in [" ", "\n", "\n    ", "\n\n"] {
            let raw = format!("     Running tests/empty.rs\nrunning 2 tests\ntest actual ... FAILED\ntest {quoted} ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n  left:{separator}\n right:{separator}\n\n---- {quoted} stdout ----\nthread 'main' panicked at src/quoted.rs:9:3:\nrepair quoted name\n\nfailures:\n    actual\n    {quoted}\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n").replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert_eq!(
                summary
                    .counts
                    .map(|counts| (counts.passed, counts.failed, counts.ignored)),
                Some((0, 2, 0)),
                "empty printed values: {separator:?} {newline:?}"
            );
            assert!(summary.cargo_ambiguity.is_none());
            assert_eq!(summary.failures.len(), 2);
            assert_eq!(summary.failures[1].name, quoted);
            assert!(!summary.failures[0].detail.contains("src/quoted.rs"));
            for (view, text) in VIEWS.into_iter().zip(views_from_summary(&raw, &summary)) {
                assert!(
                    text.contains("src/actual.rs:7:5:") && text.contains("src/quoted.rs:9:3:"),
                    "{view}: both owners' repair locations"
                );
            }
        }
    }
}
