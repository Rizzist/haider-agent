#[path = "support/subset_wave.rs"]
mod subset_wave;

#[cfg(test)]
#[allow(clippy::expect_used)]
mod restored_parser_slots {
    use super::subset_wave;

    #[test]
    fn completed_cargo_runs_keep_independent_parsed_failures() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        for raw in [
            include_str!("fixtures/test_output_cargo_runs/fresh-repeat-fail-fail.raw"),
            include_str!("fixtures/test_output_cargo_runs/fresh-repeat-different-feature.raw"),
            include_str!("fixtures/test_output_cargo_runs/fresh-repeat-fail-fail-crlf.raw"),
            include_str!("fixtures/test_output_cargo_runs/fresh-repeat-different-feature-crlf.raw"),
            include_str!("fixtures/test_output_cargo_runs/sibling-cached-release-features.raw"),
            include_str!(
                "fixtures/test_output_cargo_runs/sibling-cached-release-features-crlf.raw"
            ),
            include_str!("fixtures/test_output_cargo_runs/sibling-cached-custom-features.raw"),
            include_str!("fixtures/test_output_cargo_runs/sibling-cached-custom-features-crlf.raw"),
        ] {
            subset_wave::assert_presentation_bounds(raw);
        }
    }

    #[test]
    fn completed_workspace_runs_keep_independent_parsed_failures() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        for raw in [
            include_str!("fixtures/test_output_cargo_runs/sibling-workspace-blank-ending.raw"),
            include_str!("fixtures/test_output_cargo_runs/sibling-workspace-blank-ending-crlf.raw"),
        ] {
            subset_wave::assert_presentation_bounds(raw);
        }
    }

    #[test]
    fn selected_failure_reports_preserve_their_ending_and_repair_context() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        for (_label, raw, _headerless) in [
            (
                "completed before headerless",
                include_str!(
                    "fixtures/test_output_selected_framing/completed-before-headerless.raw"
                ),
                true,
            ),
            (
                "pending container",
                include_str!("fixtures/test_output_selected_framing/pending-container.raw"),
                false,
            ),
            (
                "printed abort",
                include_str!("fixtures/test_output_selected_framing/printed-abort.raw"),
                false,
            ),
            (
                "returning footer",
                include_str!("fixtures/test_output_selected_framing/returning-footer.raw"),
                false,
            ),
            (
                "returning inventory",
                include_str!("fixtures/test_output_selected_framing/returning-inventory.raw"),
                false,
            ),
            (
                "terminal tally",
                include_str!("fixtures/test_output_selected_framing/terminal-tally.raw"),
                false,
            ),
            (
                "printed blank ending",
                include_str!(
                    "fixtures/test_output_cargo_runs/sibling-printed-blank-completed-run.raw"
                ),
                false,
            ),
            (
                "printed unseparated ending",
                include_str!("fixtures/test_output_cargo_runs/sibling-printed-completed-run.raw"),
                false,
            ),
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = raw.replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }

    #[test]
    fn a_headerless_report_does_not_reopen_the_completed_report() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        let raw =
            include_str!("fixtures/test_output_selected_framing/headerless-after-completed.raw");
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }

    #[test]
    fn later_binary_reports_keep_their_own_repair_context() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        let raw = include_str!("fixtures/test_output_selected_framing/later-binary-reports.raw");
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }

    #[test]
    fn definite_failure_index_obeys_caps_and_exact_omission_counts() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        let raw = include_str!("fixtures/test_output_ambiguity/300-possible-failures.raw");
        subset_wave::assert_presentation_bounds(raw);
        subset_wave::assert_caps(raw);
    }

    #[test]
    fn quoted_test_output_keeps_the_shared_ownership_mask() {
        let _fixture_comparisons = subset_wave::FixtureGuard::new();

        let raw = include_str!("fixtures/test_output_ownership/quoted.raw");
        subset_wave::assert_presentation_bounds(raw);
    }
}
