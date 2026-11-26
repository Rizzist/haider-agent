#![allow(clippy::expect_used)]
use crate::subset_wave;
use haider_tools::reduce_command_output;
use haider_tools::{
    REDUCED_TOOL_OUTPUT_MAX_BYTES, provider_request_text_projection_bytes, reduce_tool_output,
    task_completion_digest_for_command,
};
use std::path::Path;
fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/output_budget")
            .join(name),
    )
    .expect("Opus regression fixture")
}

fn assert_caps(command: &str, raw: &str) -> String {
    subset_wave::assert_presentation_bounds(raw);
    let reduced = reduce_command_output(
        "process_exec",
        command,
        raw,
        true,
        REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let (digest, complete) = task_completion_digest_for_command(command, raw.as_bytes(), true)
        .expect("background digest");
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
            .find(|line| {
                line.ends_with(" more omitted; page with task_output")
                    || line.ends_with(" more test output lines omitted; page with task_output")
            })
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
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for name in [
        "n3-many-errors-8000.log",
        "n2-many-fail-two-binaries.log",
        "n11-many-snapshot-asserts.log",
    ] {
        let raw = fixture(name);
        let command = if name == "n3-many-errors-8000.log" {
            "cargo check"
        } else {
            "cargo test"
        };
        let view = assert_caps(command, &raw);
        assert_eq!(
            view,
            reduce_command_output(
                "process_exec",
                command,
                &raw,
                true,
                REDUCED_TOOL_OUTPUT_MAX_BYTES
            )
            .text
        );
        assert_eq!(
            view,
            reduce_command_output("process_exec", command, &raw, true, usize::MAX).text,
            "caller reservations must never raise the foreground ceiling"
        );
    }
    // A short decoded capture can still exceed the provider cap after JSON
    // escaping. The medium-output verbatim fallback must respect that cap.
    for count in [140, 150, 180] {
        let raw = (0..count)
            .map(|n| {
                format!(
                    "error[E0308]: mismatch {n}\n  --> src/lib.rs:{n}:2\n   | ^^^ {}\n\n",
                    "\0".repeat(63)
                )
            })
            .collect::<String>();
        if count == 140 {
            assert!(provider_request_text_projection_bytes(&raw) <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
            assert_eq!(
                reduce_command_output(
                    "process_exec",
                    "cargo check",
                    &raw,
                    true,
                    REDUCED_TOOL_OUTPUT_MAX_BYTES
                )
                .text,
                raw
            );
            continue;
        }
        let colored = raw.replace("error[E0308]", "\x1b[31merror[E0308]\x1b[0m");
        for raw in [
            raw.clone(),
            raw.replace('\n', "\r\n"),
            colored.clone(),
            colored.replace('\n', "\r\n"),
        ] {
            assert!(raw.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
            assert!(provider_request_text_projection_bytes(&raw) > REDUCED_TOOL_OUTPUT_MAX_BYTES);
            let view = assert_caps("cargo check", &raw);
            assert!(view.lines().any(|line| line == "error[E0308]: mismatch 0"));
            let omitted: usize = view
                .lines()
                .find(|line| line.ends_with(" more omitted; page with task_output"))
                .expect("omission count")
                .split_whitespace()
                .next()
                .expect("count")
                .parse()
                .expect("integer");
            assert_eq!(
                view.lines()
                    .filter(|line| line.starts_with("error[E0308]: mismatch "))
                    .count()
                    + omitted,
                count
            );
        }
    }
    // Unrecognized output shares the same hard first-send ceiling, without
    // changing the adapter or hiding the identifying head and causal tail.
    for prefix in ["ordinary capture", "could not compile, custom renderer"] {
        let raw = format!("{prefix}\n{}\nfinal cause", "\0\"\\猫".repeat(12_000));
        let view = reduce_tool_output("process_exec", &raw, true);
        assert!(
            provider_request_text_projection_bytes(&view.text) <= REDUCED_TOOL_OUTPUT_MAX_BYTES
        );
        assert!(view.text.starts_with(prefix));
        assert!(view.text.trim_end().ends_with("final cause"));
        let savings = view.savings.expect("escaped output is bounded");
        assert_eq!(
            savings.input_bytes as usize,
            provider_request_text_projection_bytes(&raw)
        );
        assert_eq!(
            savings.output_bytes as usize,
            provider_request_text_projection_bytes(&view.text)
        );
    }
}

#[test]
fn failures_with_equal_names_in_two_binaries_are_separate_and_correctly_attached() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = fixture("n2-many-fail-two-binaries.log");
    subset_wave::assert_presentation_bounds(&raw);
}

#[test]
fn repeated_headerless_suites_keep_equal_names_and_independent_bodies() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let suite = |line| {
        format!(
            "running 1 test\ntest same ... FAILED\n\nfailures:\n\n---- same stdout ----\nthread 'same' panicked at src/lib.rs:{line}:5:\nrepair {line}\n\nfailures:\n    same\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
        )
    };
    for newline in ["\n", "\r\n"] {
        let raw = (suite(10) + &suite(20)).replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
        let raw = ("     Running unittests src/lib.rs (target/debug/deps/first)\n".to_owned()
            + &suite(10)
            + &suite(20))
            .replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
        let name = "src/lib.rs - test (line 7)";
        let raw = suite(10).replace("same", name).replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
        let raw = "     Running unittests src/lib.rs (target/debug/deps/parent)\nrunning 2 tests\ntest parent ... test first ... FAILED\n\nrunning 1 test\ntest child ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n\nfailures:\n\n---- first stdout ----\nError: Kind(WouldBlock)\n\n---- second stdout ----\nthread 'second' panicked at src/lib.rs:42:5:\nrepair second\n\nfailures:\n    first\n    second\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n".replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn quoted_failure_status_and_binary_headers_do_not_change_outer_accounting() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for diagnostic in [
        "",
        "error[E0308]: quoted compile failure\n  --> tests/quoted.rs:9:5\nhelp: repair the quoted fixture\n\n",
    ] {
        let raw = format!(
            "{}\n     Running tests/real.rs (target/debug/deps/real)\nrunning 1 test\ntest actual ... FAILED\n\nfailures:\n\n---- actual stdout ----\ntest invented ... FAILED\n     Running tests/invented.rs (target/debug/deps/invented)\ntest result: FAILED. 0 passed; 99 failed; 0 ignored;\n{diagnostic}thread 'actual' panicked at tests/real.rs:7:5:\nrepair actual\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            "   Compiling noise v0.1.0\n".repeat(200)
        );
        subset_wave::assert_presentation_bounds(&raw);
    }
    let raw = fixture("n17-quoted-own-binary.log");
    subset_wave::assert_presentation_bounds(&raw);
}

#[test]
fn long_snapshot_values_are_excerpted_in_the_compact_view() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = fixture("n11-many-snapshot-asserts.log");
    let view = assert_caps("cargo test", &raw);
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
    let (statuses, _) = raw.split_once("\nfailures:\n").expect("status prefix");
    subset_wave::assert_presentation_bounds(statuses);
    let raw = fixture("n16-partial-repeated-binaries.log");
    subset_wave::assert_presentation_bounds(&raw);
    assert_caps("cargo test", &raw);
}

#[test]
fn complete_bodies_fill_the_three_hundred_error_budget() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();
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
        let combined = raw.clone() + tests;
        subset_wave::assert_wave(&combined);
        let command = if tests.is_empty() {
            "cargo check"
        } else {
            "cargo check; cargo test"
        };
        let view = reduce_command_output(
            "process_exec",
            command,
            &combined,
            true,
            REDUCED_TOOL_OUTPUT_MAX_BYTES,
        )
        .text;
        assert!(view.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
        let used = provider_request_text_projection_bytes(&view);
        assert!(used <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
        if tests.is_empty() {
            // Non-test compiler output still compacts complete diagnostics
            // and fills the original foreground budget.
            let complete = view.matches("expected due to this").count();
            assert!(complete >= 155, "only {complete} complete bodies");
            assert!(used >= 64_000, "unused body budget: {used}");
        } else {
            // A mixed test command keeps Cargo text verbatim, without a
            // compiler summary or a promise to compact 300 compiler bodies.
            subset_wave::assert_compiler_regions(&combined, "300-error mixed test command");
            assert!(view.contains("cargo test: 1 failed"));
            assert!(view.contains("repair extra"));
            let (_, context) = view
                .split_once("Cargo output (verbatim):\n```text\n")
                .expect("verbatim Cargo context");
            let (body, _) = context.split_once("\n```").expect("closed context");
            assert!(provider_request_text_projection_bytes(body) <= 8192);
            let source: std::collections::HashSet<_> = combined.lines().collect();
            assert!(
                body.split('\n').all(|line| source.contains(line)),
                "Cargo text was rewritten"
            );
            let omitted = view
                .lines()
                .find_map(|line| {
                    line.split_once(" more Cargo output lines omitted;")
                        .map(|(count, _)| count.parse::<usize>().expect("exact omitted count"))
                })
                .expect("Cargo omission count");
            // This fixed transcript adds one Running banner, three framing
            // blank lines and one Cargo rerun footer to the compiler capture.
            assert!(raw.ends_with('\n'));
            assert_eq!(body.split('\n').count() + omitted, raw.lines().count() + 5);
            for marker in [
                raw.lines()
                    .find(|line| line.starts_with("error["))
                    .expect("compiler error"),
                raw.lines()
                    .find(|line| line.trim_start().starts_with("-->"))
                    .expect("compiler span"),
            ] {
                assert!(view.contains(marker), "lost compiler identity: {marker}");
            }
            assert!(view.contains("task_output"));
        }
    }
}

#[test]
fn cap_counts_remain_exact_with_escaping_crlf_and_long_unicode_identities() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let path = "猫\\\"/".repeat(1000);
    for newline in ["\n", "\r\n"] {
        let raw = (0..100).map(|n| format!("error[E0308]: mismatch {n}\n  --> {path}src/lib.rs:{n}:2\n   | ^^^ wrong type\n   = note: {}\n\n", "body ".repeat(1000))).collect::<String>().replace('\n', newline);
        let view = assert_caps("cargo check", &raw);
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

/// One generated libtest failure. `value` is the complete `left:` value text,
/// `extra` is appended to the failure's stdout.
fn generated_failure(name: &str, value: &str, extra: &str) -> String {
    format!(
        "---- snapshots::{name} stdout ----\nthread 'snapshots::{name}' panicked at src/lib.rs:7:5:\nassertion `left == right` failed\n  left: {value}\n right: [expected]\n{extra}\n"
    )
}

fn generated_suite(failures: &[(String, String, String)]) -> String {
    let mut raw = format!(
        "     Running unittests src/lib.rs (target/debug/deps/pretty-0123456789abcdef)\nrunning {} tests\n",
        failures.len()
    );
    for (name, _, _) in failures {
        raw.push_str(&format!("test snapshots::{name} ... FAILED\n"));
    }
    raw.push_str("\nfailures:\n\n");
    for (name, value, extra) in failures {
        raw.push_str(&generated_failure(name, value, extra));
    }
    raw.push_str("\nfailures:\n");
    for (name, _, _) in failures {
        raw.push_str(&format!("    snapshots::{name}\n"));
    }
    raw.push_str(&format!(
        "\ntest result: FAILED. 0 passed; {} failed; 0 ignored; 0 measured; 0 filtered out;\nerror: test failed, to rerun pass `--lib`\n",
        failures.len()
    ));
    raw
}

/// Foreground view and background digest, both checked against their caps.
fn capped_views(raw: &str) -> [String; 2] {
    let foreground = reduce_command_output(
        "process_exec",
        "cargo test",
        raw,
        true,
        REDUCED_TOOL_OUTPUT_MAX_BYTES,
    )
    .text;
    let (digest, _) = task_completion_digest_for_command("cargo test", raw.as_bytes(), true)
        .expect("background digest");
    assert!(provider_request_text_projection_bytes(&foreground) <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(foreground.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(digest.len() <= haider_protocol::task::TASK_TAIL_BYTES);
    [foreground, digest]
}

#[test]
fn aggregate_repair_context_never_crowds_out_a_fitting_identity() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let rows = |count: usize| {
        let mut value = "[\n    LEFT-BEGIN\n".to_owned();
        for row in 0..count {
            value.push_str(&format!(
                "    row_{row:05}: pretty value pretty value pretty value pretty value ,\n"
            ));
        }
        value + "    LEFT-END\n  ]"
    };
    let repeated = "thread 'snapshots::pretty' panicked at src/lib.rs:7:5:\nassertion `left == right` failed\n".repeat(2000);
    let causes = format!(
        "Error: outer failure\nCaused by:\n{}",
        (0..3000)
            .map(|n| format!("    {n}: nested cause {n}\n"))
            .collect::<String>()
    );
    let one = |value: String, extra: &str| vec![("pretty".to_owned(), value, extra.to_owned())];
    let variants = [
        ("multiline value", one(rows(5000), "")),
        (
            "quote-escaped value",
            (0..20)
                .map(|n| {
                    let name = if n == 0 {
                        "pretty".to_owned()
                    } else {
                        format!("pretty_{n:03}")
                    };
                    (
                        name,
                        format!("LEFT-BEGIN {} LEFT-END", "\"".repeat(5000)),
                        String::new(),
                    )
                })
                .collect(),
        ),
        (
            "control-escaped value",
            one(
                format!("LEFT-BEGIN {} LEFT-END", "\u{1}".repeat(20_000)),
                "",
            ),
        ),
        (
            "repeated panics",
            one("LEFT-BEGIN short value LEFT-END".to_owned(), &repeated),
        ),
        (
            "long cause chain",
            one("LEFT-BEGIN short value LEFT-END".to_owned(), &causes),
        ),
        (
            "unambiguous cause chain",
            one(
                "LEFT-BEGIN short value LEFT-END".to_owned(),
                causes
                    .strip_prefix("Error: outer failure\n")
                    .expect("cause chain"),
            ),
        ),
    ];
    for (label, failures) in variants {
        for newline in ["\n", "\r\n"] {
            let raw = generated_suite(&failures).replace('\n', newline);
            if label == "unambiguous cause chain" {
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }
}

#[test]
fn short_multiline_values_stay_whole_in_compact_and_verbatim_views() {
    let value = "[\n    LEFT-BEGIN\n    row_00000: pretty value ,\n    row_00001: pretty value ,\n    row_00002: pretty value ,\n    LEFT-END\n  ]";
    for newline in ["\n", "\r\n"] {
        // One small failure is shown verbatim; 400 force the compact view.
        for count in [1, 400] {
            let failures = (0..count)
                .map(|n| {
                    let name = if n == 0 {
                        "pretty".to_owned()
                    } else {
                        format!("pretty_{n:03}")
                    };
                    (name, value.to_owned(), String::new())
                })
                .collect::<Vec<_>>();
            let raw = generated_suite(&failures).replace('\n', newline);
            let [foreground, _] = capped_views(&raw);
            let foreground = foreground.replace("\r\n", "\n");
            assert!(
                foreground.contains(&format!("  left: {value}\n right: [expected]")),
                "{count} {newline:?}: short value changed\n{foreground}"
            );
            assert!(!foreground.contains("value lines omitted"));
            assert!(!foreground.contains("more repair lines for this failure"));
            if count == 400 {
                assert!(foreground.contains("failing names indexed"));
            }
        }
    }
}
