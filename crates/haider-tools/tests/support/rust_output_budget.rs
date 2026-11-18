#![allow(clippy::expect_used)]
#[path = "cargo_ambiguity.rs"]
mod ambiguity_expectations;

use haider_tools::{
    REDUCED_TOOL_OUTPUT_MAX_BYTES, provider_request_text_projection_bytes, reduce_tool_output,
    reduce_tool_output_with_budget, summarize_test_output, task_completion_digest,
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
        assert_eq!(
            view,
            reduce_tool_output_with_budget("process_exec", &raw, true, usize::MAX).text,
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
            assert_eq!(reduce_tool_output("process_exec", &raw, true).text, raw);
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
            let view = assert_caps(&raw);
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
    let spaced_targets = raw.replace(
        "error: 2 targets failed:\n    `--lib`\n    `--test it`",
        "error: 2 targets failed:\n\n    `--lib`\n\n    `--test it`",
    );
    let view = reduce_tool_output("process_exec", &spaced_targets, true).text;
    assert!(view.contains("error: 2 targets failed:\n    `--lib`\n    `--test it`"));
    for extra in [127, 255] {
        let raw = raw.replacen(
            "target/debug/deps/probe-",
            &format!("target/{}/debug/deps/probe-", "x".repeat(extra)),
            1,
        );
        let view = reduce_tool_output("process_exec", &raw, true).text;
        assert!(view.contains(
            "test tests::must_panic - should panic ... FAILED\nnote: test did not panic as expected"
        ));
    }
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
        ambiguity_expectations::assert_ambiguous(
            &raw,
            &summary,
            1,
            0,
            &["same"],
            &[
                "src/lib.rs:10:5",
                "src/lib.rs:20:5",
                "repair 10",
                "repair 20",
            ],
        );
        assert_eq!(
            summary
                .cargo_ambiguity
                .as_ref()
                .expect("same headerless identity")
                .definite_failures[0]
                .occurrences,
            2
        );
        assert!(summary.failures[0].detail.contains("repair 10"));
        assert!(summary.failures[0].detail.contains("repair 20"));
        let raw = ("     Running unittests src/lib.rs (target/debug/deps/first)\n".to_owned()
            + &suite(10)
            + &suite(20))
            .replace('\n', newline);
        let summary = summarize_test_output(&raw);
        ambiguity_expectations::assert_ambiguous(
            &raw,
            &summary,
            1,
            1,
            &["same"],
            &[
                "src/lib.rs:10:5",
                "src/lib.rs:20:5",
                "repair 10",
                "repair 20",
            ],
        );
        let possible = &summary
            .cargo_ambiguity
            .as_ref()
            .expect("possible headerless run")
            .possible_failures[0];
        assert!(possible.failure.detail.contains("repair 20"));
        assert!(!possible.failure.detail.contains("repair 10"));
        // A doctest function named `test` is part of one identity, not an
        // interleaved child status prefix.
        let name = "src/lib.rs - test (line 7)";
        let raw = suite(10).replace("same", name).replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, name);
        assert!(summary.failures[0].detail.contains("repair 10"));
        let raw = "     Running unittests src/lib.rs (target/debug/deps/parent)\nrunning 2 tests\ntest parent ... test first ... FAILED\n\nrunning 1 test\ntest child ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n\nfailures:\n\n---- first stdout ----\nError: Kind(WouldBlock)\n\n---- second stdout ----\nthread 'second' panicked at src/lib.rs:42:5:\nrepair second\n\nfailures:\n    first\n    second\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n".replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.failures.len(), 2);
        assert_eq!(summary.failures[0].name, "first");
        assert!(
            summary.failures[0]
                .detail
                .contains("Error: Kind(WouldBlock)")
        );
        assert_eq!(summary.failures[1].name, "second");
        assert!(summary.failures[1].detail.contains("src/lib.rs:42:5"));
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
            assert!(!view.lines().any(|line| line.starts_with("rust:")));
            assert_eq!(
                view.matches("error[E0308]: quoted compile failure").count(),
                1
            );
        }
        assert!(view.contains("repair actual"));
    }
    let raw = fixture("n17-quoted-own-binary.log");
    let header = "     Running tests/a.rs (target/debug/deps/a-0123456789abcdef)";
    let summary = summarize_test_output(&raw);
    ambiguity_expectations::assert_ambiguous(
        &raw,
        &summary,
        1,
        1,
        &["same"],
        &["repair a", "repair b"],
    );
    assert_eq!(summary.failures[0].detail.matches(header).count(), 2);
    let possible = &summary
        .cargo_ambiguity
        .as_ref()
        .expect("possible following binary")
        .possible_failures[0];
    assert!(possible.failure.detail.contains("repair b"));
    assert!(!possible.failure.detail.contains("repair a"));
    let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("quoted digest");
    for view in [reduce_tool_output("process_exec", &raw, true).text, digest] {
        assert!(view.contains(&format!("---- same stdout ----\n{header}\n")));
        assert!(view.contains("repair a") && view.contains("repair b"));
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
    // Repeated names need binary context even without framed stdout. That
    // metadata is an identity, never a body that may outrank a real failure.
    let raw = fixture("n16-partial-repeated-binaries.log");
    let summary = summarize_test_output(&raw);
    assert_eq!(summary.counts.expect("all reported suites").failed, 801);
    assert_eq!(summary.failures.len(), 801);
    let foreground = assert_caps(&raw);
    let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("partial suites");
    for view in [foreground, digest] {
        assert!(view.contains("bodies shown for 1 of 801"));
        assert!(view.contains("actual-body-first"));
        assert!(view.contains("tests/real.rs:7:5"));
        let shown = view
            .lines()
            .filter(|line| line.starts_with("test ") && line.ends_with(" ... FAILED"))
            .count();
        let omitted: usize = view
            .lines()
            .find_map(|line| line.strip_suffix(" more omitted; page with task_output"))
            .expect("omitted")
            .parse()
            .expect("count");
        assert_eq!(shown + omitted, 801);
    }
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
    let foreground = reduce_tool_output("process_exec", raw, true).text;
    let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("background digest");
    assert!(provider_request_text_projection_bytes(&foreground) <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(foreground.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(digest.len() <= haider_protocol::task::TASK_TAIL_BYTES);
    [foreground, digest]
}

#[test]
fn aggregate_repair_context_never_crowds_out_a_fitting_identity() {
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
    // Each variant: one failure whose required lines (a pretty-printed value,
    // escaped values, repeated panics, a long cause chain) far exceed both caps.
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
                let summary = summarize_test_output(&raw);
                assert!(summary.cargo_ambiguity.is_none());
                assert_eq!(summary.counts.expect("one unambiguous run").failed, 1);
                assert_eq!(summary.failures.len(), 1);
            }
            for view in capped_views(&raw) {
                let view = view.replace("\r\n", "\n");
                for needle in [
                    "test snapshots::pretty ... FAILED",
                    "panicked at src/lib.rs:7:5",
                    "LEFT-BEGIN",
                    "LEFT-END",
                    "right: [expected]",
                ] {
                    assert!(
                        view.contains(needle),
                        "{label} {newline:?}: lost {needle:?}\n{view}"
                    );
                }
                assert!(
                    view.contains("value lines omitted")
                        || view.contains("failure body shortened")
                        || view.contains("more repair lines for this failure"),
                    "{label}: omission is not disclosed"
                );
                for line in view.lines() {
                    assert!(
                        provider_request_text_projection_bytes(line) <= 1600,
                        "{label}: unbounded line of {} bytes",
                        line.len()
                    );
                }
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
