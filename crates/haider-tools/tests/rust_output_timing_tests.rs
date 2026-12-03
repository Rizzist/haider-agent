#![allow(clippy::expect_used)]

// A separate test executable measures latency without concurrent fixture tests.
//
// The 2x-of-base bound (8000 errors, base 259 ms in a debug build) is proven
// by the interleaved paired base/candidate series in the lane evidence. A
// fixed wall deadline inside the suite fails under machine load without any
// code change, so this test measures the growth that the bug class causes:
// a linear selector keeps the per-error cost flat from 1000 to 8000 errors
// (8x the work), while the quadratic shrink loop grows 64x and never finishes
// the 8000-error input within the hard ceiling.
use haider_tools::{REDUCED_TOOL_OUTPUT_MAX_BYTES, reduce_command_output};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const HARD_CEILING: Duration = Duration::from_secs(60);

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_budget")
            .join(name),
    )
    .expect("Opus regression fixture")
}

/// Fastest of three runs, each bounded by the hard ceiling. The minimum is
/// the least load-sensitive estimate of the reducer's own cost.
fn fastest(label: &str, raw: &str) -> (Duration, String) {
    let mut best: Option<(Duration, String)> = None;
    for _ in 0..3 {
        let raw = raw.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let reduced = reduce_command_output(
                "process_exec",
                "cargo check",
                &raw,
                true,
                haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
            );
            let _ = tx.send((start.elapsed(), reduced.text));
        });
        let (elapsed, text) = rx
            .recv_timeout(HARD_CEILING)
            .unwrap_or_else(|_| panic!("{label}: reduction exceeded {HARD_CEILING:?}"));
        assert!(text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES, "{label}");
        if best.as_ref().is_none_or(|(fastest, _)| elapsed < *fastest) {
            best = Some((elapsed, text));
        }
    }
    let best = best.expect("three runs");
    println!("{label}: {} us; {} bytes", best.0.as_micros(), best.1.len());
    best
}

fn assert_linear(label: &str, small: Duration, large: Duration, work_ratio: u32, slack: u32) {
    // A small absolute allowance keeps sub-millisecond timer noise from
    // turning into a large ratio.
    let allowance = small * work_ratio * slack + Duration::from_millis(50);
    println!(
        "{label}: small {} us, large {} us, allowed {} us",
        small.as_micros(),
        large.as_micros(),
        allowance.as_micros()
    );
    assert!(
        large <= allowance,
        "{label}: {large:?} for {work_ratio}x the work of {small:?} is super-linear"
    );
}

// One test, so the series never compete with each other for a core.
#[test]
fn compiler_reduction_scales_linearly() {
    completed_compiler_reductions_stay_below_quadratic_growth();
    eight_thousand_errors_scale_linearly_from_one_thousand();
    giant_headline_with_repeated_policy_does_not_multiply_its_length();
}

// Small completed reductions expose the quadratic selector with an explicit
// growth assertion before the larger fixture needs its hard ceiling.
fn completed_compiler_reductions_stay_below_quadratic_growth() {
    let original = fixture("n3-many-errors-8000.log");
    let input = |errors: usize| {
        original
            .split("error[E0425]:")
            .skip(1)
            .take(errors)
            .map(|block| format!("error[E0425]:{block}"))
            .collect::<String>()
            + &format!("error: could not compile `probe` (lib) due to {errors} previous errors\n")
    };
    let inputs = [input(128), input(256)];
    let sample = |raw: &str| {
        let start = Instant::now();
        let view = reduce_command_output("process_exec", "cargo check", raw, true, 4096);
        let elapsed = start.elapsed().as_secs_f64();
        std::hint::black_box(view.text.len());
        elapsed
    };
    for raw in &inputs {
        sample(raw);
    }
    let mut samples = [Vec::new(), Vec::new()];
    for order in [[0, 1, 1, 0], [1, 0, 0, 1], [0, 1, 1, 0]] {
        for side in order {
            samples[side].push(sample(&inputs[side]));
        }
    }
    for values in &mut samples {
        values.sort_by(f64::total_cmp);
        assert_eq!(values.len(), 6);
    }
    let small = (samples[0][2] + samples[0][3]) / 2.0;
    let large = (samples[1][2] + samples[1][3]) / 2.0;
    let allowed = small * 3.25 + 0.002;
    println!(
        "completed reductions; budget=4096; errors=128/256; samples_seconds={samples:?}; medians={small}/{large}; allowed_seconds={allowed}"
    );
    assert!(
        large <= allowed,
        "completed reductions must scale below quadratic growth: {small} -> {large}; allowed {allowed}"
    );
}

fn eight_thousand_errors_scale_linearly_from_one_thousand() {
    let raw = fixture("n3-many-errors-8000.log");
    let first_thousand = raw
        .split("error[E0425]:")
        .skip(1)
        .take(1000)
        .map(|block| format!("error[E0425]:{block}"))
        .collect::<String>()
        + "error: could not compile `probe` (lib) due to 1000 previous errors\n";
    let (small, _) = fastest("1000 errors", &first_thousand);
    let (large, _) = fastest("8000 errors", &raw);
    // Linear growth is 8x; quadratic growth is 64x. Allow 2x for allocator
    // and cache effects at the larger size.
    assert_linear("8000 vs 1000 errors", small, large, 8, 2);
}

fn giant_headline_with_repeated_policy_does_not_multiply_its_length() {
    let giant = |policies: usize| {
        format!(
            "error[E0425]: {}\n  --> src/giant.rs:1:1\n{}error: could not compile `probe` (lib) due to 1 previous error\n",
            "x".repeat(1024 * 1024),
            "   = note: `-D example` implied by `-D warnings`\n".repeat(policies),
        )
    };
    let (small, _) = fastest("giant headline, 125 policy lines", &giant(125));
    let (large, text) = fastest("giant headline, 1000 policy lines", &giant(1000));
    assert!(text.contains("\n1 more compiler output lines omitted; page with task_output\n"));
    // The 1 MiB headline dominates; cloning or hashing it once per policy
    // line multiplies the cost by the line count (8x here).
    assert_linear("1000 vs 125 policy lines", small, large, 1, 3);
}
