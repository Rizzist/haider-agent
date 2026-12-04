use super::source_counts;
use haider_tools::{OutputAdapter, reduce_command_output, task_completion_digest_for_command};

use source_counts::samples;

fn check(adapter: OutputAdapter, raw: &str) {
    for budget in [65536, 3072] {
        let view = reduce_command_output("process_exec", "arbitrary command", raw, false, budget);
        assert_eq!(view.adapter, adapter);
        assert!(haider_tools::provider_request_text_projection_bytes(&view.text) <= budget);
        source_counts::assert_source_segments(raw, &view.text, &view.source);
    }
    let (digest, _) =
        task_completion_digest_for_command("arbitrary command", raw.as_bytes(), false)
            .expect("digest");
    let with_segments = haider_tools::task_completion_digest_with_segments(
        "arbitrary command",
        raw.as_bytes(),
        false,
        None,
    )
    .expect("digest segments")
    .0;
    assert_eq!(digest, with_segments.text);
    source_counts::assert_source_segments(raw, &digest, &with_segments.source);
    let summary = haider_tools::summarize_test_output(raw);
    let typed = haider_tools::render_test_run_output(
        &summary,
        raw,
        &haider_tools::TestRunRenderContext {
            call_id: "source-counts",
            exit_code: Some(0),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    assert!(
        haider_tools::provider_request_text_projection_bytes(&typed)
            <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
    );
    let with_segments = haider_tools::render_test_run_output_with_segments(
        &summary,
        raw,
        &haider_tools::TestRunRenderContext {
            call_id: "source-counts",
            exit_code: Some(0),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
        haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES,
    );
    assert_eq!(typed, with_segments.text);
    source_counts::assert_source_segments(raw, &typed, &with_segments.source);
}

#[test]
fn final_caps_preserve_exact_source_counts() {
    for (adapter, raw) in samples() {
        check(adapter, &raw);
    }
}

#[test]
#[ignore = "heavy: every adapter and source terminator through both output caps and completion digests"]
fn final_caps_preserve_exact_source_counts_heavy() {
    for (adapter, raw) in samples() {
        for input in [
            raw.clone(),
            raw.replace('\n', "\r\n"),
            raw.trim_end_matches('\n').to_owned(),
        ] {
            check(adapter, &input);
        }
    }
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/output_corpus");
    for entry in std::fs::read_dir(root).expect("corpus") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|s| s.to_str()) == Some("log") {
            let raw = std::fs::read_to_string(path).expect("capture");
            let adapter = reduce_command_output("process_exec", "", &raw, false, 65536).adapter;
            check(adapter, &raw);
        }
    }
}

#[test]
fn completion_digest_counts_bytes_beyond_the_retention_cap() {
    let raw = (0..16000)
        .map(|i| format!("ordinary source row {i:05} with details beyond retention\n"))
        .collect::<String>();
    let mut buffer = haider_tools::TaskOutputBuffer::new(
        haider_protocol::task::TASK_OUTPUT_RETAIN_BYTES,
        haider_protocol::task::TASK_TAIL_BYTES,
    );
    for chunk in raw.as_bytes().chunks(113) {
        buffer.append(chunk);
    }
    assert!(buffer.truncated());
    assert_eq!(buffer.total_bytes() as usize, raw.len());
    assert_eq!(buffer.source_lines(), 16000);
    let (digest, _) = haider_tools::task_completion_digest_with_segments(
        "cat source",
        buffer.retained(),
        false,
        Some((raw.len(), buffer.source_lines())),
    )
    .expect("digest");
    source_counts::assert_source_segments(&raw, &digest.text, &digest.source);
}

#[test]
fn complete_short_source_needs_no_disclosure() {
    for raw in [
        "ordinary source",
        "ordinary source\n",
        "ordinary source\r\n",
        "ordinary\tsource\n",
    ] {
        let view = reduce_command_output("process_exec", "cargo test", raw, false, 65536);
        assert_eq!(view.text, raw);
        assert!(view.savings.is_none());
    }
}

#[test]
fn generated_utf8_replacements_are_not_retained_source_bytes() {
    for raw in [b"foo\xffbar".as_slice(), b"\xf0", b"foo\xf0"] {
        let (view, complete) = haider_tools::task_completion_digest(raw, false).expect("digest");
        assert!(!complete);
        let marker: serde_json::Value = serde_json::from_str(
            view.lines()
                .find(|line| line.starts_with("{\"haider_elision_v1\":"))
                .expect("marker"),
        )
        .expect("json");
        assert_eq!(marker["haider_elision_v1"]["omitted_bytes"], 1);
        assert_eq!(marker["haider_elision_v1"]["omitted_bytes_exact"], true);
    }
}

#[test]
fn assertion_excerpts_count_the_retained_prefix_and_suffix() {
    let value = "Ω🙂".repeat(8000);
    let raw = format!(
        "running 1 test\ntest owner ... FAILED\nfailures:\n---- owner stdout ----\nthread 'owner' panicked at src/value.rs:7:8:\nassertion `left == right` failed\nleft: \"{value}\"\nright: \"{value}different\"\nfailures:\n    owner\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    );
    let reduced = reduce_command_output("process_exec", "", &raw, true, 65536);
    assert!(reduced.text.contains("failure body shortened"));
    // The same assertion may also occur in Cargo context. Count original
    // source ranges once even when two presentations retain the excerpt.
    source_counts::assert_source_segments(&raw, &reduced.text, &reduced.source);
}

#[test]
fn typed_failure_tail_keeps_exact_source_counts_after_its_internal_cap() {
    let prefix = "running 1 test\ntest owner ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
    let raw = format!("{prefix}{}\n", "Ω🙂".repeat(8000));
    let summary = haider_tools::summarize_test_output(&raw);
    let view = haider_tools::render_test_run_output(
        &summary,
        &raw,
        &haider_tools::TestRunRenderContext {
            call_id: "tail-counts",
            exit_code: Some(7),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    let value_bytes =
        view.matches('Ω').count() * 'Ω'.len_utf8() + view.matches('🙂').count() * '🙂'.len_utf8();
    assert!(value_bytes > 0);
    assert!(view.contains("[... output omitted; page with task_output ...]"));
    let retained = value_bytes + prefix.len() + 1;
    let marker: serde_json::Value = serde_json::from_str(
        view.lines()
            .find(|line| line.starts_with("{\"haider_elision_v1\":"))
            .expect("marker"),
    )
    .expect("json");
    assert_eq!(
        marker["haider_elision_v1"]["omitted_bytes"],
        raw.len() - retained
    );
    assert_eq!(marker["haider_elision_v1"]["omitted_bytes_exact"], true);
}
