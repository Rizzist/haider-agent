#![allow(clippy::expect_used)]

use haider_tools::{
    TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};

fn check_expected(raw: &str, label: &str, unknown_counts: bool, possible: Option<usize>) {
    let summary = summarize_test_output(raw);
    if let Some(possible) = possible {
        assert_eq!(summary.counts, None, "{label}: ambiguous totals");
        assert_eq!(
            summary
                .cargo_ambiguity
                .as_ref()
                .expect("competing child run framing")
                .possible_failures
                .len(),
            possible,
            "{label}: possible failure identities"
        );
    } else if unknown_counts {
        assert!(
            summary.counts.is_none()
                || summary.counts
                    == Some(TestCounts {
                        passed: 0,
                        failed: 1,
                        ignored: 0
                    }),
            "{label}"
        );
    } else {
        assert_eq!(
            summary.counts,
            Some(TestCounts {
                passed: 0,
                failed: 1,
                ignored: 0
            }),
            "{label}"
        );
    }
    assert_eq!(summary.failures.len(), 1, "{label}");
    let failure = &summary.failures[0];
    assert_eq!(failure.name, "actual", "{label}");
    assert!(failure.detail.contains("src/lib.rs:26:5:"), "{label}");
    assert!(failure.detail.contains("REAL_REPAIR_MARKER"), "{label}");
    let test_run = render_test_run_output(
        &summary,
        raw,
        &TestRunRenderContext {
            call_id: "ownership-probe",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    let foreground = reduce_tool_output("process_exec", raw, true).text;
    let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("digest");
    for (surface, view) in [
        ("test_run", test_run),
        ("foreground", foreground),
        ("background", digest),
    ] {
        if possible.is_some() {
            assert!(
                view.contains("totals and Cargo run count are unknown"),
                "{label} {surface}"
            );
            assert!(view.contains("task_output"), "{label} {surface}");
            for entry in &summary
                .cargo_ambiguity
                .as_ref()
                .expect("tiers")
                .possible_failures
            {
                assert!(
                    view.contains(&format!("possible failure: {}", entry.failure.name)),
                    "{label} {surface}: possible identity dropped"
                );
            }
        }
        assert!(view.contains("src/lib.rs:26:5:"), "{label} {surface}");
        assert!(view.contains("REAL_REPAIR_MARKER"), "{label} {surface}");
        assert!(
            !view.lines().any(|line| line.starts_with("rust:")),
            "{label} {surface}: printed diagnostic counted"
        );
        assert!(
            !view.contains("parsed 2 failing names"),
            "{label} {surface}"
        );
        assert!(
            !view.contains("parsed 3 failing names"),
            "{label} {surface}"
        );
        if raw.len() > 65_536 && surface == "test_run" {
            assert!(view.contains("task_output("), "{label}: paging hint");
        }
    }
}

// Each file is an unedited real Cargo capture from Astra's synthetic crate.
// Keep LF and CRLF independently so line-ending changes cannot hide a defect.
macro_rules! capture {
    ($name:ident, $mode:literal, $unknown:literal) => {
        capture!($name, $mode, $unknown, None);
    };
    ($name:ident, $mode:literal, $unknown:literal, $possible:expr) => {
        #[test]
        fn $name() {
            check_expected(
                include_str!(concat!("fixtures/test_output_ownership/", $mode, ".raw")),
                $mode,
                $unknown,
                $possible,
            );
            check_expected(
                include_str!(concat!(
                    "fixtures/test_output_ownership/",
                    $mode,
                    ".crlf.raw"
                )),
                concat!($mode, " CRLF"),
                $unknown,
                $possible,
            );
        }
    };
}
capture!(printed_abort_stdout, "complete", false, Some(1));
capture!(printed_abort_doctests, "complete-doc", false, Some(1));
capture!(printed_abort_stderr, "complete-stderr", false, Some(1));
capture!(printed_abort_large, "complete-large", false, Some(1));
capture!(printed_abort_banner, "complete-banner-only", false, Some(0));
capture!(
    printed_abort_banner_large,
    "complete-banner-only-large",
    false,
    Some(0)
);
capture!(printed_abort_container, "container", false, Some(1));
capture!(printed_compiler_plain, "compiler-large", false);
capture!(printed_compiler_quoted, "compiler-quoted-large", false);
capture!(ordinary_output_control, "control", false);
capture!(incomplete_trailer_control, "incomplete", false, Some(1));
capture!(quoted_trailer_control, "quoted", false, Some(1));
capture!(unmatched_quote_control, "unclosed-quote", true);
capture!(unmatched_quote_large_control, "unclosed-quote-large", true);

#[test]
fn printed_trailers_without_a_later_named_panic_keep_the_owner() {
    let raw = include_str!("fixtures/test_output_ownership/complete.raw");
    for newline in ["\n", "\r\n"] {
        for message in [
            "Error: repair returned by the test",
            "test did not panic as expected",
        ] {
            let raw = raw
                .lines()
                .map(|line| {
                    if line.starts_with("thread 'actual'")
                        && line.contains("panicked at src/lib.rs:26:5:")
                    {
                        format!("{message} at src/lib.rs:26:5:")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            check_expected(&raw.replace('\n', newline), message, false, Some(1));
        }
    }
}

#[test]
fn printed_abort_and_nested_detail_headers_keep_the_pending_owner() {
    let raw = include_str!("fixtures/test_output_ownership/complete.raw");
    for newline in ["\n", "\r\n"] {
        for name in ["actual", "invented"] {
            for summary in [
                "",
                "\nfailures:\n    invented\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            ] {
                let nested = format!(
                    "test invented ... FAILED\n\nfailures:\n\n---- {name} stdout ----\nprinted nested test output\n{summary}"
                );
                let raw = raw.replace("test invented ... FAILED\n", &nested);
                check_expected(
                    &raw.replace('\n', newline),
                    name,
                    false,
                    Some(if name == "actual" { 2 } else { 1 }),
                );
            }
        }
    }
}

#[test]
fn interrupted_binary_can_be_followed_by_final_list_only_failures() {
    for newline in ["\n", "\r\n"] {
        let raw = concat!(
            "     Running tests/first.rs\nrunning 1 test\ntest first ... FAILED\n",
            "failures:\n\n---- first stdout ----\nthread 'first' panicked at src/first.rs:7:5:\nrepair first\n",
            "error: test failed, to rerun pass `--test first`\n\nCaused by:\n",
            "  process didn't exit successfully: `target/debug/deps/first` (signal: 9, SIGKILL: kill)\n",
            "     Running tests/second.rs\nrunning 1 test\nfailures:\n    second\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
        ).replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert_eq!(
            summary
                .failures
                .iter()
                .map(|failure| failure.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(summary.counts.is_none(), "interrupted total stays unknown");
        assert!(summary.failures[0].detail.contains("src/first.rs:7:5:"));
        let foreground = reduce_tool_output("process_exec", &raw, true).text;
        let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("digest");
        for view in [&foreground, &digest] {
            assert!(view.contains("test first ... FAILED"));
            assert!(
                view.lines()
                    .any(|line| matches!(line, "    second" | "test second ... FAILED"))
            );
            assert!(view.contains("src/first.rs:7:5:"));
        }
    }
}
