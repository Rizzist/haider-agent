#![allow(clippy::expect_used)]
use crate::subset_wave;
use serde_json::Value;
use std::path::Path;

fn captures(root: &Path) -> Vec<Value> {
    let mut rows: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/test_output_libtest_sections/wave-facts.json"
    ))
    .expect("facts");
    rows.sort_by_cached_key(|row| {
        root.join(row["raw"].as_str().expect("capture"))
            .metadata()
            .expect("capture metadata")
            .len()
    });
    rows
}

#[test]
fn passing_test_output_never_creates_a_failure_owner() {
    passing_test_output_never_creates_a_failure_owner_proof(false);
}
#[test]
#[ignore = "heavy: every native corpus capture through every view"]
fn passing_test_output_never_creates_a_failure_owner_heavy() {
    passing_test_output_never_creates_a_failure_owner_proof(true);
}
fn passing_test_output_never_creates_a_failure_owner_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_libtest_sections");
    let rows = subset_wave::sample_rows(captures(&root), &root, exhaustive);
    for row in rows {
        let case = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(root.join(case)).expect("byte-preserved capture");
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn mixed_reports_keep_the_wave_failure_owner_in_every_view() {
    mixed_reports_keep_the_wave_failure_owner_in_every_view_proof(false);
}
#[test]
#[ignore = "heavy: every native corpus capture through every view"]
fn mixed_reports_keep_the_wave_failure_owner_in_every_view_heavy() {
    mixed_reports_keep_the_wave_failure_owner_in_every_view_proof(true);
}
fn mixed_reports_keep_the_wave_failure_owner_in_every_view_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_libtest_sections");
    let rows = subset_wave::sample_rows(captures(&root), &root, exhaustive);
    for row in rows {
        let case = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(root.join(case)).expect("capture");
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn serialized_summaries_rebuild_bounded_public_reports() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let template = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_output_libtest_sections/class/class-041.raw"),
    )
    .expect("capture");
    let mut combined = String::new();
    for run in 0..5 {
        let mut raw = template.clone();
        for name in ["a", "aa_result", "aaa_should", "aaaa_last"] {
            for (prefix, suffix) in [
                ("test ", " "),
                ("---- ", " stdout ----"),
                ("thread '", "'"),
                ("    ", "\n"),
            ] {
                raw = raw.replace(
                    &format!("{prefix}{name}{suffix}"),
                    &format!("{prefix}{name}_{run}{suffix}"),
                );
            }
        }
        combined.push_str(&raw);
    }
    for newline in ["\n", "\r\n"] {
        let raw = combined.replace('\n', newline);
        let summary = subset_wave::assert_presentation_bounds(&raw);
        let encoded = serde_json::to_string(&summary).expect("serialized summary");
        let decoded: haider_tools::TestRunSummary =
            serde_json::from_str(&encoded).expect("round trip");
        assert_eq!(summary, decoded);
        assert_eq!(
            subset_wave::public_view(&raw, &summary),
            subset_wave::public_view(&raw, &decoded)
        );
    }
}

#[test]
fn long_result_output_keeps_the_public_report_and_failure_name_cap() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let mut raw = String::from("running 51 tests\n");
    for n in 0..51 {
        raw.push_str(&format!("test owner_{n:02} ... FAILED\n"));
    }
    raw.push_str("\nfailures:\n");
    for n in 0..51 {
        raw.push_str(&format!("\n---- owner_{n:02} stdout ----\n"));
        if n == 0 {
            raw.push_str(&"ordinary printed output with padding padding\n".repeat(600));
        }
        raw.push_str(&format!("Error: REPAIR_{n:02}\n"));
    }
    raw.push_str("\nfailures:\n");
    for n in 0..51 {
        raw.push_str(&format!("    owner_{n:02}\n"));
    }
    raw.push_str("\ntest result: FAILED. 0 passed; 51 failed; 0 ignored;\nerror: test failed, to rerun pass `--lib`\n");
    let colored = raw
        .replace(" ... FAILED", " ... \u{1b}[31mFAILED\u{1b}[0m")
        .replace(
            "test result: FAILED.",
            "test result: \u{1b}[31mFAILED\u{1b}[0m.",
        );
    for raw in [raw, colored] {
        let summary = subset_wave::assert_presentation_bounds(&raw);
        let view = subset_wave::public_view(&raw, &summary);
        assert!(haider_tools::provider_request_text_projection_bytes(&view) <= 12 * 1024);
        assert!(view.contains("REPAIR_00"));
        assert!(!view.contains("owner_50"));
        assert!(view.contains("1 more failing tests"));
        assert!(view.contains("task_output"));
    }
}

#[test]
fn passing_test_values_do_not_make_failure_reports_ambiguous() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for text in [
        "left: \"passing output",
        "left: Some([r##\"passing output",
        "Error: passing Result output",
        "thread 'passing' panicked at src/passing.rs:1:2:\nexpected successful panic",
        "failures:\n\n---- passing stdout ----\nprinted passing header",
        "failures:\n\n---- passing stderr ----\nprinted passing header",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n---- passing stdout ----\nprinted summary",
        "failures:\n    passing\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n---- passing stdout ----\nprinted inventory",
    ] {
        for stream in ["stdout", "stderr"] {
            for newline in ["\n", "\r\n"] {
                for failed in [false, true] {
                    for quiet in [false, true] {
                        let passing_status = if quiet { "." } else { "test passing ... ok" };
                        let failing_status = if failed {
                            if quiet {
                                "failing --- FAILED\n"
                            } else {
                                "test failing ... FAILED\n"
                            }
                        } else {
                            ""
                        };
                        let failure = if failed {
                            "\nfailures:\n\n---- failing stdout ----\nthread 'failing' panicked at src/failing.rs:2:3:\nREAL_FAILURE_REPORT\n\nfailures:\n    failing\n"
                        } else {
                            ""
                        };
                        let raw = format!("running {} tests\n{passing_status}\n{failing_status}\nsuccesses:\n\n---- passing {stream} ----\n{text}\n\nsuccesses:\n    passing\n{failure}\ntest result: {}. 1 passed; {} failed; 0 ignored;\n", 1 + usize::from(failed), if failed { "FAILED" } else { "ok" }, usize::from(failed)).replace('\n', newline);
                        subset_wave::assert_presentation_bounds(&raw);
                        if failed && quiet {
                            let inventory = format!("failures:{newline}    failing");
                            let partial = raw.rsplit_once(&inventory).expect("final inventory").0;
                            subset_wave::assert_presentation_bounds(partial);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn truncated_mixed_reports_keep_the_final_empty_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_output_libtest_sections/class/class-002.raw"),
    )
    .expect("capture");
    let header = "---- aaaa_last stdout ----";
    let end = raw.find(header).expect("final native header") + header.len();
    for newline in ["\n", "\r\n"] {
        let partial = raw[..end].replace('\n', newline);
        subset_wave::assert_presentation_bounds(&partial);
    }
}
