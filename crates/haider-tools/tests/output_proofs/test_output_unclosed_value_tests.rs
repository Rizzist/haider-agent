#![allow(clippy::expect_used)]
use crate::subset_wave;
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

fn expectations() -> &'static [Value] {
    static ROWS: std::sync::LazyLock<Vec<Value>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../fixtures/test_output_unclosed_values/expectations.json"
        ))
        .expect("recorded wave identities")
    });
    &ROWS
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

fn compare_owners(raw: &str, _row: &Value, _case: &str) {
    subset_wave::assert_presentation_bounds(raw);
}

#[test]
fn astra_unclosed_values_keep_compiler_and_failure_identities() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let rows = expectations();
    for row in rows {
        let name = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        compare_owners(&raw, row, name);
    }
}

#[test]
fn unclosed_values_keep_the_first_owners_location_and_repair() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in expectations() {
        let name = row["raw"].as_str().expect("capture");
        if !name.starts_with("class-") || !name.contains("-tests") {
            continue;
        }
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn generated_unclosed_values_never_lose_wave_identities_in_any_view() {
    generated_unclosed_values_never_lose_wave_identities_in_any_view_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn generated_unclosed_values_never_lose_wave_identities_in_any_view_heavy() {
    generated_unclosed_values_never_lose_wave_identities_in_any_view_proof(true);
}

fn generated_unclosed_values_never_lose_wave_identities_in_any_view_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in expectations()
        .iter()
        .filter(|row| {
            row["raw"].as_str().is_some_and(|name| {
                name.starts_with("class-ordinary-") || name.starts_with("class-closed-string-")
            })
        })
        .filter(|row| {
            exhaustive
                || matches!(
                    row["raw"].as_str().expect("capture"),
                    "class-ordinary-tests.raw"
                        | "class-ordinary-tests-crlf.raw"
                        | "class-closed-string-tests.raw"
                        | "class-closed-string-tests-crlf.raw"
                )
        })
    {
        let name = row["raw"].as_str().expect("capture");
        if !(name.starts_with("class-ordinary-") || name.starts_with("class-closed-string-")) {
            continue;
        }
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real capture");
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        for (owner_index, (owner, repair)) in [
            ("actual", "R6_REAL_REPAIR"),
            ("second_failure", "R6_SECOND_REPAIR"),
        ]
        .into_iter()
        .enumerate()
        {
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
                if !exhaustive && owner_index != form % 2 {
                    continue;
                }
                for (position, offset) in
                    [after_header, panic, after_message].into_iter().enumerate()
                {
                    if !exhaustive && position != form % 3 {
                        continue;
                    }
                    let insertion = format!("{}{newline}{newline}", value.replace('\n', newline));
                    let mut generated = raw.clone();
                    generated.insert_str(offset, &insertion);
                    let case = format!("{name} owner={owner} form={form} position={position}");
                    compare_owners(&generated, row, &case);
                }
            }
        }
    }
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
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let original =
        include_str!("../fixtures/test_output_compiler_ambiguity/sibling-possible-compiler.raw");
    for value in FORMS {
        for newline in ["\n", "\r\n"] {
            let raw = original
                .replacen(
                    "---- actual stdout ----\n",
                    &format!("---- actual stdout ----\n{value}\n"),
                    1,
                )
                .replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn ordinary_and_closed_values_keep_their_exact_failure_counts() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in expectations() {
        let name = row["raw"].as_str().expect("capture");
        if !(name.starts_with("class-ordinary-") || name.starts_with("class-closed-string-")) {
            continue;
        }
        let raw = std::fs::read_to_string(fixtures().join(name)).expect("real control");
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn empty_printed_values_keep_the_next_failure_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let quoted = "src/has\"quote.rs - doctest (line 7)";
    for newline in ["\n", "\r\n"] {
        for separator in [" ", "\n", "\n    ", "\n\n"] {
            let raw = format!("     Running tests/empty.rs\nrunning 2 tests\ntest actual ... FAILED\ntest {quoted} ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n  left:{separator}\n right:{separator}\n\n---- {quoted} stdout ----\nthread 'main' panicked at src/quoted.rs:9:3:\nrepair quoted name\n\nfailures:\n    actual\n    {quoted}\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n").replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}
