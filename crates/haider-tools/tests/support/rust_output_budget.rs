#![allow(clippy::expect_used)]

use haider_tools::{
    REDUCED_TOOL_OUTPUT_MAX_BYTES, provider_request_text_projection_bytes, reduce_tool_output,
    summarize_test_output, task_completion_digest,
};
use std::{path::Path, time::Duration};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_budget")
            .join(name),
    )
    .expect("Opus regression fixture")
}

fn assert_caps(raw: &str) -> String {
    let reduced = reduce_tool_output("process_exec", raw, true);
    let (digest, complete) =
        task_completion_digest(raw.as_bytes(), true).expect("background digest");
    assert!(
        reduced.text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES,
        "foreground: {}",
        reduced.text.len()
    );
    assert!(
        provider_request_text_projection_bytes(&reduced.text) <= REDUCED_TOOL_OUTPUT_MAX_BYTES,
        "escaped foreground"
    );
    assert!(
        digest.len() <= haider_protocol::task::TASK_TAIL_BYTES,
        "background: {}",
        digest.len()
    );
    assert!(!complete);
    for text in [&reduced.text, &digest] {
        let line = text
            .lines()
            .find(|line| line.ends_with(" more omitted; page with task_output"))
            .expect("exact omission line");
        let count: usize = line
            .split_whitespace()
            .next()
            .expect("count")
            .parse()
            .expect("exact integer");
        assert!(count > 0);
        assert!(text.contains("list_tools({\"filter\":\"task_output\"}) first"));
    }
    reduced.text
}

#[test]
fn hard_caps_on_eight_thousand_errors_five_thousand_failures_and_snapshot_values() {
    for name in [
        "n3-many-errors-8000.log",
        "n2-many-fail-two-binaries.log",
        "n11-many-snapshot-asserts.log",
    ] {
        let raw = fixture(name);
        let view = assert_caps(&raw);
        assert_eq!(view, reduce_tool_output("process_exec", &raw, true).text);
    }
}

#[test]
fn eight_thousand_errors_finish_within_twice_the_debug_base_time() {
    let raw = fixture("n3-many-errors-8000.log");
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let reduced = reduce_tool_output("process_exec", &raw, true);
        tx.send((start.elapsed(), reduced.text.len()))
            .expect("timing receiver");
    });
    let (elapsed, bytes) = rx
        .recv_timeout(Duration::from_millis(518))
        .expect("8000-error debug reduction must finish within 2x the measured 259 ms base");
    thread.join().expect("reducer thread");
    println!("8000 errors: {} us; {bytes} bytes", elapsed.as_micros());
}

#[test]
fn failures_with_equal_names_in_two_binaries_are_separate_and_correctly_attached() {
    let raw = fixture("n2-many-fail-two-binaries.log");
    let summary = summarize_test_output(&raw);
    assert_eq!(summary.counts.expect("two suite totals").failed, 5001);
    assert_eq!(summary.failures.len(), 5001);
    let same: Vec<_> = summary
        .failures
        .iter()
        .filter(|failure| failure.name == "tests::case_00000")
        .collect();
    assert_eq!(same.len(), 2);
    assert!(same[0].detail.contains("src/lib.rs:100:5"));
    assert!(!same[0].detail.contains("tests/it.rs"));
    assert!(same[1].detail.contains("tests/it.rs:7:5"));
    assert!(!same[1].detail.contains("src/lib.rs"));
    let view = assert_caps(&raw);
    assert!(view.starts_with("cargo test: 5001 failed, 220 passed, 0 ignored"));
    assert!(view.contains("test tests::slow_hang has been running for over 60 seconds"));
    assert!(view.contains(
        "test tests::must_panic - should panic ... FAILED\nnote: test did not panic as expected"
    ));
    assert!(view.contains("error: 2 targets failed:\n    `--lib`\n    `--test it`"));
    let shown = view
        .lines()
        .filter(|line| line.starts_with("test ") && line.ends_with(" ... FAILED"))
        .count();
    let omitted: usize = view
        .lines()
        .find(|line| line.ends_with(" more omitted; page with task_output"))
        .expect("omitted")
        .split_whitespace()
        .next()
        .expect("count")
        .parse()
        .expect("count number");
    assert_eq!(shown + omitted, 5001);
}

#[test]
fn repeated_headerless_suites_keep_equal_names_and_independent_bodies() {
    let suite = |line| {
        format!(
            "running 1 test\ntest same ... FAILED\n\nfailures:\n\n---- same stdout ----\nthread 'same' panicked at src/lib.rs:{line}:5:\nrepair {line}\n\nfailures:\n    same\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
        )
    };
    for newline in ["\n", "\r\n"] {
        let raw = (suite(10) + &suite(20)).replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.counts.expect("two suites").failed, 2);
        assert_eq!(summary.failures.len(), 2);
        for (failure, line) in summary.failures.iter().zip([10, 20]) {
            assert_eq!(failure.name, "same");
            assert!(failure.detail.contains(&format!("repair {line}")));
            assert_eq!(failure.detail.matches("panicked at").count(), 1);
        }
    }
}

#[test]
fn quoted_failure_status_and_binary_headers_do_not_change_outer_accounting() {
    for diagnostic in [
        "",
        "error[E0308]: quoted compile failure\n  --> tests/quoted.rs:9:5\nhelp: repair the quoted fixture\n\n",
    ] {
        let raw = format!(
            "{}\n     Running tests/real.rs (target/debug/deps/real)\nrunning 1 test\ntest actual ... FAILED\n\nfailures:\n\n---- actual stdout ----\ntest invented ... FAILED\n     Running tests/invented.rs (target/debug/deps/invented)\ntest result: FAILED. 0 passed; 99 failed; 0 ignored;\n{diagnostic}thread 'actual' panicked at tests/real.rs:7:5:\nrepair actual\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            "   Compiling noise v0.1.0\n".repeat(200)
        );
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.counts.expect("outer suite").failed, 1);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, "actual");
        let view = reduce_tool_output("process_exec", &raw, true).text;
        assert!(
            view.starts_with(
                "cargo test: 1 failed, 0 passed, 0 ignored — all 1 failing names shown"
            )
        );
        assert!(view.contains("Running tests/real.rs"));
        if diagnostic.is_empty() {
            assert!(view.contains("test invented ... FAILED"));
        } else {
            assert!(view.contains("rust: 1 error (parsed; rustc total unknown)"));
            assert_eq!(
                view.matches("error[E0308]: quoted compile failure").count(),
                1
            );
        }
        assert!(view.contains("repair actual"));
    }
}

#[test]
fn long_snapshot_values_are_excerpted_in_the_compact_view() {
    let raw = fixture("n11-many-snapshot-asserts.log");
    let view = assert_caps(&raw);
    assert!(
        view.contains("left:")
            && view.contains("right:")
            && view.contains("failure body shortened")
    );
    for line in view.lines().filter(|line| {
        line.trim_start().starts_with("left:") || line.trim_start().starts_with("right:")
    }) {
        assert!(
            line.len() < 1000,
            "unexcerpted assertion value: {}",
            line.len()
        );
    }
    // A partial or --nocapture-style transcript can have identities without
    // framed stdout. Do not count those identities as displayed bodies.
    let (statuses, _) = raw.split_once("\nfailures:\n").expect("status prefix");
    let (digest, _) = task_completion_digest(statuses.as_bytes(), true).expect("partial digest");
    assert!(digest.contains("bodies shown for 0 of 200"));
    assert!(digest.contains("more omitted; page with task_output"));
}

#[test]
fn complete_bodies_fill_the_three_hundred_error_budget() {
    // The real round-1 300-error capture is also used by the evidence probe.
    let raw = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_budget/gen-over-cap-build.log"),
    )
    .expect("round-1 build fixture");
    for tests in [
        "",
        "     Running tests/extra.rs (target/debug/deps/extra)\nrunning 1 test\ntest extra ... FAILED\n\nfailures:\n\n---- extra stdout ----\nthread 'extra' panicked at tests/extra.rs:9:5:\nrepair extra\n\nfailures:\n    extra\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--test extra`\n",
    ] {
        let view = reduce_tool_output("process_exec", &(raw.clone() + tests), true).text;
        let complete = view.matches("expected due to this").count();
        assert!(complete >= 155, "only {complete} complete bodies");
        assert!(view.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
        let used = provider_request_text_projection_bytes(&view);
        assert!(used >= 64_000, "unused body budget: {used}");
        if !tests.is_empty() {
            assert!(view.contains("cargo test: 1 failed"));
            assert!(view.contains("repair extra"));
        }
    }
}

#[test]
fn cap_counts_remain_exact_with_escaping_crlf_and_long_unicode_identities() {
    let path = "猫\\\"/".repeat(1000);
    for newline in ["\n", "\r\n"] {
        let raw = (0..100).map(|n| format!("error[E0308]: mismatch {n}\n  --> {path}src/lib.rs:{n}:2\n   | ^^^ wrong type\n   = note: {}\n\n", "body ".repeat(1000))).collect::<String>().replace('\n', newline);
        let view = assert_caps(&raw);
        let shown = view
            .lines()
            .filter(|line| line.starts_with("error[E0308]: mismatch"))
            .count();
        let omitted: usize = view
            .lines()
            .find(|line| line.ends_with(" more omitted; page with task_output"))
            .expect("omitted")
            .split_whitespace()
            .next()
            .expect("count")
            .parse()
            .expect("count number");
        assert_eq!(shown + omitted, 100);
    }
}
