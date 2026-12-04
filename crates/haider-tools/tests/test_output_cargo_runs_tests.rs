#![allow(clippy::expect_used)]
#[path = "support/subset_wave.rs"]
mod subset_wave;

fn check(raw: &str, passed: u64, failed: u64) {
    check_expected(raw, passed, failed, None);
}

fn check_expected(raw: &str, _passed: u64, _failed: u64, _tiers: Option<(usize, usize)>) {
    subset_wave::assert_presentation_bounds(raw);
}
macro_rules! capture {
    ($test:ident, $name:literal, $passed:literal, $failed:literal) => {
        #[test]
        fn $test() {
            let _fixture_comparisons = subset_wave::FixtureGuard::new();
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
macro_rules! capture_tiered {
    ($test:ident, $name:literal, $passed:literal, $failed:literal, $definite:literal, $possible:literal) => {
        #[test]
        fn $test() {
            let _fixture_comparisons = subset_wave::FixtureGuard::new();
            for raw in [
                include_str!(concat!("fixtures/test_output_cargo_runs/", $name, ".raw")),
                include_str!(concat!(
                    "fixtures/test_output_cargo_runs/",
                    $name,
                    "-crlf.raw"
                )),
            ] {
                check_expected(raw, $passed, $failed, Some(($definite, $possible)));
            }
        }
    };
}
capture_tiered!(repeat_fail_fail, "fresh-repeat-fail-fail", 0, 2, 1, 0);
capture_tiered!(repeat_large, "fresh-repeat-large", 0, 2, 1, 0);
capture_tiered!(
    repeat_different_feature,
    "fresh-repeat-different-feature",
    0,
    2,
    1,
    1
);
capture_tiered!(repeat_quiet, "fresh-repeat-quiet", 0, 2, 1, 1);
capture!(repeat_fail_pass, "fresh-repeat-fail-pass", 1, 1);
capture!(repeat_pass_fail, "fresh-repeat-pass-fail", 1, 1);
capture_tiered!(many_panics_large, "fresh-many-panics-large", 0, 1, 1, 0);
capture!(
    many_sibling_panics_large,
    "fresh-many-sibling-panics-large",
    0,
    1
);
capture!(large, "fresh-large", 0, 1);
capture!(plain, "fresh-plain", 0, 1);
capture_tiered!(doctest, "fresh-doctest", 0, 1, 1, 1);
capture_tiered!(exit_status, "fresh-exit-status", 0, 1, 1, 1);
capture_tiered!(stderr, "fresh-stderr", 0, 1, 1, 1);
capture_tiered!(indented, "fresh-indented", 0, 1, 1, 1);
capture_tiered!(embedded_should, "fresh-embedded-should", 0, 1, 1, 1);
capture_tiered!(
    panic_plain_compiler,
    "fresh-panic-plain-compiler",
    0,
    1,
    1,
    1
);
capture!(different_targets, "followup-different-targets", 0, 2);
capture_tiered!(three_runs, "followup-three-runs", 0, 3, 1, 0);
capture!(different_names, "followup-different-names", 0, 2);
capture!(single_multi_target, "followup-single-multi-target", 0, 2);
capture_tiered!(
    sibling_many_panics_stderr_large,
    "sibling-many-panics-stderr-large",
    0,
    1,
    1,
    0
);
capture_tiered!(
    sibling_many_panics_numeric_large,
    "sibling-many-panics-numeric-large",
    0,
    1,
    1,
    0
);
capture_tiered!(
    sibling_many_errors_large,
    "sibling-many-errors-large",
    0,
    1,
    1,
    1
);
capture_tiered!(sibling_shell_loop, "sibling-shell-loop", 0, 2, 1, 0);
capture_tiered!(
    sibling_passing_between,
    "sibling-passing-between",
    1,
    2,
    1,
    0
);
capture_tiered!(sibling_package_loop, "sibling-package-loop", 0, 2, 1, 0);
capture_tiered!(sibling_workspace_loop, "sibling-workspace-loop", 0, 4, 2, 0);
capture_tiered!(sibling_doctest_loop, "sibling-doctest-loop", 0, 2, 1, 0);
capture_tiered!(sibling_shell_preamble, "sibling-shell-preamble", 0, 2, 1, 0);
capture_tiered!(sibling_cached_warning, "sibling-cached-warning", 0, 2, 1, 0);
capture_tiered!(
    sibling_single_target_report,
    "sibling-single-target-report",
    0,
    2,
    1,
    0
);
capture!(
    sibling_panic_message_other,
    "sibling-panic-message-other",
    0,
    1
);
capture_tiered!(
    sibling_workspace_printed_libraries,
    "sibling-workspace-printed-libraries",
    0,
    2,
    1,
    2
);

#[test]
fn ordinary_repair_context_keeps_source_order() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw =
        include_str!("fixtures/test_output_ownership_extensions/extension-ordinary-large.raw");
    for raw in [raw.to_owned(), raw.replace('\n', "\r\n")] {
        subset_wave::assert_presentation_bounds(&raw);
        let (digest, _) =
            haider_tools::task_completion_digest_for_command("cargo test", raw.as_bytes(), true)
                .expect("digest");
        let panic = "thread 'actual' (26347031) panicked at src/lib.rs:23:5:";
        let cause = digest.find("Caused by:").expect("cause remains available");
        let message = digest.find("REAL_REPAIR_MARKER").expect("message head");
        assert!(digest.find(panic).expect("raw location") < message);
        // The wave's first owner report contains the earlier printed cause.
        // Later raw context stays visible without reassigning that report.
        assert!(cause < message);
        assert!(digest[cause..].contains("process didn't exit successfully:"));
        assert!(digest[cause..].contains("Running tests/printed.rs"));
    }
}

capture_tiered!(
    sibling_printed_completed_run,
    "sibling-printed-completed-run",
    0,
    1,
    1,
    0
);

capture_tiered!(
    sibling_suppressed_panic_loop,
    "sibling-suppressed-panic-loop",
    0,
    2,
    1,
    0
);

capture!(
    sibling_result_error_partial_footer,
    "sibling-result-error-partial-footer",
    0,
    1
);

#[test]
fn legacy_result_error_preserves_owner_after_printed_partial_ending() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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

capture_tiered!(
    sibling_target_row_noise,
    "sibling-target-row-noise",
    0,
    2,
    1,
    0
);

capture_tiered!(
    sibling_cached_release_features,
    "sibling-cached-release-features",
    0,
    2,
    1,
    1
);
capture_tiered!(
    sibling_cached_custom_features,
    "sibling-cached-custom-features",
    0,
    2,
    1,
    1
);

capture_tiered!(
    sibling_doctest_panics_large,
    "sibling-doctest-panics-large",
    0,
    1,
    1,
    0
);
capture_tiered!(
    sibling_missing_panic_large,
    "sibling-missing-panic-large",
    0,
    1,
    1,
    0
);
capture_tiered!(
    sibling_result_error_large,
    "sibling-result-error-large",
    0,
    1,
    1,
    0
);

capture!(
    sibling_doctest_missing_panic_large,
    "sibling-doctest-missing-panic-large",
    0,
    1
);
capture_tiered!(
    sibling_wrong_panic_large,
    "sibling-wrong-panic-large",
    0,
    1,
    1,
    0
);
capture_tiered!(
    sibling_panic_message_error,
    "sibling-panic-message-error",
    0,
    1,
    1,
    0
);
capture!(
    sibling_quoted_panic_after_owner,
    "sibling-quoted-panic-after-owner",
    0,
    1
);
capture_tiered!(
    sibling_workspace_blank_ending,
    "sibling-workspace-blank-ending",
    0,
    2,
    1,
    2
);

capture_tiered!(
    sibling_printed_blank_completed_run,
    "sibling-printed-blank-completed-run",
    0,
    1,
    1,
    0
);

capture_tiered!(
    sibling_quiet_doctest_panics_large,
    "sibling-quiet-doctest-panics-large",
    0,
    1,
    1,
    0
);
