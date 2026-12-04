#![allow(clippy::expect_used)]

use haider_tools::{TestOutputFormat, reduce_tool_output, task_completion_digest};
#[path = "support/subset_wave.rs"]
mod subset_wave;
use subset_wave::wave_output_route;

fn views(raw: &str) -> Vec<String> {
    attributed_views(raw)
        .into_iter()
        .map(|(_, text)| text)
        .collect()
}

fn attributed_views(raw: &str) -> Vec<(bool, String)> {
    let mut views = Vec::new();
    for ending in ["\n", "\r\n"] {
        let raw = raw.replace('\n', ending);
        let summary = subset_wave::assert_wave(&raw);
        let is_test = summary.format != TestOutputFormat::Unknown;
        for tool in ["process_exec", "shell", "user_command"] {
            let view = reduce_tool_output(tool, &raw, true);
            assert_eq!(view.adapter, wave_output_route::output_adapter(tool, &raw));
            subset_wave::assert_shell_grouping(&raw, &view.text, &summary, tool);
            views.push((is_test, view.text));
        }
        let digest = task_completion_digest(raw.as_bytes(), true)
            .expect("compiler digest")
            .0;
        subset_wave::assert_shell_grouping(&raw, &digest, &summary, "digest");
        views.push((is_test, digest));
        let mixed = format!(
            "{raw}\n     Running unittests src/lib.rs (target/debug/deps/example)\nrunning 1 test\ntest example ... FAILED\n\nfailures:\n\n---- example stdout ----\nthread 'example' panicked at src/lib.rs:1:1:\nassertion failed: condition\n\nfailures:\n    example\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        );
        let summary = subset_wave::assert_wave(&mixed);
        assert_ne!(summary.format, TestOutputFormat::Unknown);
        let view = reduce_tool_output("process_exec", &mixed, true);
        assert_eq!(
            view.adapter,
            wave_output_route::output_adapter("process_exec", &mixed)
        );
        subset_wave::assert_shell_grouping(&mixed, &view.text, &summary, "mixed test output");
        views.push((true, view.text));
    }
    views
}

fn literal_details(human: &str, json: &str) {
    for raw in [human, json] {
        for view in views(raw) {
            assert!(
                view.contains("first-detail") && view.contains("second-detail"),
                "{view}"
            );
            assert!(
                !view.contains("identical duplicate blocks removed"),
                "distinct messages: {view}"
            );
        }
    }
}

macro_rules! captured_details {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            literal_details(
                include_str!(concat!(
                    "fixtures/rust_message_ownership/",
                    $name,
                    "-human.log"
                )),
                include_str!(concat!(
                    "fixtures/rust_message_ownership/",
                    $name,
                    "-json.log"
                )),
            );
        }
    };
}

captured_details!(compiling_inside_message, "message-prefix-0");
captured_details!(checking_inside_message, "message-prefix-1");
captured_details!(fresh_inside_message, "message-prefix-2");
captured_details!(running_inside_message, "message-prefix-3");
captured_details!(finished_inside_message, "message-prefix-4");
captured_details!(downloading_inside_message, "message-prefix-5");
captured_details!(downloaded_inside_message, "message-prefix-6");
captured_details!(updating_inside_message, "message-prefix-7");
captured_details!(locking_inside_message, "message-prefix-8");
captured_details!(blocking_inside_message, "message-prefix-9");
captured_details!(detailed_explanations_inside_message, "message-prefix-10");
captured_details!(this_error_trailer_inside_message, "message-prefix-11");
captured_details!(an_error_trailer_inside_message, "message-prefix-12");
captured_details!(ordinary_continuation_0, "message-negative-0");
captured_details!(ordinary_continuation_1, "message-negative-1");
captured_details!(ordinary_continuation_2, "message-negative-2");
captured_details!(ordinary_continuation_3, "message-negative-3");
captured_details!(ordinary_continuation_4, "message-negative-4");
captured_details!(message_controls, "message-controls");
captured_details!(warning_controls, "warning-controls");
captured_details!(note_controls, "note-controls");

#[test]
fn nested_headlines_keep_their_parent_and_excerpt() {
    for raw in [
        include_str!("fixtures/rust_message_ownership/continuation-header-0-human.log"),
        include_str!("fixtures/rust_message_ownership/continuation-header-0-json.log"),
    ] {
        for view in views(raw) {
            assert!(!view.contains("same cause:"), "{view}");
            assert!(
                view.contains("outer first") && view.contains("outer second"),
                "{view}"
            );
        }
    }
    for raw in [
        include_str!("fixtures/rust_message_ownership/continuation-header-1-human.log"),
        include_str!("fixtures/rust_message_ownership/continuation-header-1-json.log"),
    ] {
        for view in views(raw) {
            assert!(!view.contains("same cause:"), "{view}");
            assert!(
                view.contains("outer first") && view.contains("outer second"),
                "{view}"
            );
        }
    }
    for raw in [
        include_str!("fixtures/rust_message_ownership/continuation-header-2-human.log"),
        include_str!("fixtures/rust_message_ownership/continuation-header-2-json.log"),
    ] {
        for view in views(raw) {
            assert!(!view.contains("same cause:"), "{view}");
            assert!(
                view.contains("outer first") && view.contains("outer second"),
                "{view}"
            );
        }
    }
    for raw in [
        include_str!("fixtures/rust_message_ownership/continuation-header-3-human.log"),
        include_str!("fixtures/rust_message_ownership/continuation-header-3-json.log"),
    ] {
        for view in views(raw) {
            assert!(!view.contains("same cause:"), "{view}");
            assert!(
                view.contains("outer first") && view.contains("outer second"),
                "{view}"
            );
        }
    }
}

#[test]
fn diagnostic_json_inside_message_stays_literal() {
    for raw in [
        include_str!("fixtures/rust_message_ownership/continuation-json-human.log"),
        include_str!("fixtures/rust_message_ownership/continuation-json-json.log"),
    ] {
        for view in views(raw) {
            assert!(
                view.contains("\"$message_type\":\"diagnostic\"")
                    || view.contains("\\\"$message_type\\\":\\\"diagnostic\\\""),
                "{view}"
            );
            assert!(
                !view.contains("same cause:")
                    && !view.contains("identical duplicate blocks removed"),
                "{view}"
            );
        }
    }
}

fn site(file: &str, header: &str, detail: &str) -> String {
    let column = header.find(": ").expect("message separator") + 2;
    format!(
        "error: proc macro panicked\n --> {file}:1:1\n  |\n1 | invoke!();\n  | ^^^ actual label\n{header}\n{:column$}{detail}\n\n",
        ""
    )
}

#[test]
fn every_child_message_owns_control_shaped_continuations() {
    for header in [
        "  = note: context",
        "help: context",
        "suggestion: context",
        "  = help: context",
        "  = suggestion: context",
    ] {
        for control in [
            "Compiling literal",
            "Running literal",
            "Some errors have detailed explanations: literal",
            "error: aborting due to 2 previous errors",
            "error: could not compile `literal`",
            "warning: 2 warnings emitted",
            "warning: `literal` generated 2 warnings",
            "error[E0308]: literal",
            "warning[custom]: literal",
            r#"{"$message_type":"diagnostic","level":"error","message":"aborting due to 2 previous errors","spans":[],"children":[]}"#,
            r#"{"reason":"compiler-artifact","detail":"literal"}"#,
            r#"{"reason":"build-script-executed","detail":"literal"}"#,
        ] {
            let detail = |marker: &str| {
                if control.starts_with('{') {
                    let mut value: serde_json::Value =
                        serde_json::from_str(control).expect("literal JSON");
                    value["detail"] = serde_json::json!(marker);
                    value.to_string()
                } else {
                    format!("{control} {marker}")
                }
            };
            let raw = site("src/a.rs", header, &detail("first-detail"))
                + &site("src/b.rs", header, &detail("second-detail"))
                + &site("src/c.rs", "help: common", "repeat")
                + &site("src/d.rs", "help: common", "repeat");
            for (is_test, view) in attributed_views(&raw) {
                assert!(
                    view.contains("first-detail") && view.contains("second-detail"),
                    "{header} {control}: {view}"
                );
                assert!(
                    !view.contains("identical duplicate blocks removed"),
                    "{view}"
                );
                assert!(
                    view.contains("src/a.rs:1:1") && view.contains("src/b.rs:1:1"),
                    "{view}"
                );
                assert_eq!(
                    view.matches("same cause: 2 diagnostics").count(),
                    usize::from(!is_test),
                    "only the unrelated repeat groups: {view}"
                );
            }
        }
    }
}

#[test]
fn ordinary_controls_outside_messages_still_frame_diagnostics() {
    let raw = "    Checking external-progress\n".to_owned()
        + &site("src/a.rs", "help: common", "repeat")
        + "    Compiling external-progress\n"
        + &site("src/b.rs", "help: common", "repeat")
        + "{\"reason\":\"compiler-artifact\",\"detail\":\"outside-artifact\"}\n"
        + "{\"reason\":\"build-script-executed\",\"detail\":\"outside-script\"}\n"
        + "error: aborting due to 2 previous errors\nFor more information about this error, try `rustc --explain E0308`.\n";
    let view = reduce_tool_output("process_exec", &raw, true).text;
    assert!(view.contains("same cause: 2 diagnostics"), "{view}");
    assert!(
        !view.contains("external-progress")
            && !view.contains("outside-artifact")
            && !view.contains("outside-script"),
        "{view}"
    );
    assert!(view.contains("2 errors"), "{view}");
}

#[test]
fn warning_notes_survive_unrelated_warning_compaction() {
    let raw = (site("src/a.rs", "  = note: context", "Checking first-detail")
        + &site("src/b.rs", "  = note: context", "Checking second-detail")
        + &site("src/c.rs", "help: unrelated", "repeat")
        + &site("src/d.rs", "help: unrelated", "repeat"))
        .replace("error: proc macro panicked", "warning: macro warning");
    for view in views(&raw) {
        assert!(
            view.contains("Checking first-detail") && view.contains("Checking second-detail"),
            "{view}"
        );
        assert!(
            !view.contains("identical duplicate blocks removed"),
            "{view}"
        );
    }
}

#[test]
fn summary_shaped_parent_messages_keep_continuations_before_the_span() {
    for header in [
        "error: aborting due to 2 previous errors",
        "error: could not compile `literal`",
        "warning: 2 warnings emitted",
        "warning: `literal` generated 2 warnings",
    ] {
        let parent = |file: &str, marker: &str| {
            let column = header.find(": ").expect("message separator") + 2;
            format!(
                "{header}\n{:column$}Checking {marker}\n --> {file}:1:1\n  |\n1 | invoke!();\n  | ^^^ actual label\n\n",
                ""
            )
        };
        let unrelated = site("src/c.rs", "help: unrelated", "repeat")
            + &site("src/d.rs", "help: unrelated", "repeat");
        // Keep this a warning-only capture for warning headlines: mixed
        // errors intentionally show warnings by location rather than body.
        let unrelated = if header.starts_with("warning:") {
            unrelated.replace("error: proc macro panicked", "warning: macro warning")
        } else {
            unrelated
        };
        let raw =
            parent("src/a.rs", "first-detail") + &parent("src/b.rs", "second-detail") + &unrelated;
        for (is_test, view) in attributed_views(&raw) {
            assert!(
                view.contains("Checking first-detail") && view.contains("Checking second-detail"),
                "{header}: {view}"
            );
            assert!(
                view.contains("src/a.rs:1:1") && view.contains("src/b.rs:1:1"),
                "{view}"
            );
            assert_eq!(
                view.matches("same cause: 2 diagnostics").count(),
                usize::from(!is_test),
                "{view}"
            );
        }
    }
}

#[test]
fn quoted_running_rows_do_not_make_real_test_totals_unknown() {
    for raw in [
        include_str!("fixtures/rust_message_ownership/message-prefix-3-human.log"),
        include_str!("fixtures/rust_message_ownership/message-prefix-3-json.log"),
    ] {
        for view in views(raw)
            .into_iter()
            .filter(|view| view.starts_with("cargo test:"))
        {
            assert!(
                view.starts_with("cargo test: 1 failed, 0 passed, 0 ignored"),
                "{view}"
            );
            assert!(
                view.contains("first-detail") && view.contains("second-detail"),
                "{view}"
            );
        }
    }
}

#[test]
fn real_proc_macro_messages_keep_distinct_control_text() {
    let workspace = tempfile::tempdir().expect("compiler workspace");
    let macro_source = r#"extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro]
pub fn fail(input: TokenStream) -> TokenStream {
    panic!("same message\nChecking {}", input);
}
"#;
    let client_source = r#"use literal_message::fail;
fail!("first-detail");
fail!("second-detail");
fail!("common");
fail!("common");
fn main() {}
"#;
    std::fs::write(workspace.path().join("literal_message.rs"), macro_source)
        .expect("macro source");
    std::fs::write(workspace.path().join("message_client.rs"), client_source)
        .expect("client source");
    let library = workspace.path().join(format!(
        "{}literal_message{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let mut build = std::process::Command::new("rustc");
    build.current_dir(workspace.path()).args([
        "--edition=2021",
        "--crate-type=proc-macro",
        "--crate-name=literal_message",
        "literal_message.rs",
        "-o",
    ]);
    build.arg(&library);
    let build_command = format!("{build:?}");
    let built = build.output().expect("compile proc macro");
    assert!(
        built.status.success(),
        "{build_command}: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    // Optional text evidence for local class gates; the temporary library is
    // never copied out of this test's workspace.
    let capture = std::env::var_os("HAIDER_RUST_MESSAGE_CAPTURE_DIR").map(std::path::PathBuf::from);
    if let Some(capture) = &capture {
        std::fs::create_dir_all(capture).expect("capture directory");
        for (name, text) in [
            ("literal_message.rs", macro_source),
            ("message_client.rs", client_source),
            ("build-command.txt", &build_command),
        ] {
            std::fs::write(capture.join(name), text).expect("capture source");
        }
    }
    for format in ["human", "json"] {
        let mut compile = std::process::Command::new("rustc");
        compile.current_dir(workspace.path()).args([
            "--edition=2021",
            "--emit=metadata",
            "--extern",
            &format!("literal_message={}", library.display()),
            &format!("--error-format={format}"),
            "message_client.rs",
        ]);
        let command = format!("{compile:?}");
        let output = compile.output().expect("capture proc-macro errors");
        assert_eq!(output.status.code(), Some(1), "{command}");
        let raw = String::from_utf8(output.stderr).expect("UTF-8 diagnostic");
        if let Some(capture) = &capture {
            std::fs::write(capture.join(format!("{format}-command.txt")), command)
                .expect("capture command");
            std::fs::write(capture.join(format!("{format}-raw.log")), &raw)
                .expect("capture diagnostic");
        }
        for (is_test, view) in attributed_views(&raw) {
            for detail in ["first-detail", "second-detail"] {
                assert!(
                    view.lines()
                        .any(|line| line.contains("Checking") && line.contains(detail)),
                    "{format}: {view}"
                );
            }
            assert!(
                view.contains("message_client.rs:2:1") && view.contains("message_client.rs:3:1"),
                "{view}"
            );
            assert!(
                !view.contains("identical duplicate blocks removed"),
                "{view}"
            );
            assert_eq!(
                view.matches("same cause: 2 diagnostics").count(),
                usize::from(!is_test),
                "{view}"
            );
        }
    }
}

#[test]
fn summary_shaped_warning_between_running_and_test_result() {
    let warning = |file: &str, header: &str, detail: &str| {
        let column = header.find(": ").expect("message separator") + 2;
        format!(
            "{header}\n{:column$}{detail}\n --> {file}:1:1\n  |\n1 | invoke!();\n  | ^^^ actual label\n\n",
            ""
        )
    };
    let raw = "     Running unittests src/lib.rs (target/debug/deps/example)\nrunning 1 test\n"
        .to_owned()
        + &warning(
            "src/a.rs",
            "warning: 2 warnings emitted",
            "Checking first-detail",
        )
        + &warning(
            "src/b.rs",
            "warning: 2 warnings emitted",
            "Checking second-detail",
        )
        + &warning("src/c.rs", "warning: common", "repeat")
        + &warning("src/d.rs", "warning: common", "repeat")
        + "test example ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
    for failed in [false, true] {
        for input in [raw.clone(), raw.replace('\n', "\r\n")] {
            let view = reduce_tool_output("process_exec", &input, failed).text;
            assert!(
                view.contains("first-detail") && view.contains("second-detail"),
                "{view}"
            );
            assert!(
                view.contains("src/a.rs:1:1") && view.contains("src/b.rs:1:1"),
                "{view}"
            );
        }
    }
}
