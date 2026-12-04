#![allow(clippy::expect_used)]
use crate::subset_wave;

#[test]
fn printed_run_has_one_definite_identity_and_discloses_unknown_totals() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for raw in [
        include_str!("../fixtures/test_output_ambiguity/printed-two-blank-finished.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-start.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-middle.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-end.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-stderr-start.raw"),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
}

#[test]
fn printed_binary_is_possible_in_every_presentation() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = include_str!("../fixtures/test_output_ambiguity/class-different-binary.raw");
    subset_wave::assert_presentation_bounds(raw);
}

#[test]
fn competing_panic_reports_keep_real_repair_and_first_and_last_candidates() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for raw in [
        include_str!("../fixtures/test_output_ambiguity/class-large-message-panics.raw"),
        include_str!("../fixtures/test_output_ambiguity/final-numeric-panic.raw"),
        include_str!("../fixtures/test_output_ambiguity/final-stderr-prefix.raw"),
    ] {
        for newline in ["\n", "\r\n"] {
            let raw = raw.replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    let base = include_str!("../fixtures/test_output_ambiguity/class-large-message-panics.raw");
    let with_error = base.replacen(
        "---- actual stdout ----\n",
        "---- actual stdout ----\nError: printed prelude\nprinted error context\n",
        1,
    );
    for newline in ["\n", "\r\n"] {
        let raw = with_error.replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
    }
    let nested = include_str!("../fixtures/test_output_ambiguity/own-nested.raw");
    subset_wave::assert_presentation_bounds(nested);
    let unidentifiable = include_str!("../fixtures/test_output_ambiguity/own-unidentifiable.raw");
    subset_wave::assert_presentation_bounds(unidentifiable);
    for raw in [
        include_str!("../fixtures/test_output_ambiguity/own-doctest.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-doctest-quiet.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-between-real-runs.raw"),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
    let native = include_str!("../fixtures/test_output_ambiguity/own-native-doctest-name.raw");
    let native_crlf =
        include_str!("../fixtures/test_output_ambiguity/own-native-doctest-name-crlf.raw");
    let quiet_doc = native
        .lines()
        .map(|line| {
            if line.starts_with("thread '") && line.contains(" dynamic.rs:7:5:") {
                line.replacen("src/lib.rs - review (line 7)", "main", 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replacen("thread '", "\nthread '", 1);
    let native_with_main_examples = native
        .lines()
        .map(|line| {
            if line.starts_with("thread '") && !line.contains(" dynamic.rs:7:5:") {
                line.replacen("src/lib.rs - review (line 7)", "main", 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replacen("thread '", "\nthread '", 1);
    for raw in [
        native,
        native_crlf,
        quiet_doc.as_str(),
        native_with_main_examples.as_str(),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
}
