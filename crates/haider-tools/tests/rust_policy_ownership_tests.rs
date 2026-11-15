#![allow(clippy::expect_used)]

use haider_tools::{reduce_tool_output, task_completion_digest};

fn view(tool: &str, raw: &str) -> String {
    if tool == "background" {
        task_completion_digest(raw.as_bytes(), true)
            .expect("compiler digest")
            .0
    } else {
        reduce_tool_output(tool, raw, true).text
    }
}

fn preserves_literal(raw: &str, required: usize) {
    for ending in ["\n", "\r\n"] {
        let raw = raw.replace('\n', ending);
        for padding in ["".to_owned(), "Checking dependency\n".repeat(200)] {
            let input = padding + &raw;
            for tool in ["process_exec", "shell", "user_command", "background"] {
                let rendered = view(tool, &input);
                assert!(
                    rendered.matches("literal_detail").count() >= required,
                    "{tool} needs {required} literal rows: {rendered}"
                );
            }
        }
    }
}

macro_rules! captured_policy {
    ($name:ident, $file:literal, $required:literal) => {
        #[test]
        fn $name() {
            preserves_literal(
                include_str!(concat!("fixtures/rust_policy_ownership/", $file)),
                $required,
            );
        }
    };
}
captured_policy!(extra_policy_0_human, "extra-policy-0-human-raw.log", 3);
captured_policy!(extra_policy_0_json, "extra-policy-0-json-raw.log", 3);
captured_policy!(extra_policy_1_human, "extra-policy-1-human-raw.log", 3);
captured_policy!(extra_policy_1_json, "extra-policy-1-json-raw.log", 3);
captured_policy!(extra_policy_2_human, "extra-policy-2-human-raw.log", 3);
captured_policy!(extra_policy_2_json, "extra-policy-2-json-raw.log", 3);
captured_policy!(
    extra_policy_child_note_0_human,
    "extra-policy-child-note-0-human-raw.log",
    3
);
captured_policy!(
    extra_policy_child_note_0_json,
    "extra-policy-child-note-0-json-raw.log",
    3
);
captured_policy!(
    extra_policy_child_note_1_human,
    "extra-policy-child-note-1-human-raw.log",
    3
);
captured_policy!(
    extra_policy_child_note_1_json,
    "extra-policy-child-note-1-json-raw.log",
    3
);
captured_policy!(
    extra_policy_child_note_2_human,
    "extra-policy-child-note-2-human-raw.log",
    3
);
captured_policy!(
    extra_policy_child_note_2_json,
    "extra-policy-child-note-2-json-raw.log",
    3
);
captured_policy!(
    extra_policy_cross_cause_0_human,
    "extra-policy-cross-cause-0-human-raw.log",
    2
);
captured_policy!(
    extra_policy_cross_cause_0_json,
    "extra-policy-cross-cause-0-json-raw.log",
    2
);
captured_policy!(
    extra_policy_cross_cause_1_human,
    "extra-policy-cross-cause-1-human-raw.log",
    2
);
captured_policy!(
    extra_policy_cross_cause_1_json,
    "extra-policy-cross-cause-1-json-raw.log",
    2
);
captured_policy!(
    extra_policy_cross_cause_2_human,
    "extra-policy-cross-cause-2-human-raw.log",
    2
);
captured_policy!(
    extra_policy_cross_cause_2_json,
    "extra-policy-cross-cause-2-json-raw.log",
    2
);
captured_policy!(
    extra_policy_warning_0_human,
    "extra-policy-warning-0-human-raw.log",
    3
);
captured_policy!(
    extra_policy_warning_0_json,
    "extra-policy-warning-0-json-raw.log",
    3
);
captured_policy!(
    extra_policy_warning_1_human,
    "extra-policy-warning-1-human-raw.log",
    3
);
captured_policy!(
    extra_policy_warning_1_json,
    "extra-policy-warning-1-json-raw.log",
    3
);
captured_policy!(
    extra_policy_warning_2_human,
    "extra-policy-warning-2-human-raw.log",
    3
);
captured_policy!(
    extra_policy_warning_2_json,
    "extra-policy-warning-2-json-raw.log",
    3
);
captured_policy!(
    structured_policy_help_0,
    "structured-policy-help-0.input",
    3
);
captured_policy!(
    structured_policy_help_1,
    "structured-policy-help-1.input",
    3
);
captured_policy!(
    structured_policy_help_2,
    "structured-policy-help-2.input",
    3
);
captured_policy!(
    structured_policy_label_0,
    "structured-policy-label-0.input",
    3
);
captured_policy!(
    structured_policy_label_1,
    "structured-policy-label-1.input",
    3
);
captured_policy!(
    structured_policy_label_2,
    "structured-policy-label-2.input",
    3
);
captured_policy!(
    structured_policy_message_0,
    "structured-policy-message-0.input",
    3
);
captured_policy!(
    structured_policy_message_1,
    "structured-policy-message-1.input",
    3
);
captured_policy!(
    structured_policy_message_2,
    "structured-policy-message-2.input",
    3
);
captured_policy!(
    structured_policy_note_0,
    "structured-policy-note-0.input",
    3
);
captured_policy!(
    structured_policy_note_1,
    "structured-policy-note-1.input",
    3
);
captured_policy!(
    structured_policy_note_2,
    "structured-policy-note-2.input",
    3
);
captured_policy!(
    structured_policy_replacement_0,
    "structured-policy-replacement-0.input",
    3
);
captured_policy!(
    structured_policy_replacement_1,
    "structured-policy-replacement-1.input",
    3
);
captured_policy!(
    structured_policy_replacement_2,
    "structured-policy-replacement-2.input",
    3
);
captured_policy!(
    structured_policy_suggestion_0,
    "structured-policy-suggestion-0.input",
    3
);
captured_policy!(
    structured_policy_suggestion_1,
    "structured-policy-suggestion-1.input",
    3
);
captured_policy!(
    structured_policy_suggestion_2,
    "structured-policy-suggestion-2.input",
    3
);

#[test]
fn grouping_keeps_the_small_capture_verbatim_fallback() {
    let raw =
        include_str!("fixtures/rust_policy_ownership/extra-policy-cross-cause-1-human-raw.log");
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let rendered = view(tool, raw);
        assert!(
            rendered.contains("full output shown verbatim"),
            "{rendered}"
        );
        assert!(rendered.contains(raw), "{rendered}");
    }
}

#[test]
fn real_rustc_indentation_inside_messages_remains_literal() {
    let dir = tempfile::tempdir().expect("rustc scratch");
    let source = "compile_error!(include_str!(\"one.txt\"));\ncompile_error!(include_str!(\"two.txt\"));\ncompile_error!(\"common\");\ncompile_error!(\"common\");\nfn main() {}\n";
    std::fs::write(dir.path().join("main.rs"), source).expect("source");
    for (index, indentation) in ["", " ", "\t", "  \t", "\u{2003}"].iter().enumerate() {
        let policy = format!("{indentation}= note: `-D literal_detail` implied by `-D warnings`");
        std::fs::write(
            dir.path().join("one.txt"),
            format!("literal cause\n{policy}"),
        )
        .expect("message");
        std::fs::write(
            dir.path().join("two.txt"),
            format!("literal cause\n{policy}\n{policy}"),
        )
        .expect("message");
        for format in ["human", "json"] {
            let output = std::process::Command::new("rustc")
                .args([
                    "--crate-name",
                    "policy_indentation",
                    "--color=never",
                    "--emit=metadata",
                    "--error-format",
                    format,
                    "main.rs",
                ])
                .current_dir(dir.path())
                .output()
                .expect("rustc");
            assert_eq!(output.status.code(), Some(1));
            let raw = String::from_utf8(output.stderr).expect("utf8");
            if let Some(evidence) = std::env::var_os("HAIDER_POLICY_CAPTURE_DIR") {
                let evidence = std::path::PathBuf::from(evidence);
                std::fs::create_dir_all(&evidence).expect("capture directory");
                for (ending, body) in [("lf", raw.clone()), ("crlf", raw.replace('\n', "\r\n"))] {
                    std::fs::write(
                        evidence.join(format!("indent-{index}-{format}-{ending}.log")),
                        body,
                    )
                    .expect("capture");
                }
            }
            preserves_literal(&raw, 3);
        }
    }
}

#[test]
fn multiline_policy_shaped_child_keeps_its_complete_literal_text() {
    let mut raw = "Checking dependency\n".repeat(200);
    for (site, detail) in [(1, "first"), (2, "second")] {
        raw.push_str(&format!(
            "error: distinct {detail}\n  --> src/site{site}.rs:1:1\n   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#literal_detail\n           {detail} literal continuation\n\n"
        ));
    }
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let rendered = view(tool, &raw);
        assert_eq!(rendered.matches("literal_detail").count(), 2, "{rendered}");
        assert!(
            rendered.contains("first literal continuation")
                && rendered.contains("second literal continuation"),
            "{rendered}"
        );
    }
    // Extra whitespace after the gutter is literal text, not a compiler
    // child prefix. trim_start() alone cannot establish that structure.
    for extra in ["\t", "\u{2003}", "\u{a0}"] {
        let mut raw = "Checking dependency\n".repeat(200);
        for (site, label) in [(1, "first"), (2, "second")] {
            raw.push_str(&format!(
                "error: custom cause\n  --> src/site{site}.rs:1:1\n   |\n1 | value\n   | ^ {label} label\n   {extra}= note: `-D literal_detail` implied by `-D warnings`\n\n"
            ));
        }
        for tool in ["process_exec", "shell", "user_command", "background"] {
            assert_eq!(view(tool, &raw).matches("literal_detail").count(), 2);
        }
    }
}

#[test]
fn human_and_json_are_distinct_cause_namespaces() {
    let record = serde_json::json!({"$message_type":"diagnostic","level":"error","code":{"code":"E0308","explanation":null},"message":"same","spans":[{"file_name":"src/json.rs","byte_start":0,"byte_end":1,"line_start":1,"line_end":1,"column_start":1,"column_end":2,"is_primary":true,"text":[{"text":"value","highlight_start":1,"highlight_end":2}],"label":"expected","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":null});
    let human = "error[E0308]: same\n  --> src/human.rs:2:1\n   | value\n   = label: expected\n";
    let view = reduce_tool_output("process_exec", &format!("{record}\n{human}"), true).text;
    assert!(!view.contains("same cause:"), "{view}");
    assert!(
        view.contains("src/json.rs:1:1") && view.contains("src/human.rs:2:1"),
        "{view}"
    );
}

#[test]
fn real_custom_note_that_equals_a_policy_child_remains_literal() {
    let dir = tempfile::tempdir().expect("rustc scratch");
    let source = r#"
#[diagnostic::on_unimplemented(note = "`-D literal_detail` implied by `-D warnings`")]
trait First {}
#[diagnostic::on_unimplemented(note = "`-D literal_detail` implied by `-D warnings`")]
trait Second {}
fn first<T: First>(_: T) {}
fn second<T: Second>(_: T) {}
fn main() { first(0u8); second(0u8); }
"#;
    std::fs::write(dir.path().join("main.rs"), source).expect("source");
    for format in ["human", "json"] {
        let output = std::process::Command::new("rustc")
            .args([
                "--crate-name",
                "policy_child",
                "--color=never",
                "--emit=metadata",
                "--error-format",
                format,
                "main.rs",
            ])
            .current_dir(dir.path())
            .output()
            .expect("rustc");
        assert_eq!(output.status.code(), Some(1));
        let raw = String::from_utf8(output.stderr).expect("utf8");
        preserves_literal(&raw, 2);
    }
}

#[test]
fn identical_lint_copies_at_one_extensionless_site_keep_the_rust_view() {
    let diagnostic = "warning: unused variable: `thing`\n  --> extensionless:1:5\n   |\n1 | let thing = 42;\n   |     ^^^^^ unused variable\n   = note: `-D unused_variables` implied by `-D warnings`\n\n";
    let input = "Checking dependency\n".repeat(200) + diagnostic + diagnostic;
    let reduced = reduce_tool_output("process_exec", &input, false);
    assert_eq!(reduced.adapter, haider_tools::OutputAdapter::RustCompiler);
    assert!(
        reduced
            .text
            .contains("1 identical duplicate blocks removed"),
        "{}",
        reduced.text
    );
    assert!(
        reduced.text.contains("extensionless:1:5"),
        "{}",
        reduced.text
    );
}
