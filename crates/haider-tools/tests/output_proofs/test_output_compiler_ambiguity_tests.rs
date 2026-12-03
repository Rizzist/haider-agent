#![allow(clippy::expect_used)]
use crate::subset_wave;
use haider_tools::{
    TestRunRenderContext, reduce_command_output, render_test_run_output, summarize_test_output,
    task_completion_digest_for_command,
};
use std::path::Path;

const VIEWS: [&str; 3] = ["foreground", "digest", "test-run"];

fn views(raw: &str) -> [String; 3] {
    views_for_command("cargo test", raw)
}

fn views_for_command(command: &str, raw: &str) -> [String; 3] {
    let summary = summarize_test_output(raw);
    [
        reduce_command_output(
            "process_exec",
            command,
            raw,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        )
        .text,
        task_completion_digest_for_command(command, raw.as_bytes(), true)
            .expect("digest")
            .0,
        render_test_run_output(
            &summary,
            raw,
            &TestRunRenderContext {
                call_id: "compiler-ambiguity",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
    ]
}

fn compare_wave(actual: &[String; 3], expected: &serde_json::Value, name: &str) -> usize {
    let mut compared = 0;
    for (view, actual) in VIEWS.iter().zip(actual) {
        for marker in expected[view].as_array().expect("compiler identities") {
            let marker = marker.as_str().expect("compiler identity");
            assert!(
                actual.contains(marker),
                "wave compiler identity lost: {name} {view}: {marker}\n{actual}"
            );
            compared += 1;
        }
    }
    compared
}

#[test]
fn stored_wave_compiler_differential_covers_all_captures_and_views() {
    stored_wave_compiler_differential_covers_all_captures_and_views_proof(false);
}
#[test]
#[ignore = "heavy: every native corpus capture through every view"]
fn stored_wave_compiler_differential_covers_all_captures_and_views_heavy() {
    stored_wave_compiler_differential_covers_all_captures_and_views_proof(true);
}
fn stored_wave_compiler_differential_covers_all_captures_and_views_proof(exhaustive: bool) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let rows: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/test_output_compiler_ambiguity/wave-compiler-identities.json"
    ))
    .expect("wave compiler expectations");
    let all = rows.as_array().expect("captures");
    let mut selected = subset_wave::sample_rows(all.clone(), &fixtures, exhaustive);
    if !exhaustive
        && let Some(positive) = all.iter().find(|row| {
            VIEWS.iter().any(|view| {
                row["views"][view]
                    .as_array()
                    .is_some_and(|markers| !markers.is_empty())
            })
        })
        && !selected.iter().any(|row| row["raw"] == positive["raw"])
    {
        selected.push(positive.clone());
    }
    let expected: usize = selected
        .iter()
        .map(|row| {
            VIEWS
                .iter()
                .map(|view| row["views"][view].as_array().expect("markers").len())
                .sum::<usize>()
        })
        .sum();
    let mut compared = 0;
    for row in &selected {
        let name = row["raw"].as_str().expect("capture path");
        let raw = std::fs::read_to_string(fixtures.join(name)).expect("capture");
        compared += compare_wave(&views(&raw), &row["views"], name);
    }
    assert_eq!(rows.as_array().expect("captures").len(), 307);
    assert_eq!(
        compared, expected,
        "every selected compiler identity must be compared"
    );
    assert!(compared > 0);
    if exhaustive {
        assert_eq!(
            compared, 278,
            "every stored compiler identity must be compared"
        );
    }
}

#[test]
fn differential_detects_a_missing_compiler_identity_on_each_view() {
    // In particular, omitting the public test_run comparison must fail here.
    for missing_view in VIEWS {
        let expected = serde_json::json!({"foreground": ["error[E0308]"], "digest": ["error[E0308]"], "test-run": ["error[E0308]"]});
        let actual = VIEWS.map(|view| {
            if view == missing_view {
                String::new()
            } else {
                "error[E0308]".to_owned()
            }
        });
        assert!(
            std::panic::catch_unwind(|| compare_wave(&actual, &expected, "missing view")).is_err(),
            "missing comparison for {missing_view}"
        );
    }
}

#[test]
fn later_compiler_failures_survive_ambiguous_tests_in_every_view() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    let mut captures = 0;
    for name in [
        "double-doc-build",
        "double-test-build",
        "double-test-clippy",
        "large-printed-build",
        "large-printed-clippy",
        "printed-pass-build",
        "printed-test-build",
        "printed-test-check",
    ] {
        for suffix in ["", "-crlf"] {
            let raw = std::fs::read_to_string(fixtures.join(format!("{name}{suffix}.raw")))
                .expect("real Cargo capture");
            subset_wave::assert_presentation_bounds(&raw);
            for (view, text) in VIEWS.iter().zip(views(&raw)) {
                let (code, location) = if name.ends_with("clippy") {
                    (
                        "error: equality checks against true are unnecessary",
                        "src/lib.rs:8:44",
                    )
                } else {
                    ("error[E0308]", "src/lib.rs:6:24")
                };
                assert!(
                    text.contains(code),
                    "{name}{suffix} {view}: compiler headline\n{text}"
                );
                assert!(
                    text.contains(location),
                    "{name}{suffix} {view}: compiler location"
                );
                assert!(
                    text.contains("could not compile") && text.contains("1 previous error"),
                    "{name}{suffix} {view}: compiler total"
                );
                assert!(
                    !text.contains("possible compiler failure"),
                    "Cargo-level failure is definite: {name} {view}"
                );
            }
            captures += 1;
        }
    }
    assert_eq!(captures, 16);
}

#[test]
fn source_derived_cargo_positions_preserve_later_compiler_failures() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for (name, markers) in [
        (
            "sibling-between-suites",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-passing-first",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-package-loop",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-workspace-loop",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-cached-profile",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-release-profile",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-custom-profile",
            vec!["error[E0308]", "src/lib.rs:2:24", "could not compile"],
        ),
        (
            "sibling-linker-error",
            vec!["error: linking with", "could not compile"],
        ),
        (
            "sibling-build-script-error",
            vec![
                "error: failed to run custom build command",
                "R20_BUILD_SCRIPT_REPAIR",
            ],
        ),
        (
            "sibling-later-warning-total",
            vec![
                "error[E0308]",
                "src/lib.rs:2:24",
                "could not compile",
                "warning:",
            ],
        ),
        (
            "sibling-interrupted-compile",
            vec!["error[E0308]", "src/lib.rs:2:24", "R20_TYPE_REPAIR"],
        ),
    ] {
        for suffix in ["", "-crlf"] {
            let raw = std::fs::read_to_string(fixtures.join(format!("{name}{suffix}.raw")))
                .expect("real Cargo sibling");
            subset_wave::assert_presentation_bounds(&raw);
            for (view, text) in VIEWS.iter().zip(views(&raw)) {
                for marker in &markers {
                    assert!(
                        text.contains(marker),
                        "{name}{suffix} {view}: {marker}\n{text}"
                    );
                }
                if raw.len() > 65536 {
                    assert!(text.contains("task_output"), "{name} {view}: paging hint");
                }
            }
        }
    }
}

#[test]
fn ambiguous_compiler_region_is_possible_and_never_in_definite_counts() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw = std::fs::read_to_string(
            fixtures.join(format!("sibling-possible-compiler{suffix}.raw")),
        )
        .expect("printed closing inventory and compiler block");
        subset_wave::assert_presentation_bounds(&raw);
    }
    for raw in [
        include_str!(
            "../fixtures/test_output_ownership_extensions/extension-early-error-compiler-large.raw"
        ),
        include_str!(
            "../fixtures/test_output_ownership_extensions/extension-early-error-compiler-large.crlf.raw"
        ),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
}

#[test]
fn compiler_shaped_text_inside_a_test_body_stays_test_output() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw =
            std::fs::read_to_string(fixtures.join(format!("control-owned-compiler{suffix}.raw")))
                .expect("owned compiler-shaped text");
        for (view, text) in VIEWS.iter().zip(views(&raw)) {
            assert!(
                !text.contains("possible compiler failure"),
                "definitely owned test output: {view}"
            );
            assert!(
                !text.contains("rust: "),
                "test output counted as compiler failure: {view}"
            );
            assert!(
                text.contains("error[E0999]"),
                "test detail retained: {view}"
            );
        }
    }
}

#[test]
fn astra_compiler_and_test_only_controls_keep_their_views() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    let rows: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/test_output_compiler_ambiguity/controls.json"
    ))
    .expect("Astra control views");
    for row in rows.as_array().expect("controls") {
        let name = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(fixtures.join(name)).expect("control capture");
        let has_tests = raw.contains("test result:");
        if has_tests {
            subset_wave::assert_presentation_bounds(&raw);
        }
        let command = if name.starts_with("control-build") {
            "cargo build"
        } else {
            "cargo test"
        };
        for (view, actual) in VIEWS.iter().zip(views_for_command(command, &raw)) {
            // The public paging handle is supplied by the caller.
            let expected = row["views"][view]
                .as_str()
                .expect("control view")
                .replace("astra-framing-probe", "compiler-ambiguity");
            if has_tests {
                for marker in expected.lines().filter(|line| {
                    line.starts_with("error[") || line.starts_with("error: could not compile")
                }) {
                    assert!(actual.contains(marker), "{name}: {view}: {marker}");
                }
            } else {
                let expected = if *view != "test-run" && expected.starts_with("rust:") {
                    expected.split_once('\n').expect("old compiler header").1
                } else {
                    &expected
                };
                assert_eq!(actual, expected, "{name}: {view}");
                if *view != "test-run" {
                    assert!(!actual.lines().any(|line| line.starts_with("rust:")));
                }
            }
        }
    }
    assert_eq!(rows.as_array().expect("controls").len(), 12);
}

#[test]
fn definite_and_possible_compiler_failures_keep_separate_counts() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw =
            std::fs::read_to_string(fixtures.join(format!("sibling-mixed-compiler{suffix}.raw")))
                .expect("possible example followed by real Cargo build");
        subset_wave::assert_presentation_bounds(&raw);
    }
    let raw = format!(
        "{}{}",
        include_str!("../fixtures/test_output_ambiguity/300-possible-failures.raw"),
        include_str!("../fixtures/test_output_compiler_ambiguity/control-build.raw"),
    );
    subset_wave::assert_presentation_bounds(&raw);
}

#[test]
fn possible_compiler_warnings_are_not_labelled_failures() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for raw in [
        include_str!("../fixtures/test_output_cargo_runs/sibling-cached-warning.raw"),
        include_str!("../fixtures/test_output_cargo_runs/sibling-cached-warning-crlf.raw"),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
}

#[test]
fn quoted_abort_lines_keep_compiler_examples_in_test_output() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw =
            std::fs::read_to_string(fixtures.join(format!("sibling-quoted-abort{suffix}.raw")))
                .expect("real quoted abort capture");
        subset_wave::assert_presentation_bounds(&raw);
    }
}
