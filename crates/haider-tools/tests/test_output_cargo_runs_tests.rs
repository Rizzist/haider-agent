#![allow(clippy::expect_used)]
use haider_tools::{
    TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};

fn check(raw: &str, passed: u64, failed: u64) {
    let summary = summarize_test_output(raw);
    assert_eq!(
        summary.counts,
        Some(TestCounts {
            passed,
            failed,
            ignored: 0
        }),
        "every completed Cargo run counts"
    );
    assert_eq!(
        summary.failures.len(),
        failed as usize,
        "each failure owner stays separate"
    );
    let rendered = render_test_run_output(
        &summary,
        raw,
        &TestRunRenderContext {
            call_id: "cargo-runs",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    let foreground = reduce_tool_output("process_exec", raw, true).text;
    let (background, _) = task_completion_digest(raw.as_bytes(), true).expect("digest");
    assert!(
        rendered
            .lines()
            .next()
            .expect("header")
            .contains(&format!("{passed} passed, {failed} failed, 0 ignored"))
    );
    for view in [&foreground, &background] {
        let totals = format!("cargo test: {failed} failed, {passed} passed, 0 ignored");
        let real_warning = raw.contains("warning: function `unused_warning`");
        assert!(
            if real_warning {
                view.lines().any(|line| line.starts_with(&totals))
            } else {
                view.lines().next().expect("header").starts_with(&totals)
            },
            "failure count: {view}"
        );
        assert!(
            !view
                .lines()
                .any(|line| line.starts_with("rust:") && !line.starts_with("rust: 0 errors")),
            "printed text is not a compiler count"
        );
    }
    if failed == 1
        && raw.len() > 65536
        && let Some(panic) = raw.lines().rfind(|line| {
            line.starts_with("thread '")
                && line.contains(" panicked at ")
                && !line.contains("printed.rs:")
        })
    {
        let owner = &summary.failures.first().expect("failure owner").name;
        for view in [&foreground, &background] {
            assert!(
                view.contains(&format!("test {owner} ... FAILED\n{panic}")),
                "the failure owner's panic must be primary"
            );
        }
    }
    if failed == 1 {
        let owner = &summary.failures.first().expect("failure owner").name;
        let actual_panic = raw.lines().any(|line| {
            line.starts_with("thread '")
                && line.contains(" panicked at ")
                && !line.contains("printed.rs:")
        });
        let report = if owner.ends_with(" - should panic") {
            raw.lines().rfind(|line| {
                line.starts_with("note: test did not panic as expected")
                    && !line.contains("printed.rs:")
            })
        } else if !actual_panic {
            raw.lines()
                .rfind(|line| line.starts_with("Error:") && line.contains("REAL_REPAIR_MARKER"))
        } else {
            None
        };
        if let Some(report) = report {
            assert!(summary.failures[0].detail.contains(report));
            for view in [&rendered, &foreground, &background] {
                assert!(view.contains(report), "libtest's real repair report");
            }
            if raw.len() > 65536 {
                for view in [&foreground, &background] {
                    assert!(
                        view.contains(&format!("test {owner} ... FAILED\n{report}")),
                        "libtest's real report must be primary"
                    );
                }
            }
        }
    }
    if raw.contains("EXPECTED_REPAIR_SUBSTRING") {
        assert!(
            summary.failures[0]
                .detail
                .contains("EXPECTED_REPAIR_SUBSTRING")
        );
        for view in [&rendered, &foreground, &background] {
            assert!(view.contains("EXPECTED_REPAIR_SUBSTRING"));
        }
    }
    let mut markers: Vec<_> = raw
        .lines()
        .filter(|line| {
            line.starts_with("REAL_REPAIR_MARKER")
                || line.starts_with("Error:") && line.contains("REAL_REPAIR_MARKER")
                || *line == "SECOND_TARGET_REPAIR"
                || *line == "DOCTEST_REPAIR"
        })
        .collect();
    let marker_count = markers.len();
    markers.sort_unstable();
    markers.dedup();
    for failure in &summary.failures {
        let owned = markers
            .iter()
            .filter(|marker| failure.detail.contains(**marker))
            .count();
        assert!(
            owned <= 1,
            "separate Cargo runs must not share failure detail"
        );
        if marker_count == failed as usize {
            assert_eq!(owned, 1, "each real failure keeps its own repair message");
        }
    }
    for marker in raw.lines().filter(|line| {
        line.starts_with("REAL_REPAIR_MARKER")
            || line.starts_with("Error:") && line.contains("REAL_REPAIR_MARKER")
            || *line == "SECOND_TARGET_REPAIR"
            || *line == "DOCTEST_REPAIR"
    }) {
        assert!(
            summary
                .failures
                .iter()
                .any(|failure| failure.detail.contains(marker)),
            "summary repair message {marker}"
        );
        for view in [&rendered, &foreground, &background] {
            assert!(view.contains(marker), "repair message {marker}");
        }
    }
    for location in raw.lines().filter_map(|line| {
        line.split_once("panicked at ")
            .and_then(|(_, rest)| rest.contains("src/lib.rs:").then(|| rest.to_owned()))
    }) {
        assert!(
            summary
                .failures
                .iter()
                .any(|failure| failure.detail.contains(&location)),
            "summary real location {location}"
        );
        for view in [&rendered, &foreground, &background] {
            assert!(view.contains(&location), "real location {location}");
        }
    }
}
macro_rules! capture {
    ($test:ident, $name:literal, $passed:literal, $failed:literal) => {
        #[test]
        fn $test() {
            check(
                include_str!(concat!("fixtures/test_output_cargo_runs/", $name, ".raw")),
                $passed,
                $failed,
            );
            check(
                include_str!(concat!(
                    "fixtures/test_output_cargo_runs/",
                    $name,
                    "-crlf.raw"
                )),
                $passed,
                $failed,
            );
        }
    };
}
capture!(repeat_fail_fail, "fresh-repeat-fail-fail", 0, 2);
capture!(repeat_large, "fresh-repeat-large", 0, 2);
capture!(
    repeat_different_feature,
    "fresh-repeat-different-feature",
    0,
    2
);
capture!(repeat_quiet, "fresh-repeat-quiet", 0, 2);
capture!(repeat_fail_pass, "fresh-repeat-fail-pass", 1, 1);
capture!(repeat_pass_fail, "fresh-repeat-pass-fail", 1, 1);
capture!(many_panics_large, "fresh-many-panics-large", 0, 1);
capture!(
    many_sibling_panics_large,
    "fresh-many-sibling-panics-large",
    0,
    1
);
capture!(large, "fresh-large", 0, 1);
capture!(plain, "fresh-plain", 0, 1);
capture!(doctest, "fresh-doctest", 0, 1);
capture!(exit_status, "fresh-exit-status", 0, 1);
capture!(stderr, "fresh-stderr", 0, 1);
capture!(indented, "fresh-indented", 0, 1);
capture!(embedded_should, "fresh-embedded-should", 0, 1);
capture!(panic_plain_compiler, "fresh-panic-plain-compiler", 0, 1);
capture!(different_targets, "followup-different-targets", 0, 2);
capture!(three_runs, "followup-three-runs", 0, 3);
capture!(different_names, "followup-different-names", 0, 2);
capture!(single_multi_target, "followup-single-multi-target", 0, 2);
capture!(
    sibling_many_panics_stderr_large,
    "sibling-many-panics-stderr-large",
    0,
    1
);
capture!(
    sibling_many_panics_numeric_large,
    "sibling-many-panics-numeric-large",
    0,
    1
);
capture!(sibling_many_errors_large, "sibling-many-errors-large", 0, 1);
capture!(sibling_shell_loop, "sibling-shell-loop", 0, 2);
capture!(sibling_passing_between, "sibling-passing-between", 1, 2);
capture!(sibling_package_loop, "sibling-package-loop", 0, 2);
capture!(sibling_workspace_loop, "sibling-workspace-loop", 0, 4);
capture!(sibling_doctest_loop, "sibling-doctest-loop", 0, 2);
capture!(sibling_shell_preamble, "sibling-shell-preamble", 0, 2);
capture!(sibling_cached_warning, "sibling-cached-warning", 0, 2);
capture!(
    sibling_single_target_report,
    "sibling-single-target-report",
    0,
    2
);
capture!(
    sibling_panic_message_other,
    "sibling-panic-message-other",
    0,
    1
);
capture!(
    sibling_workspace_printed_libraries,
    "sibling-workspace-printed-libraries",
    0,
    2
);

#[test]
fn ordinary_repair_context_keeps_source_order() {
    let raw =
        include_str!("fixtures/test_output_ownership_extensions/extension-ordinary-large.raw");
    for (raw, expected) in [
        (
            raw.to_owned(),
            include_str!("fixtures/test_output_cargo_runs/ordinary-large.digest.txt"),
        ),
        (
            raw.replace('\n', "\r\n"),
            include_str!("fixtures/test_output_cargo_runs/ordinary-large-crlf.digest.txt"),
        ),
    ] {
        let (digest, _) = task_completion_digest(raw.as_bytes(), true).expect("digest");
        assert_eq!(
            digest, expected,
            "ordinary repair context keeps its exact order"
        );
    }
}

capture!(
    sibling_printed_completed_run,
    "sibling-printed-completed-run",
    0,
    1
);

capture!(
    sibling_suppressed_panic_loop,
    "sibling-suppressed-panic-loop",
    0,
    2
);

capture!(
    sibling_result_error_partial_footer,
    "sibling-result-error-partial-footer",
    0,
    1
);

#[test]
fn legacy_result_error_preserves_owner_after_printed_partial_ending() {
    let raw =
        include_str!("fixtures/test_output_cargo_runs/sibling-result-error-partial-footer.raw");
    let executable = raw
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("Running ")?
                .rsplit_once(" (")?
                .1
                .strip_suffix(')')
        })
        .expect("compiled test binary");
    let legacy = raw
        .lines()
        .filter(|line| {
            !line.trim_start().starts_with("Compiling ")
                && !line.trim_start().starts_with("Finished `test` profile")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(executable, "target/debug/deps/legacy_owner");
    for raw in [legacy.clone(), legacy.replace('\n', "\r\n")] {
        check(&raw, 0, 1);
    }
}

capture!(sibling_target_row_noise, "sibling-target-row-noise", 0, 2);

capture!(
    sibling_cached_release_features,
    "sibling-cached-release-features",
    0,
    2
);
capture!(
    sibling_cached_custom_features,
    "sibling-cached-custom-features",
    0,
    2
);

capture!(
    sibling_doctest_panics_large,
    "sibling-doctest-panics-large",
    0,
    1
);
capture!(
    sibling_missing_panic_large,
    "sibling-missing-panic-large",
    0,
    1
);
capture!(
    sibling_result_error_large,
    "sibling-result-error-large",
    0,
    1
);

capture!(
    sibling_doctest_missing_panic_large,
    "sibling-doctest-missing-panic-large",
    0,
    1
);
capture!(sibling_wrong_panic_large, "sibling-wrong-panic-large", 0, 1);
capture!(
    sibling_panic_message_error,
    "sibling-panic-message-error",
    0,
    1
);
capture!(
    sibling_quoted_panic_after_owner,
    "sibling-quoted-panic-after-owner",
    0,
    1
);
capture!(
    sibling_workspace_blank_ending,
    "sibling-workspace-blank-ending",
    0,
    2
);

capture!(
    sibling_printed_blank_completed_run,
    "sibling-printed-blank-completed-run",
    0,
    1
);

capture!(
    sibling_quiet_doctest_panics_large,
    "sibling-quiet-doctest-panics-large",
    0,
    1
);
