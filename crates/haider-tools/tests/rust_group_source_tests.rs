#![allow(clippy::expect_used)]
use haider_tools::{
    OutputAdapter, OutputSegment, OutputSource, RenderedOutput, TestRunRenderContext,
    TestRunSummary, reduce_command_output, render_test_run_output_with_segments,
    summarize_test_output, task_completion_digest_with_segments,
};
#[allow(dead_code)]
#[path = "../src/output_source_test_support.rs"]
mod source_counts;
#[path = "support/subset_wave.rs"]
mod subset_wave;
use subset_wave::wave_output_route;

#[test]
fn unfinished_tests_keep_wave_presentation_for_printed_compiler_examples() {
    let raw = include_str!("fixtures/rust_literal_namespace/message-human.raw");
    let compiler = reduce_command_output("process_exec", "arbitrary command", raw, true, 65536);
    assert!(compiler.text.contains("same cause: 2 diagnostics"));
    for banner in [
        "running 1 test",
        "     Running unittests src/lib.rs (target/debug/deps/example)",
        "  Running unittests src/lib.rs (target/debug/deps/example)",
        "Starting 1 test across 1 binary",
    ] {
        let input = format!("{banner}\n{raw}");
        subset_wave::assert_wave(&input);
        let view = reduce_command_output("process_exec", "cargo check", &input, true, 65536);
        assert_eq!(
            view.adapter,
            wave_output_route::output_adapter("process_exec", &input)
        );
        assert!(!view.text.starts_with("rust:"));
        assert!(view.text.contains(raw.trim_end()));
        source_counts::assert_source_segments(&input, &view.text, &view.source);
    }
}

#[test]
fn grouped_output_counts_only_retained_original_source_ranges() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_wave_captures/manifest.json"))
            .expect("capture manifest");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut inputs = 0;
    let mut grouped = 0;
    for row in manifest["captures"].as_array().expect("captures") {
        let path = row["raw"].as_str().expect("capture path");
        if !path.starts_with("subset_wave_captures/diagnostic-grouping/") {
            continue;
        }
        let raw = std::fs::read_to_string(root.join(path)).expect("capture");
        inputs += 1;
        for budget in [65536, 3072] {
            let view = haider_tools::reduce_command_output(
                "process_exec",
                "arbitrary shell command",
                &raw,
                true,
                budget,
            );
            grouped += usize::from(view.text.contains("same cause:"));
            source_counts::assert_source_segments(&raw, &view.text, &view.source);
        }
        let (view, _) = haider_tools::task_completion_digest_with_segments(
            "arbitrary shell command",
            raw.as_bytes(),
            true,
            None,
        )
        .expect("completion");
        source_counts::assert_source_segments(&raw, &view.text, &view.source);
    }
    assert!(inputs >= 263);
    assert!(grouped > 0);
    println!(
        "grouped source counts: {inputs} captures, {} views, {grouped} grouped views",
        inputs * 3
    );
}
