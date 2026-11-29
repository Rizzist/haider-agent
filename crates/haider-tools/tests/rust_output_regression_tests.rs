#![allow(clippy::expect_used)]

#[path = "support/rust_output_budget.rs"]
mod budget;
#[path = "support/subset_wave.rs"]
mod subset_wave;

use haider_tools::{REDUCED_TOOL_OUTPUT_MAX_BYTES, capture_paging_hint, reduce_command_output};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_corpus")
            .join(name),
    )
    .expect("real gate capture")
}

fn padded(input: &str) -> String {
    format!("{}{input}", "   Checking dependency v0.1.0\n".repeat(100))
}

#[test]
fn v1_doctest_compile_failure_after_suite_keeps_diagnostics_and_caused_by_body() {
    for name in [
        "55-real-doctest-23.log",
        "56-real-doctest-24.log",
        "57-real-doctest-25.log",
    ] {
        let raw = fixture(name);
        let reduced = reduce_command_output(
            "process_exec",
            "cargo test",
            &raw,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        for line in raw.lines().filter(|line| {
            ["error[", "-->", ":::"]
                .iter()
                .any(|prefix| line.trim_start().starts_with(*prefix))
                || line
                    .trim_start()
                    .starts_with("process didn't exit successfully:")
        }) {
            assert!(reduced.text.contains(line), "{name}: missing {line}");
        }
        assert!(reduced.text.contains("Caused by:"));
    }
    // Running without a terminal result is also an open suite, and a
    // compiler diagnostic must close it even when it has no span.
    let raw = padded(
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n     Running tests/next.rs\nerror[E0463]: can't find crate for `next`\nCaused by:\n  rustc terminated (signal: 9)\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("can't find crate for `next`"));
    assert!(reduced.text.contains("rustc terminated (signal: 9)"));
    let raw = padded(
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n   Doc-tests fixture\nerror: doctest failed, to rerun pass `--doc`\nCaused by:\n  rustdoc terminated (signal: 9)\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        reduced
            .text
            .contains("Caused by:\n  rustdoc terminated (signal: 9)")
    );
    let raw = padded(
        "   Doc-tests fixture\nerror: doctest failed, to rerun pass `--doc`\nCaused by:\n  rustdoc terminated (signal: 9)\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        reduced
            .text
            .contains("Caused by:\n  rustdoc terminated (signal: 9)")
    );
}

#[test]
fn v2_giant_linker_and_type_keep_headlines_locations_and_later_small_error() {
    let raw = fixture("58-real-linker-22.log");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(
        reduced
            .text
            .matches("error: linking with `cc` failed")
            .count(),
        2
    );
    let first_body = raw
        .split_once("error: linking with `cc` failed")
        .expect("first linker body")
        .1
        .split_once("\nerror: could not compile")
        .expect("first target summary")
        .0
        .trim_end();
    assert!(
        reduced
            .text
            .contains(&format!("error: linking with `cc` failed{first_body}")),
        "the complete first body takes priority over later body excerpts"
    );
    assert!(
        reduced
            .text
            .contains("compiler output lines omitted; page with task_output")
    );
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert!(!reduced.text.contains("shown 0 of 2"));
    let raw = format!(
        "error[E0308]: giant type\n  --> src/giant.rs:3:4\n   | ^^^ expected type\n   = note: {}\nerror[E0425]: small later error\n  --> src/small.rs:9:2\nhelp: import `missing`\n",
        "quoted \"猫\" ".repeat(12000)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    for line in [
        "error[E0308]: giant type",
        "src/giant.rs:3:4",
        "^^^ expected type",
        "error[E0425]: small later error",
        "src/small.rs:9:2",
        "help: import `missing`",
    ] {
        assert!(reduced.text.contains(line), "missing {line}");
    }
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
}

#[test]
fn v2_over_cap_prioritizes_whole_bodies_then_a_bounded_identity_index() {
    let raw = (0..300).map(|n| format!("error[E0308]: mismatch {n}\n  --> src/lib.rs:{n}:2\n   | ^^^ wrong type\n   = note: {}\n\n", "noise".repeat(1000))).collect::<String>();
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let omitted: usize = reduced
        .text
        .lines()
        .find_map(|line| {
            line.strip_suffix(" more compiler output lines omitted; page with task_output")
        })
        .expect("exact line omission")
        .parse()
        .expect("count");
    let source: std::collections::HashSet<_> = raw.lines().collect();
    let shown = reduced
        .text
        .lines()
        .filter(|line| !line.is_empty() && source.contains(line))
        .count();
    assert_eq!(shown + omitted, raw.lines().count());
    assert!(reduced.text.contains("error[E0308]: mismatch 0\n"));
    assert!(reduced.text.contains("--> src/lib.rs:0:2\n"));
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
}

#[test]
fn v3_four_hundred_failures_have_a_truthful_name_location_and_value_index() {
    let raw = fixture("59-gen-many-fail-tests.log");
    let wave = subset_wave::assert_presentation_bounds(&raw);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let shown = reduced
        .text
        .lines()
        .filter(|line| {
            line.starts_with("test tests::failing_case_") && line.ends_with(" ... FAILED")
        })
        .count();
    let omitted: usize = reduced
        .text
        .lines()
        .find_map(|line| line.strip_suffix(" more omitted; page with task_output"))
        .expect("bounded failure index omission")
        .parse()
        .expect("exact count");
    assert_eq!(shown + omitted, 400);
    let mut previous = None;
    for section in reduced.text.split("test tests::failing_case_").skip(1) {
        let (number, body) = section.split_once(" ... FAILED\n").expect("whole name");
        let n: usize = number.parse().expect("fixture index");
        let name = format!("tests::failing_case_{n:03}");
        let order = wave
            .failures
            .iter()
            .position(|failure| failure.name == name)
            .expect("wave owner");
        assert!(
            previous.is_none_or(|previous| previous < order),
            "wave owner order"
        );
        previous = Some(order);
        assert!(body.contains(&format!("src/lib.rs:{}:33:", n + 2)));
        assert!(body.contains(&format!("  left: {n}\n")));
        assert!(body.contains(&format!(" right: {}", n + 1)));
    }
    assert!(reduced.text.contains("bodies shown for"));
    assert!(!reduced.text.contains("all 400 failures shown"));
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(!reduced.text.contains("process_output_byte_cap"));
    let savings = reduced.savings.expect("semantic reduction");
    assert_eq!(savings.retained_tail_bytes, Some(0));
}

#[test]
fn v4_killed_hang_and_slow_then_failed_keep_the_test_identity() {
    let raw = padded(&fixture("60-gen-hang-killed.log"));
    subset_wave::assert_presentation_bounds(&raw);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        reduced
            .text
            .contains("test tests::hangs_forever has been running for over 60 seconds")
    );
    let unfinished = padded(
        &("running 1 test\ntest hangs_without_failure has been running for over 60 seconds\n"
            .to_owned()
            + &"test later_pass ... ok\n".repeat(400)),
    );
    subset_wave::assert_presentation_bounds(&unfinished);
    let view = reduce_command_output(
        "process_exec",
        "cargo test",
        &unfinished,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        view.text
            .contains("test hangs_without_failure has been running for over 60 seconds")
    );
    assert!(view.text.contains("totals unknown"));
    assert!(
        view.text.contains(&unfinished),
        "fitting unfinished test output stays whole"
    );
    let raw = raw + "test tests::hangs_forever ... FAILED\n";
    subset_wave::assert_presentation_bounds(&raw);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        reduced
            .text
            .contains("test tests::hangs_forever has been running for over 60 seconds")
    );
}

#[test]
fn v5_should_panic_details_remain_attached_and_in_order() {
    let raw = fixture("61-gen-tests-mixed.log");
    subset_wave::assert_presentation_bounds(&raw);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let reason = reduced
        .text
        .find("note: test did not panic as expected")
        .expect("reason");
    let message = reduced
        .text
        .find("panic did not contain expected string")
        .expect("mismatch");
    let substring = reduced
        .text
        .find("expected substring:")
        .expect("expected substring");
    assert!(reason < message && message < substring);
}

#[test]
fn v6_cargo_failed_target_verdict_is_not_a_compiler_error() {
    let raw = fixture("61-gen-tests-mixed.log");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    // Rustdoc's compiler example belongs to the failing doctest. Keep the
    // diagnostic as test output without promoting it to a rustc total.
    assert!(reduced.text.contains("error[E0308]: mismatched types"));
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert_eq!(reduced.text.matches("error: 3 targets failed:").count(), 1);
    assert!(reduced.text.contains("`--lib`"));
    assert!(reduced.text.contains("`--doc`"));
    let quoted = padded(
        "running 1 test\ntest runtime_error ... FAILED\nfailures:\n\n---- runtime_error stdout ----\nerror: expected runtime failure\nthread 'runtime_error' panicked at src/lib.rs:9:2:\nrepair runtime policy\n\nfailures:\n    runtime_error\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: 2 targets failed:\n    `--lib`\n    `--doc`\n",
    );
    let view = reduce_command_output(
        "process_exec",
        "cargo test",
        &quoted,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(!view.text.contains("rust: 1 error"));
    assert!(view.text.contains("error: expected runtime failure"));
    // The same phrase can be macro-emitted with a rustc span; keep that
    // genuine diagnostic rather than treating all such text as a verdict.
    let raw = padded("error: 2 targets failed:\n  --> src/macro.rs:7:8\nhelp: fix macro input\n");
    assert!(
        reduce_command_output(
            "process_exec",
            "cargo check",
            &raw,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
        )
        .text
        .contains("--> src/macro.rs:7:8")
    );
}

#[test]
fn v7_medium_rust_view_never_grows_due_to_reduction_overhead() {
    let raw = fixture("62-ax-build.log");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.text, raw);
    assert!(reduced.savings.is_none());
    let ansi = raw.replace("error[E", "\x1b[31merror[E");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &ansi,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.len() <= ansi.len());
    // Capping warnings in a moderate real capture lost more repair lines
    // than the previous reducer. Progress removal must pay the overhead.
    let raw = fixture("63-gen-mixed-warn-build.log");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.text, raw);
    assert!(reduced.savings.is_none());
}

#[test]
fn v8_paging_hint_explains_discovery_before_the_page_call() {
    let hint = capture_paging_hint("regression", 100000, 0);
    let discover = hint
        .find("list_tools({\"filter\":\"task_output\"}) first")
        .expect("actionable discovery");
    let page = hint
        .find("then task_output(")
        .expect("page after discovery");
    assert!(discover < page);
    assert!(hint.contains("cap:regression"));
}

#[test]
fn repair_indexes_larger_than_a_budget_obey_foreground_and_background_caps() {
    let path = "directory/".repeat(600);
    let raw = (0..16).map(|n| format!("error[E0308]: mismatch {n}\n  --> {path}src/lib.rs:{n}:2\n   | ^^^ wrong type\n   = note: {}\n\n", "noise".repeat(1000))).collect::<String>();
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let (digest, complete) =
        haider_tools::task_completion_digest_for_command("cargo check", raw.as_bytes(), true)
            .expect("digest");
    assert!(reduced.text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(digest.len() <= haider_protocol::task::TASK_TAIL_BYTES);
    assert!(!complete);
    for view in [&reduced.text, &digest] {
        assert!(view.contains("more compiler output lines omitted; page with task_output"));
        assert!(view.contains("list_tools({\"filter\":\"task_output\"}) first"));
    }
}

#[test]
fn oversized_warning_only_output_keeps_repair_identities_without_an_error() {
    let raw = format!(
        "warning: giant warning\n  --> src/large.rs:3:4\n   | ^^^ repair label\n   = note: {}\nwarning: later small warning\n  --> src/small.rs:5:6\nhelp: remove the unused item\n",
        "noise".repeat(20000)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &raw,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    for line in [
        "warning: giant warning",
        "src/large.rs:3:4",
        "^^^ repair label",
        "warning: later small warning",
        "src/small.rs:5:6",
        "help: remove the unused item",
    ] {
        assert!(reduced.text.contains(line), "missing {line}");
    }
    assert!(reduced.text.contains("haider_elision_v1"));
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
}
