#![allow(clippy::expect_used)]
#[path = "support/cargo_ambiguity.rs"]
mod ambiguity_expectations;

use haider_tools::{
    TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};

fn ambiguous_fixture(label: &str) -> bool {
    if label.starts_with("headerless owner") {
        return true;
    }
    static MODES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    MODES
        .get_or_init(|| {
            serde_json::from_str(include_str!(
                "fixtures/test_output_ambiguity/ambiguous-extension-modes.json"
            ))
            .expect("explicit ambiguous fixture modes")
        })
        .iter()
        .any(|mode| label.split_whitespace().any(|token| token == mode))
}

fn check(raw: &str, label: &str) {
    let location = raw
        .lines()
        .find_map(|line| {
            line.split_once("panicked at src/lib.rs:")
                .map(|(_, rest)| format!("src/lib.rs:{rest}"))
        })
        .expect("real Cargo panic location");
    let summary = summarize_test_output(raw);
    let ambiguous = ambiguous_fixture(label);
    let opening = raw
        .split("---- actual stdout ----")
        .next()
        .expect("opening");
    let binary = opening
        .lines()
        .find(|line| line.trim_start().starts_with("Running unittests "));
    if let Some(binary) = binary {
        assert!(
            summary.failures[0].detail.starts_with(binary),
            "{label}: failure owner"
        );
    }
    if ambiguous {
        assert_eq!(summary.counts, None, "{label}");
        assert!(summary.cargo_ambiguity.is_some(), "{label}");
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
    assert_eq!(summary.failures[0].name, "actual", "{label}");
    for marker in [&location, "REAL_REPAIR_MARKER"] {
        assert!(
            summary.failures[0].detail.contains(marker),
            "{label}: summary {marker}"
        );
    }
    let rendered = render_test_run_output(
        &summary,
        raw,
        &TestRunRenderContext {
            call_id: "extension-owner",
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
        ("test_run", rendered),
        ("foreground", foreground),
        ("background", digest),
    ] {
        if let Some(binary) = binary {
            assert!(view.contains(binary), "{label} {surface}: failure owner");
        }
        let header = view.lines().next().expect("view header");
        if ambiguous {
            assert!(
                header.contains("totals unknown"),
                "{label} {surface}: {header}"
            );
            assert!(view.contains("definite failure: actual"));
            assert!(view.contains("task_output"));
        } else if surface == "test_run" {
            assert_eq!(
                header, "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored",
                "{label} {surface}"
            );
            assert_eq!(
                view.lines()
                    .filter(|line| *line == "--- actual ---")
                    .count(),
                1,
                "{label} {surface}: identity"
            );
        } else {
            assert!(
                header.starts_with("cargo test: 1 failed, 0 passed, 0 ignored"),
                "{label} {surface}: {header}"
            );
        }
        assert!(view.contains(&location), "{label} {surface}: real location");
        assert!(
            view.contains("REAL_REPAIR_MARKER"),
            "{label} {surface}: repair text"
        );
        assert!(
            !view.lines().any(|line| line.starts_with("rust:")),
            "{label} {surface}: compiler count"
        );
        assert!(
            !view.contains("parsed 2 failing names"),
            "{label} {surface}: extra identity"
        );
    }
}

macro_rules! capture {
    ($test:ident, $mode:literal) => {
        #[test]
        fn $test() {
            check(
                include_str!(concat!(
                    "fixtures/test_output_ownership_extensions/",
                    $mode,
                    ".raw"
                )),
                $mode,
            );
            check(
                include_str!(concat!(
                    "fixtures/test_output_ownership_extensions/",
                    $mode,
                    ".crlf.raw"
                )),
                concat!($mode, " CRLF"),
            );
        }
    };
}
capture!(
    extension_early_error_compiler_large,
    "extension-early-error-compiler-large"
);
capture!(
    extension_early_error_container,
    "extension-early-error-container"
);
capture!(extension_early_error_doc, "extension-early-error-doc");
capture!(
    extension_early_error_incomplete,
    "extension-early-error-incomplete"
);
capture!(extension_early_error_large, "extension-early-error-large");
capture!(extension_early_error_quoted, "extension-early-error-quoted");
capture!(
    extension_early_error_sibling,
    "extension-early-error-sibling"
);
capture!(extension_early_error_stderr, "extension-early-error-stderr");
capture!(extension_early_error, "extension-early-error");
capture!(extension_early_panic, "extension-early-panic");
capture!(extension_early_should, "extension-early-should");
capture!(extension_ordinary_large, "extension-ordinary-large");
capture!(extension_ordinary, "extension-ordinary");
capture!(
    extension_panic_body_banner_only,
    "extension-panic-body-banner-only"
);
capture!(
    extension_panic_body_compiler_large,
    "extension-panic-body-compiler-large"
);
capture!(extension_panic_body_doc, "extension-panic-body-doc");
capture!(extension_panic_body_large, "extension-panic-body-large");
capture!(extension_panic_body_quoted, "extension-panic-body-quoted");
capture!(extension_panic_body_sibling, "extension-panic-body-sibling");
capture!(extension_panic_body, "extension-panic-body");

#[test]
fn returning_inventory_keeps_printed_exits_for_the_same_binary_owned() {
    for (mode, raw) in [
        (
            "extension-early-error",
            include_str!("fixtures/test_output_ownership_extensions/extension-early-error.raw"),
        ),
        (
            "extension-early-panic",
            include_str!("fixtures/test_output_ownership_extensions/extension-early-panic.raw"),
        ),
        (
            "extension-panic-body",
            include_str!("fixtures/test_output_ownership_extensions/extension-panic-body.raw"),
        ),
        (
            "extension-panic-body-doc",
            include_str!("fixtures/test_output_ownership_extensions/extension-panic-body-doc.raw"),
        ),
        (
            "extension-early-error-container",
            include_str!(
                "fixtures/test_output_ownership_extensions/extension-early-error-container.raw"
            ),
        ),
    ] {
        let executable = raw
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix("Running ")?
                    .rsplit_once(" (")?
                    .1
                    .strip_suffix(')')
            })
            .expect("real executable");
        let raw = raw.replace("target/debug/deps/printed", executable);
        let raw = if raw.contains("  left: Some(\n") {
            raw.replace("Running tests/printed.rs", "Running unittests printed.rs")
        } else {
            raw
        };
        for (source, rerun) in [
            ("src/lib.rs", "--lib"),
            ("unusual/custom.rs", "--lib"),
            ("unusual/custom.rs", "-p framing_fixture --lib"),
            ("src/bin/framing_fixture.rs", "--bin astra-reducer-fixture"),
        ] {
            let raw = raw
                .replace("unittests src/lib.rs", &format!("unittests {source}"))
                .replace("to rerun pass `--lib`", &format!("to rerun pass `{rerun}`"));
            check(&raw, &format!("same-binary {mode}"));
            check(
                &raw.replace('\n', "\r\n"),
                &format!("same-binary {mode} CRLF"),
            );
        }
    }
}

#[test]
fn interrupted_libraries_with_shared_rerun_options_keep_separate_owners() {
    for newline in ["\n", "\r\n"] {
        let raw = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/first)\n",
            "running 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n",
            "thread 'actual' panicked at src/first.rs:7:5:\nrepair first\n",
            "error: test failed, to rerun pass `--lib`\n\nCaused by:\n",
            "  process didn't exit successfully: `target/debug/deps/first` (signal: 9, SIGKILL: kill)\n",
            "     Running unittests src/lib.rs (target/debug/deps/second)\n",
            "running 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n",
            "thread 'actual' panicked at src/second.rs:9:3:\nrepair second\n",
            "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            "error: test failed, to rerun pass `--lib`\n",
        ).replace('\n', newline);
        for command in [
            "target/debug/deps/first",
            "target/debug/deps/first --test-threads=1",
            "'target/debug/deps/first' --nocapture",
            "\"target/debug/deps/first\" --nocapture",
        ] {
            let raw = raw.replace("`target/debug/deps/first`", &format!("`{command}`"));
            let summary = summarize_test_output(&raw);
            ambiguity_expectations::assert_ambiguous(
                &raw,
                &summary,
                1,
                1,
                &["actual"],
                &[
                    "src/first.rs:7:5:",
                    "src/second.rs:9:3:",
                    "repair first",
                    "repair second",
                ],
            );
            let possible = &summary
                .cargo_ambiguity
                .as_ref()
                .expect("possible following library")
                .possible_failures[0];
            assert!(possible.failure.detail.contains("src/second.rs:9:3:"));
            assert!(!possible.failure.detail.contains("src/first.rs:7:5:"));
        }
    }
}

#[test]
fn headerless_suites_cannot_borrow_a_completed_binary_for_printed_exits() {
    let raw = concat!(
        "     Running tests/previous.rs (target/debug/deps/previous)\n",
        "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored;\n",
        "running 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n",
        "Error: printed example\nerror: test failed, to rerun pass `--test previous`\n\nCaused by:\n",
        "  process didn't exit successfully: `target/debug/deps/previous` (exit status: 101)\n",
        "     Running tests/printed.rs\nrunning 1 test\ntest actual ... FAILED\n",
        "failures:\n\n---- actual stdout ----\nprinted nested details\n",
        "thread 'actual' panicked at src/lib.rs:7:5:\nREAL_REPAIR_MARKER\n",
        "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
        "error: test failed, to rerun pass `--test actual`\n",
    );
    for raw in [raw.to_owned(), raw.replacen("running 1 test\n", "", 1)] {
        check(&raw, "headerless owner");
        check(&raw.replace('\n', "\r\n"), "headerless owner CRLF");
    }
}

capture!(
    sibling_early_error_doctest_trailer,
    "sibling-early-error-doctest-trailer"
);

capture!(
    sibling_early_error_exit_status,
    "sibling-early-error-exit-status"
);

capture!(
    sibling_early_error_stderr_header,
    "sibling-early-error-stderr-header"
);

capture!(sibling_embedded_should, "sibling-embedded-should");

capture!(sibling_indented_error, "sibling-indented-error");

capture!(
    sibling_panic_body_plain_compiler_large,
    "sibling-panic-body-plain-compiler-large"
);

capture!(footer_error, "footer-error");

capture!(footer_panic, "footer-panic");

capture!(footer_message, "footer-message");

capture!(footer_compiler_large, "footer-compiler-large");

capture!(
    grid_early_error_compiler_large_footer_post_banner_quiet,
    "grid-early-error-compiler-large-footer-post-banner-quiet"
);

capture!(
    grid_early_error_compiler_large_footer_post_banner_same_target_quiet,
    "grid-early-error-compiler-large-footer-post-banner-same-target-quiet"
);

capture!(
    grid_early_error_compiler_large_footer_post_banner_same_target,
    "grid-early-error-compiler-large-footer-post-banner-same-target"
);

capture!(
    grid_early_error_compiler_large_footer_post_banner,
    "grid-early-error-compiler-large-footer-post-banner"
);

capture!(
    grid_early_error_compiler_large_footer_pre_banner_quiet,
    "grid-early-error-compiler-large-footer-pre-banner-quiet"
);

capture!(
    grid_early_error_compiler_large_footer_pre_banner_same_target_quiet,
    "grid-early-error-compiler-large-footer-pre-banner-same-target-quiet"
);

capture!(
    grid_early_error_compiler_large_footer_pre_banner_same_target,
    "grid-early-error-compiler-large-footer-pre-banner-same-target"
);

capture!(
    grid_early_error_compiler_large_footer_pre_banner,
    "grid-early-error-compiler-large-footer-pre-banner"
);

capture!(
    grid_early_error_footer_post_banner_quiet,
    "grid-early-error-footer-post-banner-quiet"
);

capture!(
    grid_early_error_footer_post_banner_same_target_quiet,
    "grid-early-error-footer-post-banner-same-target-quiet"
);

capture!(
    grid_early_error_footer_post_banner_same_target,
    "grid-early-error-footer-post-banner-same-target"
);

capture!(
    grid_early_error_footer_post_banner,
    "grid-early-error-footer-post-banner"
);

capture!(
    grid_early_error_footer_pre_banner_quiet,
    "grid-early-error-footer-pre-banner-quiet"
);

capture!(
    grid_early_error_footer_pre_banner_same_target_quiet,
    "grid-early-error-footer-pre-banner-same-target-quiet"
);

capture!(
    grid_early_error_footer_pre_banner_same_target,
    "grid-early-error-footer-pre-banner-same-target"
);

capture!(
    grid_early_error_footer_pre_banner,
    "grid-early-error-footer-pre-banner"
);

capture!(
    grid_early_panic_footer_post_banner_quiet,
    "grid-early-panic-footer-post-banner-quiet"
);

capture!(
    grid_early_panic_footer_post_banner_same_target_quiet,
    "grid-early-panic-footer-post-banner-same-target-quiet"
);

capture!(
    grid_early_panic_footer_post_banner_same_target,
    "grid-early-panic-footer-post-banner-same-target"
);

capture!(
    grid_early_panic_footer_post_banner,
    "grid-early-panic-footer-post-banner"
);

capture!(
    grid_early_panic_footer_pre_banner_quiet,
    "grid-early-panic-footer-pre-banner-quiet"
);

capture!(
    grid_early_panic_footer_pre_banner_same_target_quiet,
    "grid-early-panic-footer-pre-banner-same-target-quiet"
);

capture!(
    grid_early_panic_footer_pre_banner_same_target,
    "grid-early-panic-footer-pre-banner-same-target"
);

capture!(
    grid_early_panic_footer_pre_banner,
    "grid-early-panic-footer-pre-banner"
);

capture!(
    grid_panic_body_footer_post_banner_quiet,
    "grid-panic-body-footer-post-banner-quiet"
);

capture!(
    grid_panic_body_footer_post_banner_same_target_quiet,
    "grid-panic-body-footer-post-banner-same-target-quiet"
);

capture!(
    grid_panic_body_footer_post_banner_same_target,
    "grid-panic-body-footer-post-banner-same-target"
);

capture!(
    grid_panic_body_footer_post_banner,
    "grid-panic-body-footer-post-banner"
);

capture!(
    grid_panic_body_footer_pre_banner_quiet,
    "grid-panic-body-footer-pre-banner-quiet"
);

capture!(
    grid_panic_body_footer_pre_banner_same_target_quiet,
    "grid-panic-body-footer-pre-banner-same-target-quiet"
);

capture!(
    grid_panic_body_footer_pre_banner_same_target,
    "grid-panic-body-footer-pre-banner-same-target"
);

capture!(
    grid_panic_body_footer_pre_banner,
    "grid-panic-body-footer-pre-banner"
);

#[test]
fn partial_captures_keep_real_owners_and_available_totals() {
    for (mode, raw) in [
        (
            "combined-embedded-should-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-embedded-should-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-embedded-should-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-embedded-should-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-error-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-error-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-error-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-error-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-error-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-error-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-error-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-error-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-indented-error-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-indented-error-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-indented-error-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-indented-error-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-ordinary-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-ordinary-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-ordinary-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-ordinary-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-ordinary-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-ordinary-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-ordinary-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-ordinary-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-panic-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-panic-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-panic-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-panic-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-panic-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-panic-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-panic-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-panic-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-should-same-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-should-same-target-abort-post.raw"
            ),
        ),
        (
            "combined-should-same-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-should-same-target-abort-pre.raw"
            ),
        ),
        (
            "combined-should-wrong-target-abort-post",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-should-wrong-target-abort-post.raw"
            ),
        ),
        (
            "combined-should-wrong-target-abort-pre",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-should-wrong-target-abort-pre.raw"
            ),
        ),
        (
            "combined-embedded-should-count1",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-count1.raw"
            ),
        ),
        (
            "combined-embedded-should-count99",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-count99.raw"
            ),
        ),
        (
            "combined-embedded-should-doc",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-doc.raw"
            ),
        ),
        (
            "combined-embedded-should-none",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-none.raw"
            ),
        ),
        (
            "combined-embedded-should-running",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-embedded-should-running.raw"
            ),
        ),
        (
            "combined-error-count1",
            include_str!("fixtures/test_output_ownership_extensions/combined-error-count1.raw"),
        ),
        (
            "combined-error-count99",
            include_str!("fixtures/test_output_ownership_extensions/combined-error-count99.raw"),
        ),
        (
            "combined-error-doc",
            include_str!("fixtures/test_output_ownership_extensions/combined-error-doc.raw"),
        ),
        (
            "combined-error-none",
            include_str!("fixtures/test_output_ownership_extensions/combined-error-none.raw"),
        ),
        (
            "combined-error-running",
            include_str!("fixtures/test_output_ownership_extensions/combined-error-running.raw"),
        ),
        (
            "combined-indented-error-count1",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-count1.raw"
            ),
        ),
        (
            "combined-indented-error-count99",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-count99.raw"
            ),
        ),
        (
            "combined-indented-error-doc",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-doc.raw"
            ),
        ),
        (
            "combined-indented-error-none",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-none.raw"
            ),
        ),
        (
            "combined-indented-error-running",
            include_str!(
                "fixtures/test_output_ownership_extensions/combined-indented-error-running.raw"
            ),
        ),
        (
            "combined-ordinary-count1",
            include_str!("fixtures/test_output_ownership_extensions/combined-ordinary-count1.raw"),
        ),
        (
            "combined-ordinary-count99",
            include_str!("fixtures/test_output_ownership_extensions/combined-ordinary-count99.raw"),
        ),
        (
            "combined-ordinary-doc",
            include_str!("fixtures/test_output_ownership_extensions/combined-ordinary-doc.raw"),
        ),
        (
            "combined-ordinary-none",
            include_str!("fixtures/test_output_ownership_extensions/combined-ordinary-none.raw"),
        ),
        (
            "combined-ordinary-running",
            include_str!("fixtures/test_output_ownership_extensions/combined-ordinary-running.raw"),
        ),
        (
            "combined-panic-count1",
            include_str!("fixtures/test_output_ownership_extensions/combined-panic-count1.raw"),
        ),
        (
            "combined-panic-count99",
            include_str!("fixtures/test_output_ownership_extensions/combined-panic-count99.raw"),
        ),
        (
            "combined-panic-doc",
            include_str!("fixtures/test_output_ownership_extensions/combined-panic-doc.raw"),
        ),
        (
            "combined-panic-none",
            include_str!("fixtures/test_output_ownership_extensions/combined-panic-none.raw"),
        ),
        (
            "combined-panic-running",
            include_str!("fixtures/test_output_ownership_extensions/combined-panic-running.raw"),
        ),
        (
            "combined-should-count1",
            include_str!("fixtures/test_output_ownership_extensions/combined-should-count1.raw"),
        ),
        (
            "combined-should-count99",
            include_str!("fixtures/test_output_ownership_extensions/combined-should-count99.raw"),
        ),
        (
            "combined-should-doc",
            include_str!("fixtures/test_output_ownership_extensions/combined-should-doc.raw"),
        ),
        (
            "combined-should-none",
            include_str!("fixtures/test_output_ownership_extensions/combined-should-none.raw"),
        ),
        (
            "combined-should-running",
            include_str!("fixtures/test_output_ownership_extensions/combined-should-running.raw"),
        ),
        (
            "footer-error",
            include_str!("fixtures/test_output_ownership_extensions/footer-error.raw"),
        ),
        (
            "footer-panic",
            include_str!("fixtures/test_output_ownership_extensions/footer-panic.raw"),
        ),
        (
            "footer-message",
            include_str!("fixtures/test_output_ownership_extensions/footer-message.raw"),
        ),
        (
            "footer-compiler-large",
            include_str!("fixtures/test_output_ownership_extensions/footer-compiler-large.raw"),
        ),
        (
            "extension-ordinary",
            include_str!("fixtures/test_output_ownership_extensions/extension-ordinary.raw"),
        ),
    ] {
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            for known in [false, true] {
                let footer = format!("failures:{newline}    actual{newline}");
                let ending = if known {
                    "error: test failed, to rerun pass `--lib`"
                } else {
                    &footer
                };
                let end = raw.rfind(ending).expect("real Cargo ending");
                let partial = &raw[..end];
                if known {
                    check(partial, &format!("partial {mode}"));
                    continue;
                }
                let summary = summarize_test_output(partial);
                assert_eq!(summary.format.name(), "cargo_test");
                assert_eq!(summary.counts, None);
                assert_eq!(summary.failures.len(), 1);
                assert_eq!(summary.failures[0].name, "actual");
                if let Some(binary) = partial
                    .lines()
                    .find(|line| line.trim_start().starts_with("Running unittests "))
                {
                    assert!(summary.failures[0].detail.starts_with(binary));
                }
                let location = partial
                    .lines()
                    .find_map(|line| {
                        line.split_once("panicked at src/lib.rs:")
                            .map(|(_, rest)| format!("src/lib.rs:{rest}"))
                    })
                    .expect("real panic location");
                let rendered = render_test_run_output(
                    &summary,
                    partial,
                    &TestRunRenderContext {
                        call_id: "partial-owner",
                        exit_code: Some(101),
                        output_bytes: partial.len() as u64,
                        source_unavailable_bytes_at_least: 0,
                        capture_retained: true,
                        limit_reached: None,
                    },
                );
                let foreground = reduce_tool_output("process_exec", partial, true).text;
                let (digest, _) = task_completion_digest(partial.as_bytes(), true).expect("digest");
                assert!(rendered.lines().next().expect("header").contains(
                    if ambiguous_fixture(mode) {
                        "totals unknown"
                    } else {
                        "reports no aggregate counts"
                    }
                ));
                for view in [&foreground, &digest] {
                    let header = view.lines().next().expect("header");
                    assert!(
                        (if ambiguous_fixture(mode) {
                            header.contains("1 definite failures")
                        } else {
                            header.contains("parsed 1 failing names")
                        }) && header.contains("totals unknown"),
                        "{header}"
                    );
                }
                for view in [&summary.failures[0].detail, &rendered, &foreground, &digest] {
                    assert!(view.contains(&location));
                    assert!(view.contains("REAL_REPAIR_MARKER"));
                    assert!(!view.lines().any(|line| line.starts_with("rust:")));
                }
            }
        }
    }
}

capture!(
    combined_embedded_should_count1,
    "combined-embedded-should-count1"
);

capture!(
    combined_embedded_should_count99,
    "combined-embedded-should-count99"
);

capture!(combined_embedded_should_doc, "combined-embedded-should-doc");

capture!(
    combined_embedded_should_none,
    "combined-embedded-should-none"
);

capture!(
    combined_embedded_should_running,
    "combined-embedded-should-running"
);

capture!(combined_error_count1, "combined-error-count1");

capture!(combined_error_count99, "combined-error-count99");

capture!(combined_error_doc, "combined-error-doc");

capture!(combined_error_none, "combined-error-none");

capture!(combined_error_running, "combined-error-running");

capture!(
    combined_indented_error_count1,
    "combined-indented-error-count1"
);

capture!(
    combined_indented_error_count99,
    "combined-indented-error-count99"
);

capture!(combined_indented_error_doc, "combined-indented-error-doc");

capture!(combined_indented_error_none, "combined-indented-error-none");

capture!(
    combined_indented_error_running,
    "combined-indented-error-running"
);

capture!(combined_ordinary_count1, "combined-ordinary-count1");

capture!(combined_ordinary_count99, "combined-ordinary-count99");

capture!(combined_ordinary_doc, "combined-ordinary-doc");

capture!(combined_ordinary_none, "combined-ordinary-none");

capture!(combined_ordinary_running, "combined-ordinary-running");

capture!(combined_panic_count1, "combined-panic-count1");

capture!(combined_panic_count99, "combined-panic-count99");

capture!(combined_panic_doc, "combined-panic-doc");

capture!(combined_panic_none, "combined-panic-none");

capture!(combined_panic_running, "combined-panic-running");

capture!(combined_should_count1, "combined-should-count1");

capture!(combined_should_count99, "combined-should-count99");

capture!(combined_should_doc, "combined-should-doc");

capture!(combined_should_none, "combined-should-none");

capture!(combined_should_running, "combined-should-running");

#[test]
fn native_cargo_targets_keep_equal_names_separate() {
    for (raw, compiler_warning) in [
        (
            include_str!("fixtures/test_output_native_cargo/native-two-pretty.raw"),
            false,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-two-quiet.raw"),
            false,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-two-pretty.crlf.raw"),
            false,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-two-quiet.crlf.raw"),
            false,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-printed-two-pretty.raw"),
            true,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-printed-two-pretty.crlf.raw"),
            true,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-printed-two-quiet.raw"),
            true,
        ),
        (
            include_str!("fixtures/test_output_native_cargo/native-printed-two-quiet.crlf.raw"),
            true,
        ),
    ] {
        let summary = summarize_test_output(raw);
        let quiet = !raw
            .split("---- actual stdout ----")
            .next()
            .expect("opening")
            .contains("Running ");
        let printed = raw.contains("printed-0123456789abcdef");
        let ambiguous = quiet || printed;

        if ambiguous {
            assert_eq!(summary.counts, None);
            assert_eq!(summary.failures.len(), if quiet { 1 } else { 2 });
            assert_eq!(
                summary
                    .cargo_ambiguity
                    .as_ref()
                    .expect("framing disclosure")
                    .possible_failures
                    .len(),
                usize::from(printed)
            );
        } else {
            assert_eq!(
                summary.counts,
                Some(TestCounts {
                    passed: 0,
                    failed: 2,
                    ignored: 0
                })
            );
            assert_eq!(summary.failures.len(), 2);
        }
        if quiet {
            assert!(summary.failures[0].detail.contains("NATIVE_FIRST_REPAIR"));
            assert!(summary.failures[0].detail.contains("NATIVE_SECOND_REPAIR"));
        } else {
            for (i, marker) in ["NATIVE_FIRST_REPAIR", "NATIVE_SECOND_REPAIR"]
                .iter()
                .enumerate()
            {
                assert_eq!(summary.failures[i].name, "actual");
                assert!(summary.failures[i].detail.contains(marker));
                assert!(!summary.failures[1 - i].detail.contains(marker));
            }
        }
        let rendered = render_test_run_output(
            &summary,
            raw,
            &TestRunRenderContext {
                call_id: "native-two",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        );
        let reduced = reduce_tool_output("process_exec", raw, true);
        if compiler_warning && !ambiguous {
            assert!(reduced.savings.is_none());
            assert!(reduced.text.ends_with(raw));
            assert_eq!(
                reduce_tool_output("process_exec", &reduced.text, true).text,
                reduced.text
            );
        }
        let foreground = reduced.text;
        let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("digest");
        if ambiguous {
            for view in [&rendered, &foreground, &digest] {
                assert!(view.contains("totals and Cargo run count are unknown"));
                assert!(view.contains("task_output"));
                if printed {
                    assert!(view.contains("possible failure: actual"));
                }
                if compiler_warning {
                    assert!(view.contains("function `printed` is never used"));
                    if quiet {
                        assert!(
                            view.contains("rustc total unknown"),
                            "quiet output has no warning tally"
                        );
                    }
                }
            }
        } else {
            assert_eq!(
                rendered.lines().next().expect("header"),
                "test_run summary (format=cargo_test): 0 passed, 2 failed, 0 ignored"
            );
            for view in [&foreground, &digest] {
                let totals = "cargo test: 2 failed, 0 passed, 0 ignored";
                if compiler_warning {
                    assert!(view.lines().any(|line| line.starts_with(totals)));
                    assert!(view.contains("function `printed` is never used"));
                } else {
                    assert!(view.lines().next().expect("header").starts_with(totals));
                }
            }
        }
        for view in [&rendered, &foreground, &digest] {
            for marker in [
                "NATIVE_FIRST_REPAIR",
                "NATIVE_SECOND_REPAIR",
                "src/lib.rs:2:15:",
                "tests/second.rs:2:15:",
            ] {
                assert!(view.contains(marker), "{marker}: {view}");
            }
            assert!(!view.lines().any(|line| {
                line.starts_with("rust:")
                    && if ambiguous && compiler_warning {
                        !line.starts_with("rust: 0 errors,")
                    } else {
                        !compiler_warning || line.contains(" error")
                    }
            }));
        }
    }
}

capture!(
    combined_embedded_should_same_target_abort_post,
    "combined-embedded-should-same-target-abort-post"
);

capture!(
    combined_embedded_should_same_target_abort_pre,
    "combined-embedded-should-same-target-abort-pre"
);

capture!(
    combined_embedded_should_wrong_target_abort_post,
    "combined-embedded-should-wrong-target-abort-post"
);

capture!(
    combined_embedded_should_wrong_target_abort_pre,
    "combined-embedded-should-wrong-target-abort-pre"
);

capture!(
    combined_error_same_target_abort_post,
    "combined-error-same-target-abort-post"
);

capture!(
    combined_error_same_target_abort_pre,
    "combined-error-same-target-abort-pre"
);

capture!(
    combined_error_wrong_target_abort_post,
    "combined-error-wrong-target-abort-post"
);

capture!(
    combined_error_wrong_target_abort_pre,
    "combined-error-wrong-target-abort-pre"
);

capture!(
    combined_indented_error_same_target_abort_post,
    "combined-indented-error-same-target-abort-post"
);

capture!(
    combined_indented_error_same_target_abort_pre,
    "combined-indented-error-same-target-abort-pre"
);

capture!(
    combined_indented_error_wrong_target_abort_post,
    "combined-indented-error-wrong-target-abort-post"
);

capture!(
    combined_indented_error_wrong_target_abort_pre,
    "combined-indented-error-wrong-target-abort-pre"
);

capture!(
    combined_ordinary_same_target_abort_post,
    "combined-ordinary-same-target-abort-post"
);

capture!(
    combined_ordinary_same_target_abort_pre,
    "combined-ordinary-same-target-abort-pre"
);

capture!(
    combined_ordinary_wrong_target_abort_post,
    "combined-ordinary-wrong-target-abort-post"
);

capture!(
    combined_ordinary_wrong_target_abort_pre,
    "combined-ordinary-wrong-target-abort-pre"
);

capture!(
    combined_panic_same_target_abort_post,
    "combined-panic-same-target-abort-post"
);

capture!(
    combined_panic_same_target_abort_pre,
    "combined-panic-same-target-abort-pre"
);

capture!(
    combined_panic_wrong_target_abort_post,
    "combined-panic-wrong-target-abort-post"
);

capture!(
    combined_panic_wrong_target_abort_pre,
    "combined-panic-wrong-target-abort-pre"
);

capture!(
    combined_should_same_target_abort_post,
    "combined-should-same-target-abort-post"
);

capture!(
    combined_should_same_target_abort_pre,
    "combined-should-same-target-abort-pre"
);

capture!(
    combined_should_wrong_target_abort_post,
    "combined-should-wrong-target-abort-post"
);

capture!(
    combined_should_wrong_target_abort_pre,
    "combined-should-wrong-target-abort-pre"
);
