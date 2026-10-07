#![allow(clippy::expect_used)]

// A separate test executable measures latency without concurrent fixture tests.
use haider_tools::{REDUCED_TOOL_OUTPUT_MAX_BYTES, reduce_tool_output};
use std::{path::Path, time::Duration};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_budget")
            .join(name),
    )
    .expect("Opus regression fixture")
}

#[test]
fn eight_thousand_errors_finish_within_twice_the_debug_base_time() {
    let giant = format!(
        "error[E0425]: {}\n  --> src/giant.rs:1:1\n{}error: could not compile `probe` (lib) due to 1 previous error\n",
        "x".repeat(1024 * 1024),
        "   = note: `-D example` implied by `-D warnings`\n".repeat(1000),
    );
    for (label, raw, limit) in [
        (
            "8000 errors",
            fixture("n3-many-errors-8000.log"),
            Duration::from_millis(518),
        ),
        (
            "giant headline with repeated policy",
            giant,
            Duration::from_secs(1),
        ),
    ] {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let reduced = reduce_tool_output("process_exec", &raw, true);
            let elapsed = start.elapsed();
            println!("{label} worker measured: {} us", elapsed.as_micros());
            let _ = tx.send((elapsed, reduced.text));
        });
        let (elapsed, text) = rx
            .recv_timeout(limit)
            .expect("debug compiler reduction exceeded its deadline (8000 errors: 2x the measured 259 ms base)");
        thread.join().expect("reducer thread");
        assert!(
            elapsed <= limit,
            "{label} took {elapsed:?}, above {limit:?}"
        );
        assert!(text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
        if label.starts_with("giant") {
            assert!(text.contains("\n1 more omitted; page with task_output\n"));
        }
        println!("{label}: {} us; {} bytes", elapsed.as_micros(), text.len());
    }
}
