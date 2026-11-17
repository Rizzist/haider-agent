#![allow(clippy::expect_used)]
use haider_tools::{
    TestRunRenderContext, reduce_tool_output, render_test_run_output, summarize_test_output,
    task_completion_digest,
};

fn presentations(raw: &str) -> [String; 3] {
    let summary = summarize_test_output(raw);
    [
        render_test_run_output(
            &summary,
            raw,
            &TestRunRenderContext {
                call_id: "ambiguity-regression",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("background")
            .0,
    ]
}

#[test]
fn printed_run_has_one_definite_identity_and_discloses_unknown_totals() {
    for raw in [
        include_str!("fixtures/test_output_ambiguity/printed-two-blank-finished.raw"),
        include_str!("fixtures/test_output_ambiguity/own-start.raw"),
        include_str!("fixtures/test_output_ambiguity/own-middle.raw"),
        include_str!("fixtures/test_output_ambiguity/own-end.raw"),
        include_str!("fixtures/test_output_ambiguity/own-stderr-start.raw"),
    ] {
        let summary = summarize_test_output(raw);
        assert_eq!(summary.counts, None, "two consistent Cargo framings");
        assert_eq!(
            summary.failures.len(),
            1,
            "same identity has an occurrence count"
        );
        for view in presentations(raw) {
            assert!(view.contains("1 definite failures; 0 possible failures"));
            assert!(view.contains("actual (2 occurrences)"));
            assert!(view.contains("totals and Cargo run count are unknown"));
            assert!(view.contains("task_output"));
        }
    }
}

#[test]
fn printed_binary_is_possible_in_every_presentation() {
    let raw = include_str!("fixtures/test_output_ambiguity/class-different-binary.raw");
    let summary = summarize_test_output(raw);
    assert_eq!(
        summary.failures.len(),
        1,
        "printed binary is not a definite owner"
    );
    for view in presentations(raw) {
        assert!(view.contains("1 definite failures; 1 possible failures"));
        assert!(view.contains("possible failure: actual"));
        assert!(view.contains("example-0123456789abcdef"));
    }
}

#[test]
fn competing_panic_reports_keep_real_repair_and_first_and_last_candidates() {
    for raw in [
        include_str!("fixtures/test_output_ambiguity/class-large-message-panics.raw"),
        include_str!("fixtures/test_output_ambiguity/final-numeric-panic.raw"),
        include_str!("fixtures/test_output_ambiguity/final-stderr-prefix.raw"),
    ] {
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            for view in presentations(&raw) {
                assert!(view.contains("2080 panic-report candidates"));
                assert!(view.contains("printed-before.rs:0:5:"));
                assert!(view.contains("src/lib.rs:10:9:"));
                assert!(view.contains("REAL_REPAIR_MARKER"));
                assert!(view.contains("printed-after.rs:1999:5:"));
                assert!(view.contains("task_output"));
            }
        }
    }
    let nested = include_str!("fixtures/test_output_ambiguity/own-nested.raw");
    for view in presentations(nested) {
        assert!(view.contains("2080 panic-report candidates"));
        assert!(view.contains("REAL_REPAIR_MARKER"));
        assert!(view.contains("printed-before.rs:0:5:"));
        assert!(view.contains("printed-after.rs:1999:5:"));
    }
    let unidentifiable = include_str!("fixtures/test_output_ambiguity/own-unidentifiable.raw");
    for view in presentations(unidentifiable) {
        assert!(view.contains("2080 panic-report candidates"));
        assert!(view.contains("totals and Cargo run count are unknown"));
        assert!(view.contains("printed-before.rs:0:5:"));
        assert!(view.contains("printed-after.rs:1999:5:"));
        assert!(view.contains("task_output"));
    }
    for raw in [
        include_str!("fixtures/test_output_ambiguity/own-doctest.raw"),
        include_str!("fixtures/test_output_ambiguity/own-doctest-quiet.raw"),
        include_str!("fixtures/test_output_ambiguity/own-between-real-runs.raw"),
    ] {
        assert_eq!(summarize_test_output(raw).counts, None);
        for view in presentations(raw) {
            assert!(view.contains("REAL_REPAIR_MARKER"));
            assert!(view.contains("totals and Cargo run count are unknown"));
            assert!(view.contains("task_output"));
        }
    }
}
