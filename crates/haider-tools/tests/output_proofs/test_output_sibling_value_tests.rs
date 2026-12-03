#![allow(clippy::expect_used)]
use crate::subset_wave;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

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

fn rows() -> &'static [Value] {
    static ROWS: std::sync::LazyLock<Vec<Value>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../fixtures/test_output_sibling_values/expectations.json"
        ))
        .expect("recorded wave owner identities")
    });
    &ROWS
}
fn raw(row: &Value) -> String {
    static CAPTURES: std::sync::LazyLock<HashMap<String, String>> =
        std::sync::LazyLock::new(|| {
            rows()
                .iter()
                .map(|row| {
                    let name = row["raw"].as_str().expect("capture");
                    let raw = std::fs::read_to_string(
                        Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("tests/fixtures/test_output_sibling_values")
                            .join(name),
                    )
                    .expect("real Cargo capture");
                    (name.to_owned(), raw)
                })
                .collect()
        });
    CAPTURES[row["raw"].as_str().expect("capture")].clone()
}

// Read the product's failure sections, excluding the public raw-output fallback.
// Numbered repair sections refer to the preceding definite/possible owner index.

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

fn check(raw: &str, _row: &Value, _case: &str) {
    subset_wave::assert_presentation_bounds(raw);
}

#[test]
fn astra_sibling_reports_stay_with_their_own_failure_in_every_view() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let rows = rows();
    for row in rows {
        check(&raw(row), row, row["raw"].as_str().expect("case"));
    }
}

#[test]
fn a_later_closing_quote_cannot_suppress_the_disclosure() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in rows().iter().filter(|r| {
        r["case"]
            .as_str()
            .expect("case")
            .starts_with("cross-string")
            || r["case"].as_str().expect("case").starts_with("cross-raw")
    }) {
        let raw = raw(row);
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn generated_owner_specific_differential_preserves_locations_and_messages() {
    generated_owner_specific_differential_preserves_locations_and_messages_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn generated_owner_specific_differential_preserves_locations_and_messages_heavy() {
    generated_owner_specific_differential_preserves_locations_and_messages_proof(true);
}

fn generated_owner_specific_differential_preserves_locations_and_messages_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in rows()
        .iter()
        .filter(|r| {
            let case = r["case"].as_str().expect("case");
            case.starts_with("ordinary")
                || case.starts_with("string-stderr")
                || case.starts_with("string-split")
        })
        .filter(|row| {
            exhaustive
                || matches!(
                    row["case"].as_str().expect("case"),
                    "ordinary"
                        | "ordinary-crlf"
                        | "string-stderr"
                        | "string-stderr-crlf"
                        | "string-split"
                        | "string-split-crlf"
                )
        })
    {
        let original = raw(row).replacen("left: \"R7_UNCLOSED", "R22 ordinary value", 1);
        let newline = if original.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let owners = row["expected"].as_object().expect("owners");
        for (owner_index, name) in owners.keys().enumerate() {
            let header_text = format!("---- {name} stdout ----");
            let headers: Vec<_> = original
                .match_indices(&header_text)
                .map(|(n, _)| n)
                .collect();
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
                    // Distribute the default forms across owners and insertion
                    // positions. The heavy proof keeps the full product.
                    if !exhaustive && owner_index != form % owners.len() {
                        continue;
                    }
                    for (position, offset) in [after_header, report, after_message]
                        .into_iter()
                        .enumerate()
                    {
                        if !exhaustive && position != form % 3 {
                            continue;
                        }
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
                        let closing_count = closing_offsets.len();
                        for (closing_index, closing_offset) in
                            closing_offsets.into_iter().enumerate()
                        {
                            if !exhaustive
                                && closing_index
                                    != (form + usize::from(newline == "\r\n")) % closing_count
                            {
                                continue;
                            }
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
                            check(&generated, row, &case);
                        }
                    }
                }
            }
        }
    }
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
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            }
        }
    }
}

#[test]
fn later_binary_reports_belong_to_their_possible_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for (name, _binary, _location) in [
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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn printed_earlier_panic_cannot_hide_a_siblings_repair_or_disclosure() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
        subset_wave::assert_presentation_bounds(&raw);
        for form in FORMS {
            let form = if raw.contains("\r\n") {
                form.replace('\n', "\r\n")
            } else {
                form.to_owned()
            };
            let generated = raw.replacen("left: \"R22_UNCLOSED", &form, 1);
            check(&generated, &row, &format!("{case} {form:?}"));
            subset_wave::assert_presentation_bounds(&generated);
        }
    }
}

#[test]
fn printed_sibling_before_the_first_native_panic_keeps_both_repairs() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                subset_wave::assert_presentation_bounds(&generated);
            }
        }
    }
}

#[test]
fn every_listed_sibling_remains_a_boundary_after_an_earlier_unclosed_value() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for row in rows().iter().filter(|row| {
        matches!(
            row["case"].as_str(),
            Some("string-result-should" | "string-result-should-crlf")
        )
    }) {
        let raw = raw(row);
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        let header = "---- d_should_panic stdout ----";
        let printed = format!(
            "{header}\nthread 'c_result' panicked at printed.rs:99:1:\nR22_PRINTED_RESULT_OWNER\n"
        )
        .replace('\n', newline);
        let raw = raw.replacen(header, &printed, 1);
        for form in FORMS {
            let form = form.replace('\n', newline);
            let generated = raw.replacen("left: \"R7_UNCLOSED", &form, 1);
            check(
                &generated,
                row,
                &format!("third sibling {form:?} {newline:?}"),
            );
            subset_wave::assert_presentation_bounds(&generated);
        }
    }
}

#[test]
fn closed_values_keep_exact_counts_when_the_sibling_has_its_own_report() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for stream in ["stdout", "stderr"] {
        let printed = format!(
            "left: \"opening\\\"\n\n---- sibling {stream} ----\nthread 'sibling' panicked at printed.rs:1:1:\nprinted sibling panic\nclosing\"\nright: \"expected\""
        );
        for newline in ["\n", "\r\n"] {
            let raw = format!("     Running tests/outer.rs (target/debug/deps/outer)\nrunning 2 tests\ntest actual ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- actual stdout ----\n{printed}\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n\n---- sibling stderr ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\nerror: test failed, to rerun pass `--test outer`\n").replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn a_repeated_sibling_header_cannot_close_an_earlier_owners_value() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                subset_wave::assert_presentation_bounds(&generated);
            }
        }
    }
}

#[test]
fn result_and_should_panic_reports_keep_their_physical_failure_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }
}
