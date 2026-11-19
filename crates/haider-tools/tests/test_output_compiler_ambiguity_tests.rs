#![allow(clippy::expect_used)]
use haider_tools::{
    TestRunRenderContext, reduce_tool_output, render_test_run_output, summarize_test_output,
    task_completion_digest,
};
use std::path::Path;

const VIEWS: [&str; 3] = ["foreground", "digest", "test-run"];

fn views(raw: &str) -> [String; 3] {
    let summary = summarize_test_output(raw);
    [
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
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
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let rows: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/test_output_compiler_ambiguity/wave-compiler-identities.json"
    ))
    .expect("wave compiler expectations");
    let mut compared = 0;
    for row in rows.as_array().expect("captures") {
        let name = row["raw"].as_str().expect("capture path");
        let raw = std::fs::read_to_string(fixtures.join(name)).expect("capture");
        compared += compare_wave(&views(&raw), &row["views"], name);
    }
    assert_eq!(rows.as_array().expect("captures").len(), 307);
    assert_eq!(
        compared, 278,
        "every stored compiler identity must be compared"
    );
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
            assert!(
                summarize_test_output(&raw).cargo_ambiguity.is_some(),
                "{name}"
            );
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
            assert!(
                summarize_test_output(&raw).cargo_ambiguity.is_some(),
                "{name}"
            );
            for (view, text) in VIEWS.iter().zip(views(&raw)) {
                for marker in &markers {
                    assert!(
                        text.contains(marker),
                        "{name}{suffix} {view}: {marker}\n{text}"
                    );
                }
                assert!(text.contains("task_output"), "{name} {view}: paging hint");
            }
        }
    }
}

#[test]
fn ambiguous_compiler_region_is_possible_and_never_in_definite_counts() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw = std::fs::read_to_string(
            fixtures.join(format!("sibling-possible-compiler{suffix}.raw")),
        )
        .expect("printed closing inventory and compiler block");
        for (view, text) in VIEWS.iter().zip(views(&raw)) {
            let (definite, possible) = text.split_once("possible compiler failure (test output ownership is ambiguous; excluded from definite compiler counts):").expect("possible compiler failure disclosure");
            assert!(
                !definite.contains("rust: "),
                "possible compiler failure counted as definite: {view}"
            );
            for marker in [
                "error[E0999]",
                "printed-compiler.rs:40:2",
                "could not compile `printed_example` (lib) due to 1 previous error",
            ] {
                assert!(
                    possible.contains(marker),
                    "possible compiler failure dropped: {view}: {marker}\n{text}"
                );
            }
        }
    } // These earlier real captures have an alternative aborted-child ending,
    // then a suite banner and compiler text before the next captured section.
    for raw in [
        include_str!(
            "fixtures/test_output_ownership_extensions/extension-early-error-compiler-large.raw"
        ),
        include_str!(
            "fixtures/test_output_ownership_extensions/extension-early-error-compiler-large.crlf.raw"
        ),
    ] {
        for (view, text) in VIEWS.iter().zip(views(raw)) {
            let (definite, possible) = text.split_once("possible compiler failure (test output ownership is ambiguous; excluded from definite compiler counts):").expect("possible compiler failure after aborted child");
            assert!(
                !definite.contains("rust: "),
                "{view}: no definite compiler count"
            );
            assert!(
                possible.contains("error[E0425]") && possible.contains("printed.rs:99:5"),
                "{view}: possible compiler identity"
            );
        }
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
        "fixtures/test_output_compiler_ambiguity/controls.json"
    ))
    .expect("Astra control views");
    for row in rows.as_array().expect("controls") {
        let name = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(fixtures.join(name)).expect("control capture");
        for (view, actual) in VIEWS.iter().zip(views(&raw)) {
            // The public paging handle is supplied by the caller.
            let expected = row["views"][view]
                .as_str()
                .expect("control view")
                .replace("astra-framing-probe", "compiler-ambiguity");
            assert_eq!(actual, expected, "{name}: {view}");
        }
    }
    assert_eq!(rows.as_array().expect("controls").len(), 12);
}

#[test]
fn definite_and_possible_compiler_failures_keep_separate_counts() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw =
            std::fs::read_to_string(fixtures.join(format!("sibling-mixed-compiler{suffix}.raw")))
                .expect("possible example followed by real Cargo build");
        for (view, text) in VIEWS.iter().zip(views(&raw)) {
            let (definite, possible) = text.split_once("possible compiler failure (test output ownership is ambiguous; excluded from definite compiler counts):").expect("possible compiler disclosure");
            assert!(
                definite.contains("rust: 1 error,"),
                "one definite compiler failure: {view}\n{text}"
            );
            assert!(
                definite.contains("error[E0308]") && definite.contains("src/lib.rs:2:24"),
                "real compiler failure: {view}"
            );
            assert!(
                possible.contains("error[E0999]") && possible.contains("printed-compiler.rs:40:2"),
                "possible compiler failure: {view}"
            );
            assert!(
                !possible.contains("error[E0308]"),
                "definite compiler failure must not become possible: {view}"
            );
        }
    }
    // Derived combination of two byte-preserved Cargo captures: the same
    // hard caps and exact name omissions apply when later compilation fails.
    let raw = format!(
        "{}{}",
        include_str!("fixtures/test_output_ambiguity/300-possible-failures.raw"),
        include_str!("fixtures/test_output_compiler_ambiguity/control-build.raw"),
    );
    let possible_names = regex::Regex::new(r"(?m)^possible failure: (.*?) \(\d+ occurrences\)")
        .expect("possible names");
    let definite_names = regex::Regex::new(r"(?m)^definite failure: .*? \(\d+ occurrences\)")
        .expect("definite names");
    for ((view, cap), text) in VIEWS.into_iter().zip([65536, 4096, 12288]).zip(views(&raw)) {
        assert!(text.len() <= cap, "{view}: byte cap");
        assert!(
            serde_json::to_string(&text).expect("projection").len() <= cap,
            "{view}: projected cap"
        );
        assert!(
            text.contains("totals and Cargo run count are unknown") && text.contains("task_output"),
            "{view}: disclosure and paging"
        );
        assert!(
            text.contains("error[E0308]") && text.contains("src/lib.rs:6:24"),
            "{view}: later compiler identity"
        );
        let shown = possible_names.captures_iter(&text).count();
        let omitted = 300 - shown;
        assert!(
            omitted == 0
                || text.contains(&format!(
                    "{omitted} more possible failures omitted; see full output"
                )),
            "{view}: exact omitted count"
        );
        assert_eq!(
            definite_names.captures_iter(&text).count(),
            1,
            "{view}: no possible name becomes definite"
        );
    }
}

#[test]
fn possible_compiler_warnings_are_not_labelled_failures() {
    for raw in [
        include_str!("fixtures/test_output_cargo_runs/sibling-cached-warning.raw"),
        include_str!("fixtures/test_output_cargo_runs/sibling-cached-warning-crlf.raw"),
    ] {
        for (view, text) in VIEWS.iter().zip(views(raw)) {
            let disclosure = "possible compiler warning (test output ownership is ambiguous; excluded from definite compiler counts):";
            assert!(
                text.contains(disclosure),
                "a warning is not a compiler failure: {view}\n{text}"
            );
            let (_, possible) = text.split_once(disclosure).expect("warning disclosure");
            assert!(
                possible.contains("0 errors") && possible.contains("warning"),
                "{view}: warning-only compiler summary"
            );
            assert!(
                possible.contains("unused_warning") && possible.contains("src/lib.rs:28:4"),
                "{view}: possible warning identity"
            );
            assert!(
                !text.contains("possible compiler failure ("),
                "{view}: warning mislabelled as failure"
            );
            assert!(
                !text
                    .lines()
                    .any(|line| line.starts_with("rust: ") && !line.starts_with("rust: 0 errors,")),
                "{view}: no definite compiler error"
            );
        }
    }
}

#[test]
fn quoted_abort_lines_keep_compiler_examples_in_test_output() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_compiler_ambiguity");
    for suffix in ["", "-crlf"] {
        let raw =
            std::fs::read_to_string(fixtures.join(format!("sibling-quoted-abort{suffix}.raw")))
                .expect("real quoted abort capture");
        assert!(summarize_test_output(&raw).cargo_ambiguity.is_some());
        for (view, text) in VIEWS.iter().zip(views(&raw)) {
            assert!(
                !text.contains("possible compiler failure (")
                    && !text.contains("possible compiler warning (")
                    && !text.contains("rust: "),
                "quoted compiler example is test output: {view}\n{text}"
            );
            for marker in [
                "error[E0999]",
                "printed-quoted.rs:40:2",
                "could not compile `printed_example`",
                "R20_REAL_REPAIR",
            ] {
                assert!(
                    text.contains(marker),
                    "{view}: retained test output {marker}\n{text}"
                );
            }
        }
    }
}
