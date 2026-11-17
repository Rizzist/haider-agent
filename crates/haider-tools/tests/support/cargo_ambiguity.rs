#![allow(clippy::expect_used)]
use haider_tools::{
    TestRunRenderContext, TestRunSummary, reduce_tool_output, render_test_run_output,
    task_completion_digest,
};

pub fn assert_ambiguous(
    raw: &str,
    summary: &TestRunSummary,
    definite: usize,
    possible: usize,
    owners: &[&str],
    repairs: &[&str],
) {
    assert_eq!(summary.counts, None);
    assert_eq!(summary.failures.len(), definite);
    let tiers = summary
        .cargo_ambiguity
        .as_ref()
        .expect("ambiguous fixture has a disclosure");
    assert_eq!(tiers.definite_failures.len(), definite);
    assert_eq!(tiers.possible_failures.len(), possible);
    let failures: Vec<_> = summary
        .failures
        .iter()
        .chain(tiers.possible_failures.iter().map(|entry| &entry.failure))
        .collect();
    for owner in owners {
        assert!(
            failures.iter().any(|failure| failure.name == *owner),
            "failure owner {owner}"
        );
    }
    for repair in repairs {
        assert!(
            failures
                .iter()
                .any(|failure| failure.detail.contains(repair)),
            "summary repair {repair}"
        );
    }
    let views = [
        render_test_run_output(
            summary,
            raw,
            &TestRunRenderContext {
                call_id: "tiered-control",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("digest")
            .0,
    ];
    for view in views {
        assert!(
            view.contains(&format!(
                "{definite} definite failures; {possible} possible failures"
            )),
            "{view}"
        );
        assert!(
            view.contains("totals and Cargo run count are unknown"),
            "{view}"
        );
        assert!(view.contains("task_output"), "{view}");
        for entry in &tiers.possible_failures {
            assert!(
                view.contains(&format!("possible failure: {}", entry.failure.name)),
                "{view}"
            );
        }
        for owner in owners {
            assert!(view.contains(owner), "{view}");
        }
        for repair in repairs {
            assert!(view.contains(repair), "repair {repair}: {view}");
        }
    }
}
