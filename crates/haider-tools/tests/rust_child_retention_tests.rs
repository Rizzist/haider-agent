#![allow(clippy::unwrap_used)]

use haider_tools::{reduce_tool_output, task_completion_digest};
use serde_json::json;
use std::{path::PathBuf, process::Command};
fn save(name: &str, text: &str) {
    if let Some(path) = std::env::var_os("HAIDER_CHILD_CAPTURE_DIR") {
        let path = PathBuf::from(path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(name), text).unwrap();
    }
}
fn views(name: &str, raw: &str, failed: bool) -> Vec<String> {
    let mut v = Vec::new();
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let s = if tool == "background" {
            task_completion_digest(raw.as_bytes(), failed).unwrap().0
        } else {
            reduce_tool_output(tool, raw, failed).text
        };
        save(&format!("{name}-{tool}.view"), &s);
        v.push(s);
    }
    v
}
#[test]
fn fresh_compiler_policy_prefixes_and_literal_controls() {
    let dir = tempfile::tempdir().unwrap();
    let source =
        "fn main() {\n let answer = if true { true } else { false };\n let _ = answer;\n}\n";
    std::fs::write(dir.path().join("main.rs"), source).unwrap();
    save("clippy-source.rs", source);
    let mut rows = Vec::new();
    for (label, program, options) in [
        ("rustc-warnings", "rustc", vec!["-Dwarnings"]),
        ("clippy-warnings", "clippy-driver", vec!["-Dwarnings"]),
        ("clippy-group", "clippy-driver", vec!["-Dclippy::all"]),
    ] {
        if program == "rustc" {
            std::fs::write(
                dir.path().join("main.rs"),
                "fn main() { let unused_value = 2; }\n",
            )
            .unwrap();
        } else {
            std::fs::write(dir.path().join("main.rs"), source).unwrap();
        }
        for color in ["never", "always"] {
            let mut cmd = Command::new(program);
            cmd.args([
                "--crate-name",
                "astra_policy_r3",
                "--emit=metadata",
                "--color",
                color,
                "main.rs",
            ])
            .args(&options)
            .current_dir(dir.path());
            let output = cmd.output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{label}");
            let raw = String::from_utf8(output.stderr).unwrap();
            let name = format!("{label}-{color}");
            save(&format!("{name}.raw"), &raw);
            assert!(raw.contains("implied by"), "{name}: {raw}");
            for (ending, body) in [("lf", raw.clone()), ("crlf", raw.replace('\n', "\r\n"))] {
                // A fresh second invocation has the same policy child and a distinct site.
                let combined = format!(
                    "{}{}{}",
                    "Checking dependency\n".repeat(200),
                    body,
                    body.replace("main.rs", "second.rs")
                );
                let pair_name = format!("{name}-{ending}");
                save(&format!("{pair_name}.input"), &combined);
                let rendered = views(&pair_name, &combined, true);
                for (n, v) in rendered.iter().enumerate() {
                    assert!(
                        v.contains("main.rs") && v.contains("second.rs"),
                        "{pair_name} {v}"
                    );
                    rows.push(json!({"case":pair_name,"consumer":n,"policy_lines":v.matches("implied by").count(),"sites":2}));
                }
            }
        }
    }
    save(
        "fresh-policy-results.json",
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
}
#[test]
fn every_structured_field_consumer_namespace_and_spacing_keeps_literal_text() {
    let mut rows = Vec::new();
    for namespace in ["rustc", "cargo"] {
        for indent in ["", " ", "\t", "  \t", "\u{2003}", "\u{a0}"] {
            for field in [
                "message",
                "note",
                "help",
                "suggestion",
                "label",
                "replacement",
            ] {
                let mut records = Vec::new();
                for site in 1..=2 {
                    let control =
                        format!("{indent}= note: `-D literal_detail` implied by `-D warnings`");
                    let content = format!(
                        "literal cause\n{control}{}",
                        if site == 2 {
                            format!("\n{control}")
                        } else {
                            String::new()
                        }
                    );
                    let mut r = json!({"$message_type":"diagnostic","level":"error","code":{"code":"E0308","explanation":null},"message":"cause","children":[],"rendered":null,"spans":[{"file_name":format!("src/site{site}.rs"),"byte_start":0,"byte_end":1,"line_start":site,"line_end":site,"column_start":1,"column_end":2,"is_primary":true,"text":[{"text":"value","highlight_start":1,"highlight_end":2}],"label":"expected","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}]});
                    match field {
                        "message" => r["message"] = json!(content),
                        "label" => r["spans"][0]["label"] = json!(content),
                        "replacement" => {
                            r["spans"][0]["suggested_replacement"] = json!(content);
                            r["spans"][0]["suggestion_applicability"] = json!("MaybeIncorrect");
                        }
                        _ => {
                            r["children"] = json!([{"level":field,"message":content,"code":null,"spans":[],"children":[],"rendered":null}])
                        }
                    }
                    if namespace == "cargo" {
                        r.as_object_mut().unwrap().remove("$message_type");
                        r = json!({"reason":"compiler-message","message":r});
                    }
                    records.push(r.to_string());
                }
                let input = records.join("\n");
                let name = format!(
                    "structured-{namespace}-{field}-{}",
                    indent
                        .chars()
                        .map(|c| format!("{:x}", c as u32))
                        .collect::<String>()
                );
                for (size, padding) in [
                    ("small", "".to_owned()),
                    ("medium", "Checking dependency\n".repeat(200)),
                ] {
                    for (ending, body) in
                        [("lf", input.clone()), ("crlf", input.replace('\n', "\r\n"))]
                    {
                        let case = format!("{name}-{size}-{ending}");
                        for (i, v) in views(&case, &(padding.clone() + &body), true)
                            .iter()
                            .enumerate()
                        {
                            assert_eq!(v.matches("literal_detail").count(), 3, "{case} {v}");
                            assert!(!v.contains("same cause:"), "{case} {v}");
                            rows.push(json!({"case":case,"consumer":i,"literal_rows":3}));
                        }
                    }
                }
            }
        }
    }
    save(
        "structured-results.json",
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
}
#[test]
fn genuine_clippy_children_reduce_across_distinct_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = Vec::new();
    for variable in ["alpha", "bravo"] {
        let source = format!(
            "fn main() {{ let {variable} = String::new(); if {variable}.len() == 0 {{ println!(\"empty\"); }} }}\n"
        );
        let file = format!("{variable}.rs");
        std::fs::write(dir.path().join(&file), &source).unwrap();
        save(&file, &source);
        let output = Command::new("clippy-driver")
            .args([
                "--crate-name",
                "astra_clippy_pair",
                "--emit=metadata",
                "--color=never",
                "-Dwarnings",
                &file,
            ])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let raw = String::from_utf8(output.stderr).unwrap();
        save(&format!("{variable}-clippy.raw"), &raw);
        assert!(
            raw.contains("clippy::len_zero") || raw.contains("clippy::len-zero"),
            "{raw}"
        );
        parts.push(raw);
    }
    let input = "Checking dependency\n".repeat(200) + &parts.join("\n");
    save("clippy-distinct-pair.input", &input);
    for v in views("clippy-distinct-pair", &input, true) {
        assert!(
            v.contains("alpha.is_empty()") && v.contains("bravo.is_empty()"),
            "{v}"
        );
        assert_eq!(v.matches("for further information visit").count(), 1, "{v}");
        assert_eq!(v.matches("implied by `-D warnings`").count(), 1, "{v}");
        assert_eq!(v.matches("to override `-D warnings`").count(), 1, "{v}");
        assert!(!v.contains("same cause:"), "{v}");
    }
}
#[test]
fn real_proc_macro_custom_children_remain_literal() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    let library = format!(
        "{}custom_note{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let external = format!("custom_note={library}");
    let controls = [
        (
            "help",
            "for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#literal_detail",
        ),
        ("note", "`-D literal_detail` implied by `-D warnings`"),
        (
            "help",
            "to override `-D warnings` add `#[allow(literal_detail)]`",
        ),
    ];
    for level in ["error", "warning"] {
        for (prefix, (child, text)) in controls.iter().enumerate() {
            let macro_source = format!(
                r##"#![feature(proc_macro_diagnostic)]
extern crate proc_macro;
use proc_macro::{{TokenStream, Span}};
#[proc_macro]
pub fn report(input: TokenStream) -> TokenStream {{
 let name=input.to_string();
 let mut d=Span::call_site().{level}("literal cause");
 if name=="seed" {{ d=d.note("seed detail"); }}
 if name!="none" {{ d=d.{child}({text:?}); }}
 d.emit(); TokenStream::new()
}}
"##
            );
            let source = if level == "error" {
                "extern crate custom_note;\ncustom_note::report!(seed);\ncustom_note::report!(one);\ncustom_note::report!(none);\ncompile_error!(\"common issue\");\ncompile_error!(\"common issue\");\nfn main() {}\n"
            } else {
                "extern crate custom_note;\ncustom_note::report!(seed);\ncustom_note::report!(one);\ncustom_note::report!(none);\n#[deprecated(note = \"common issue\")] fn old() {}\nfn main() { old(); old(); old(); }\n"
            };
            let name = format!("proc-macro-{level}-{prefix}");
            std::fs::write(dir.path().join("custom_note.rs"), &macro_source).unwrap();
            std::fs::write(dir.path().join("main.rs"), source).unwrap();
            save(&format!("{name}-macro.rs"), &macro_source);
            save(&format!("{name}-caller.rs"), source);
            let build = Command::new("rustc")
                .env("RUSTC_BOOTSTRAP", "1")
                .args([
                    "--crate-type=proc-macro",
                    "--crate-name",
                    "custom_note",
                    "custom_note.rs",
                    "-o",
                    &library,
                ])
                .current_dir(dir.path())
                .output()
                .unwrap();
            save(
                &format!("{name}-build.log"),
                &String::from_utf8_lossy(&build.stderr),
            );
            assert!(build.status.success());
            for format in ["human", "json"] {
                let output = Command::new("rustc")
                    .args([
                        "--crate-name",
                        "astra_custom_note",
                        "--emit=metadata",
                        "--color=never",
                        "--error-format",
                        format,
                        "--extern",
                        &external,
                        "main.rs",
                    ])
                    .current_dir(dir.path())
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(if level == "error" { 1 } else { 0 })
                );
                let raw = String::from_utf8(output.stderr).unwrap();
                save(&format!("{name}-{format}.raw"), &raw);
                for (ending, body) in [("lf", raw.clone()), ("crlf", raw.replace('\n', "\r\n"))] {
                    for (size, padding) in [
                        ("small", "".to_owned()),
                        ("medium", "Checking dependency\n".repeat(200)),
                    ] {
                        let case = format!("{name}-{format}-{ending}-{size}");
                        for (i, v) in views(&case, &(padding.clone() + &body), level == "error")
                            .iter()
                            .enumerate()
                        {
                            let retained = v.matches("literal_detail").count();
                            rows.push(json!({"case":case,"consumer":i,"literal_rows":retained,"passed":retained>=2}));
                            if retained < 2 {
                                failures.push(format!("{case} consumer {i}: {retained} rows"));
                            }
                        }
                    }
                }
            }
        }
    }
    save(
        "proc-macro-results.json",
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
#[test]
fn stable_must_use_custom_policy_note_remains_literal() {
    let dir = tempfile::tempdir().unwrap();
    let source = "#[must_use = \"`-D literal_detail` implied by `-D warnings`\"]\nfn value() -> u8 { 1 }\nfn main() {\n value();\n value();\n value();\n}\n";
    std::fs::write(dir.path().join("main.rs"), source).unwrap();
    save("must-use-source.rs", source);
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for level in ["warning", "error"] {
        for format in ["human", "json"] {
            let mut cmd = Command::new("rustc");
            cmd.args([
                "--crate-name",
                "astra_must_use",
                "--emit=metadata",
                "--color=never",
                "--error-format",
                format,
                "main.rs",
            ]);
            if level == "error" {
                cmd.arg("-Dwarnings");
            }
            let output = cmd.current_dir(dir.path()).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if level == "error" { 1 } else { 0 })
            );
            let raw = String::from_utf8(output.stderr).unwrap();
            let name = format!("must-use-{level}-{format}");
            save(&format!("{name}.raw"), &raw);
            for (ending, body) in [("lf", raw.clone()), ("crlf", raw.replace('\n', "\r\n"))] {
                for (size, padding) in [
                    ("small", "".to_owned()),
                    ("medium", "Checking dependency\n".repeat(200)),
                ] {
                    let case = format!("{name}-{ending}-{size}");
                    for (i, v) in views(&case, &(padding.clone() + &body), level == "error")
                        .iter()
                        .enumerate()
                    {
                        let retained = v.matches("literal_detail").count();
                        rows.push(json!({"case":case,"consumer":i,"literal_rows":retained,"passed":retained>=2}));
                        if retained < 2 {
                            failures.push(format!("{case} consumer {i}: {retained} rows"));
                        }
                    }
                }
            }
        }
    }
    save(
        "must-use-results.json",
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn small_custom_children_always_keep_the_verbatim_floor() {
    let raw = include_str!("fixtures/rust_child_retention/must-use-error-human.raw");
    for ending in ["\n", "\r\n"] {
        let input = raw.replace('\n', ending);
        for view in views("small-custom", &input, true) {
            assert!(view.contains("full output shown verbatim"), "{view}");
            assert!(view.contains(&input), "{view}");
            assert_eq!(view.matches("literal_detail").count(), 3, "{view}");
        }
    }
}

#[test]
fn sharing_a_child_leaves_an_explicit_back_reference() {
    let mut input = "Checking dependency\n".repeat(200);
    for (site, label) in [(1, "first"), (2, "second"), (3, "third")] {
        input.push_str(&format!("error: distinct {label}\n  --> src/site{site}.rs:1:1\n   = note: `-D custom_literal_detail` implied by `-D warnings` with a custom suffix\n\n"));
    }
    for view in views("back-reference", &input, true) {
        assert_eq!(view.matches("with a custom suffix").count(), 1, "{view}");
        assert!(view.contains("[cause 1]\n error: distinct first"), "{view}");
        assert_eq!(
            view.matches("same policy line 1 as cause 1").count(),
            2,
            "{view}"
        );
        assert!(
            view.contains("error: distinct second") && view.contains("error: distinct third"),
            "{view}"
        );
    }
}

#[test]
fn a_custom_must_use_child_stays_literal_in_each_distinct_cause() {
    let raw = include_str!("fixtures/rust_child_retention/must-use-error-human.raw");
    let input = "Checking dependency\n".repeat(200) + raw;
    for view in views("custom-must-use", &input, true) {
        assert_eq!(view.matches("literal_detail").count(), 2, "{view}");
        assert!(!view.contains("[same policy line "), "{view}");
    }
}

#[test]
fn real_must_use_suffix_sibling_and_ansi_keep_both_children() {
    let dir = tempfile::tempdir().unwrap();
    let source = "#[must_use = \"`-D literal_detail` implied by `-D warnings` with a custom suffix\"]\nfn value() -> u8 { 1 }\nfn main() {\n value();\n value();\n value();\n}\n";
    std::fs::write(dir.path().join("main.rs"), source).unwrap();
    save("suffix-source.rs", source);
    for color in ["never", "always"] {
        let output = Command::new("rustc")
            .args([
                "--crate-name",
                "suffix_sibling",
                "--emit=metadata",
                "--color",
                color,
                "-Dwarnings",
                "main.rs",
            ])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let raw = String::from_utf8(output.stderr).unwrap();
        save(&format!("suffix-{color}.raw"), &raw);
        for (ending, body) in [("lf", raw.clone()), ("crlf", raw.replace('\n', "\r\n"))] {
            for padding in ["".to_owned(), "Checking dependency\n".repeat(200)] {
                for view in views(
                    &format!("suffix-{color}-{ending}-{}", padding.len()),
                    &(padding.clone() + &body),
                    true,
                ) {
                    assert!(view.matches("with a custom suffix").count() >= 2, "{view}");
                    assert!(!view.contains('\u{1b}'), "{view}");
                }
            }
        }
    }
}

#[test]
fn saved_astra_custom_children_keep_literal_rows_in_all_consumers() {
    for (name, raw) in [
        (
            "must-use-error-human",
            include_str!("fixtures/rust_child_retention/must-use-error-human.raw"),
        ),
        (
            "must-use-error-json",
            include_str!("fixtures/rust_child_retention/must-use-error-json.raw"),
        ),
        (
            "must-use-warning-human",
            include_str!("fixtures/rust_child_retention/must-use-warning-human.raw"),
        ),
        (
            "must-use-warning-json",
            include_str!("fixtures/rust_child_retention/must-use-warning-json.raw"),
        ),
        (
            "proc-macro-error-0-human",
            include_str!("fixtures/rust_child_retention/proc-macro-error-0-human.raw"),
        ),
        (
            "proc-macro-error-0-json",
            include_str!("fixtures/rust_child_retention/proc-macro-error-0-json.raw"),
        ),
        (
            "proc-macro-error-1-human",
            include_str!("fixtures/rust_child_retention/proc-macro-error-1-human.raw"),
        ),
        (
            "proc-macro-error-1-json",
            include_str!("fixtures/rust_child_retention/proc-macro-error-1-json.raw"),
        ),
        (
            "proc-macro-error-2-human",
            include_str!("fixtures/rust_child_retention/proc-macro-error-2-human.raw"),
        ),
        (
            "proc-macro-error-2-json",
            include_str!("fixtures/rust_child_retention/proc-macro-error-2-json.raw"),
        ),
        (
            "proc-macro-warning-0-human",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-0-human.raw"),
        ),
        (
            "proc-macro-warning-0-json",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-0-json.raw"),
        ),
        (
            "proc-macro-warning-1-human",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-1-human.raw"),
        ),
        (
            "proc-macro-warning-1-json",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-1-json.raw"),
        ),
        (
            "proc-macro-warning-2-human",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-2-human.raw"),
        ),
        (
            "proc-macro-warning-2-json",
            include_str!("fixtures/rust_child_retention/proc-macro-warning-2-json.raw"),
        ),
    ] {
        for ending in ["\n", "\r\n"] {
            for padding in ["".to_owned(), "Checking dependency\n".repeat(200)] {
                let input = padding + &raw.replace('\n', ending);
                for view in views(name, &input, true) {
                    assert!(
                        view.matches("literal_detail").count() >= 2,
                        "{name}: {view}"
                    );
                }
            }
        }
    }
}

#[test]
fn references_only_target_complete_visible_child_sets_within_the_budget() {
    let child = "   = note: `-D example` implied by `-D warnings` with a long shared child\n";
    let mut input = "Checking dependency\n".repeat(200);
    input.push_str(&format!(
        "error: {}\n  --> src/huge.rs:1:1\n{child}\n",
        "huge ".repeat(2000)
    ));
    for site in 2..8 {
        input.push_str(&format!(
            "error: distinct cause {site}\n  --> src/site{site}.rs:1:1\n{child}\n"
        ));
    }
    for budget in [1024, 2048, 4096, 8192, 16384] {
        let view =
            haider_tools::reduce_tool_output_with_budget("process_exec", &input, true, budget).text;
        assert!(
            haider_tools::provider_request_text_projection_bytes(&view) <= budget,
            "{view}"
        );
        for line in view.lines() {
            if let Some((ordinal, cause)) = line
                .trim()
                .strip_prefix("[same policy line ")
                .and_then(|reference| reference.strip_suffix(']'))
                .and_then(|reference| reference.split_once(" as cause "))
            {
                assert_eq!(ordinal, "1", "{view}");
                let anchor = format!("[cause {cause}]\n");
                let retained = view
                    .split_once(&anchor)
                    .unwrap_or_else(|| panic!("missing anchor {anchor}: {view}"))
                    .1;
                let end = retained
                    .find("[same policy line ")
                    .unwrap_or(retained.len());
                assert!(
                    retained[..end].contains("with a long shared child"),
                    "{view}"
                );
            }
        }
    }
}

#[test]
fn distinct_custom_child_sets_have_distinct_rendered_text() {
    for raw in [
        include_str!("fixtures/rust_child_retention/proc-macro-error-0-human.raw"),
        include_str!("fixtures/rust_child_retention/proc-macro-error-1-human.raw"),
        include_str!("fixtures/rust_child_retention/proc-macro-error-2-human.raw"),
    ] {
        let input = "Checking dependency\n".repeat(200) + raw;
        for view in views("distinct-children", &input, true) {
            let causes: Vec<_> = view
                .split("error: literal cause\n")
                .skip(1)
                .take(3)
                .collect();
            assert_eq!(causes.len(), 3, "{view}");
            let children: Vec<_> = causes
                .iter()
                .map(|cause| {
                    cause
                        .lines()
                        .take_while(|line| !line.trim_start().starts_with("error:"))
                        .filter(|line| line.trim_start().starts_with("= "))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect();
            assert!(
                children[0].contains("seed detail") && children[0].contains("literal_detail"),
                "{view}"
            );
            assert!(
                children[1].contains("literal_detail") && !children[1].contains("seed detail"),
                "{view}"
            );
            assert!(!children[2].contains("literal_detail"), "{view}");
            assert_ne!(children[0], children[1]);
            assert_ne!(children[1], children[2]);
        }
    }
}

#[test]
fn reference_markers_cannot_alias_literal_child_notes() {
    let policy = "`-D custom_detail` implied by `-D warnings` with a shared suffix";
    let input = "Checking dependency\n".repeat(200)
        + &format!(
            "error: seed\n  --> src/seed.rs:1:1\n   = note: {policy}\n\nerror: same\n  --> src/one.rs:1:1\n   = note: {policy}\n\nerror: same\n  --> src/two.rs:1:1\n   = note: same policy line 1 as cause 1\n\n"
        );
    save("reference-collision.input", &input);
    for view in views("reference-collision", &input, true) {
        let causes: Vec<_> = view.split("error: same\n").skip(1).collect();
        assert_eq!(causes.len(), 2, "{view}");
        assert!(
            causes[0].contains("\n[same policy line 1 as cause 1]"),
            "{view}"
        );
        assert!(
            !causes[0].contains("= note: same policy line 1 as cause 1"),
            "{view}"
        );
        assert!(
            causes[1].contains("= note: same policy line 1 as cause 1"),
            "{view}"
        );
        assert!(
            !causes[1].contains("\n[same policy line 1 as cause 1]"),
            "{view}"
        );
    }
}

#[test]
fn child_set_keys_include_multiline_continuations() {
    let policy = "   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#shared_policy\n   = note: `-D literal_detail` implied by `-D warnings`\n";
    let input = "Checking dependency\n".repeat(200)
        + &format!(
            "error: first cause\n  --> src/one.rs:1:1\n{policy}           first-only child continuation\n\nerror: second cause\n  --> src/two.rs:1:1\n{policy}\n"
        );
    save("multiline-child-set.input", &input);
    for view in views("multiline-child-set", &input, true) {
        assert_eq!(view.matches("literal_detail").count(), 2, "{view}");
        assert_eq!(
            view.matches("index.html#shared_policy").count(),
            2,
            "{view}"
        );
        assert!(view.contains("first-only child continuation"), "{view}");
        assert!(!view.contains("[same policy line "), "{view}");
    }
}
