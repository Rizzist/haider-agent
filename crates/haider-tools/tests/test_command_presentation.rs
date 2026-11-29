#![allow(clippy::expect_used)]
use haider_tools::{
    OutputAdapter, REDUCED_TOOL_OUTPUT_MAX_BYTES, provider_request_text_projection_bytes,
    reduce_command_output, reduce_tool_output,
};
fn diagnostics() -> String {
    (0..40)
        .map(|n| {
            format!(
                "error[E0308]: example_{n}\n  --> src/lib.rs:{n}:59\nwarning: example_warning_{n}\n"
            )
        })
        .collect()
}

#[test]
fn explicit_test_route_retains_medium_output_without_framing() {
    let raw = diagnostics();
    let view = reduce_tool_output("test_run", &raw, true);
    assert_eq!(view.text, raw, "fitting test output stays byte-identical");
    assert_eq!(view.adapter, OutputAdapter::Test);
    for line in raw.lines() {
        assert!(view.text.contains(line), "lost {line}");
    }
    assert!(!view.text.lines().any(|line| line.starts_with("rust:")));
}

#[test]
fn script_test_framing_adds_test_presentation() {
    let raw = "test result: ok. 1 passed; 0 failed; 0 ignored;";
    assert_eq!(
        reduce_command_output(
            "process_exec",
            "./tests.sh",
            raw,
            false,
            REDUCED_TOOL_OUTPUT_MAX_BYTES
        )
        .adapter,
        OutputAdapter::Test
    );
}

#[test]
fn public_test_output_keeps_fitting_unframed_diagnostics() {
    let raw = diagnostics();
    let view = haider_tools::render_test_run_output(
        &haider_tools::summarize_test_output(&raw),
        &raw,
        &haider_tools::TestRunRenderContext {
            call_id: "unframed",
            exit_code: Some(9),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    for line in raw.lines() {
        assert!(view.contains(line), "lost {line}");
    }
    assert!(
        provider_request_text_projection_bytes(&view)
            <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
    );
    let raw = raw.repeat(100);
    let view = haider_tools::render_test_run_output(
        &haider_tools::summarize_test_output(&raw),
        &raw,
        &haider_tools::TestRunRenderContext {
            call_id: "unframed-large",
            exit_code: Some(9),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    assert!(
        provider_request_text_projection_bytes(&view)
            <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
    );
    let disclosure = view
        .lines()
        .find(|line| line.contains("more Cargo output lines omitted"))
        .expect("omitted lines");
    let omitted: usize = disclosure
        .split_whitespace()
        .next()
        .expect("number")
        .parse()
        .expect("count");
    let shown = view
        .lines()
        .filter(|line| raw.lines().any(|source| source == *line))
        .count();
    assert_eq!(shown + omitted, raw.lines().count());
    assert!(view.contains("task_output"));
}
