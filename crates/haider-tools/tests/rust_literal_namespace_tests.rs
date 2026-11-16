#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/compact_view.rs"]
mod compact_view;
// Astra r4's revised paired probe, f062a3cc11ce7df2aa6641ddf05a1f76556fece916b139f1cfd9ba42c7597020.
// Evidence saving is optional; native library naming is portable, and reference
// target boundaries recognize the literal gutter. The four matrices are retained.
use haider_tools::{reduce_tool_output, reduce_tool_output_with_budget, task_completion_digest};
use serde_json::json;
use std::{path::PathBuf, process::Command};
fn save(name: &str, text: &str) {
    if let Some(path) = std::env::var_os("ASTRA_R4_OUT") {
        let path = PathBuf::from(path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(name), text).unwrap();
    }
}
fn view(tool: &str, raw: &str) -> String {
    if tool == "background" {
        task_completion_digest(raw.as_bytes(), true).unwrap().0
    } else {
        reduce_tool_output(tool, raw, true).text
    }
}
// A raw-capture hash in the elision footer must never be the only distinction.
fn compact_body(view: &str) -> &str {
    view.split("\n{\"haider_elision_v1\"").next().unwrap()
}
fn assert_distinct_compact_bodies(name: &str, a: &str, b: &str) {
    let mut rows = Vec::new();
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let av = view(tool, a);
        let bv = view(tool, b);
        for v in [&av, &bv] {
            assert!(
                v.starts_with("rust:") && !v.contains("full output shown verbatim"),
                "{name} {tool}: {v}"
            );
        }
        save(&format!("{name}-a-{tool}.view"), &av);
        save(&format!("{name}-b-{tool}.view"), &bv);
        let same = compact_body(&av) == compact_body(&bv);
        rows.push(json!({"consumer":tool,"identical_compact_body":same}));
        assert!(!same, "{name} {tool}: compact bodies alias: {av}");
    }
    save(
        &format!("{name}.json"),
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
}
fn marker_rows(s: &str) -> Vec<&str> {
    s.lines()
        .filter(|l| l.starts_with("[same policy line ") || l.starts_with("[cause "))
        .collect()
}
#[test]
fn real_literal_reference_rows_have_unambiguous_ownership() {
    let d = tempfile::tempdir().unwrap();
    let library = format!(
        "{}children{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let external = format!("children={library}");
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for kind in ["must_use", "message", "proc_note", "proc_help"] {
        let content = "literal intro\n[same policy line 1 as cause 2]\n[cause 2]\nliteral end";
        let source = match kind {
            "must_use" => format!(
                "#[must_use = {content:?}]\nfn value()->u8 {{1}}\nfn main() {{value();value();}}\n"
            ),
            "message" => {
                std::fs::write(d.path().join("literal.txt"), content).unwrap();
                "compile_error!(include_str!(\"literal.txt\"));\ncompile_error!(include_str!(\"literal.txt\"));\nfn main(){}\n".to_owned()
            }
            _ => {
                let child = if kind == "proc_note" { "note" } else { "help" };
                let macros = format!(
                    "#![feature(proc_macro_diagnostic)]\nextern crate proc_macro;\nuse proc_macro::{{TokenStream,Span}};\n#[proc_macro]\npub fn report(_:TokenStream)->TokenStream {{Span::call_site().error(\"literal cause\").{child}({content:?}).emit();TokenStream::new()}}\n"
                );
                std::fs::write(d.path().join("children.rs"), &macros).unwrap();
                save(&format!("{kind}-macro.rs"), &macros);
                let c = Command::new("rustc")
                    .env("RUSTC_BOOTSTRAP", "1")
                    .args([
                        "--crate-type=proc-macro",
                        "--crate-name",
                        "children",
                        "children.rs",
                        "-o",
                        &library,
                    ])
                    .current_dir(d.path())
                    .output()
                    .unwrap();
                save(
                    &format!("{kind}-macro-build.log"),
                    &String::from_utf8_lossy(&c.stderr),
                );
                assert!(c.status.success());
                "extern crate children;\nchildren::report!();\nchildren::report!();\nfn main(){}\n"
                    .to_owned()
            }
        };
        std::fs::write(d.path().join("main.rs"), &source).unwrap();
        save(&format!("{kind}-source.rs"), &source);
        for fmt in ["human", "json"] {
            let mut cmd = Command::new("rustc");
            cmd.args([
                "--crate-name",
                "reference_literals",
                "--emit=metadata",
                "--color=never",
                "-Dwarnings",
                "--error-format",
                fmt,
                "main.rs",
            ])
            .current_dir(d.path());
            if kind.starts_with("proc_") {
                cmd.args(["--extern", &external]);
            }
            let r = cmd.output().unwrap();
            assert_eq!(r.status.code(), Some(1));
            let raw = String::from_utf8(r.stderr).unwrap();
            save(&format!("{kind}-{fmt}.raw"), &raw);
            let bodies = if fmt == "json" {
                vec![
                    ("rustc", raw.clone()),
                    (
                        "cargo",
                        raw.lines()
                            .map(|l| {
                                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                                json!({"reason":"compiler-message","message":v}).to_string()
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                ]
            } else {
                vec![("human", raw.clone())]
            };
            for (ns, body) in bodies {
                for ending in ["lf", "crlf"] {
                    for size in ["small", "medium"] {
                        let input = format!(
                            "{}{}",
                            if size == "medium" {
                                "Checking dependency\n".repeat(200)
                            } else {
                                String::new()
                            },
                            if ending == "crlf" {
                                body.replace('\n', "\r\n")
                            } else {
                                body.clone()
                            }
                        );
                        for tool in ["process_exec", "shell", "user_command", "background"] {
                            let name = format!("literal-{kind}-{ns}-{ending}-{size}-{tool}");
                            let v = view(tool, &input);
                            save(&format!("{name}.view"), &v);
                            let naked = marker_rows(&v);
                            let pass = naked.is_empty();
                            results.push(json!({"case":name,"naked_markers":naked,"pass":pass}));
                            if !pass {
                                failures.push(name);
                            }
                        }
                    }
                }
            }
        }
    }
    save(
        "real-reference-literals.json",
        &serde_json::to_string_pretty(&results).unwrap(),
    );
    assert!(
        failures.is_empty(),
        "unowned literal reference rows: {}",
        failures.join(", ")
    );
}
#[test]
fn structured_reference_literals_keep_field_ownership() {
    let mut results = Vec::new();
    let mut fails = Vec::new();
    for level in ["error", "warning"] {
        for field in [
            "message",
            "note",
            "help",
            "suggestion",
            "label",
            "replacement",
            "macro",
        ] {
            for marker in ["[same policy line 1 as cause 2]", "[cause 2]"] {
                for position in ["single", "continuation"] {
                    let text = if position == "single" {
                        marker.to_string()
                    } else {
                        format!("literal intro\n{marker}\nliteral end")
                    };
                    let span = json!({"file_name":"main.rs","line_start":1,"line_end":1,"column_start":1,"column_end":2,"byte_start":0,"byte_end":1,"is_primary":true,"text":[{"text":"value();","highlight_start":1,"highlight_end":2}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null});
                    let mut r = json!({"$message_type":"diagnostic","level":level,"code":null,"message":"literal cause","spans":[span],"children":[],"rendered":null});
                    match field {
                        "message" => r["message"] = json!(text),
                        "label" => r["spans"][0]["label"] = json!(text),
                        "replacement" => r["spans"][0]["suggested_replacement"] = json!(text),
                        "macro" => {
                            let inner = r["spans"][0].clone();
                            r["spans"][0]["expansion"] =
                                json!({"macro_decl_name":text,"span":inner,"def_site_span":null});
                        }
                        _ => {
                            r["children"] = json!([{"level":field,"message":text,"code":null,"spans":[],"children":[],"rendered":null}])
                        }
                    };
                    for namespace in ["rustc", "cargo"] {
                        let raw = if namespace == "rustc" {
                            r.to_string()
                        } else {
                            json!({"reason":"compiler-message","message":r}).to_string()
                        };
                        let independent=json!({"$message_type":"diagnostic","level":level,"code":null,"message":"independent cause","spans":[],"children":[],"rendered":null}).to_string();
                        let raw = raw + "\n" + &independent;
                        for tool in ["process_exec", "shell", "user_command", "background"] {
                            let v = view(tool, &raw);
                            let case = format!(
                                "{level}-{field}-{}-{position}-{namespace}-{tool}",
                                if marker.starts_with("[same") {
                                    "reference"
                                } else {
                                    "anchor"
                                }
                            );
                            save(&format!("structured-{case}.input"), &raw);
                            save(&format!("structured-{case}.view"), &v);
                            let pass = marker_rows(&v).is_empty();
                            results.push(
                                json!({"case":case,"pass":pass,"naked_markers":marker_rows(&v)}),
                            );
                            if !pass {
                                fails.push(case);
                            }
                        }
                    }
                }
            }
        }
    }
    save(
        "structured-reference-literals.json",
        &serde_json::to_string_pretty(&results).unwrap(),
    );
    assert!(fails.is_empty(), "unowned fields: {}", fails.join(", "));
}
#[test]
fn reference_targets_survive_selection_and_order() {
    let a = "   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#reference_detail\n";
    let b = "   = note: `-D reference_detail` implied by `-D warnings`\n";
    let mut checks = Vec::new();
    for giant in [false, true] {
        for level in ["error", "warning", "mixed"] {
            for count in [3, 12, 40] {
                let mut input = "Checking dependency\n".repeat(200);
                if level == "mixed" {
                    input.push_str("error: independent error\n  --> error.rs:1:1\n\n");
                }
                for n in 0..count {
                    let lev = if level == "mixed" { "warning" } else { level };
                    input.push_str(&format!("{lev}: distinct cause {n} {}\n  --> site{n}.rs:1:1\n{a}help: other child {n}\n{b}\n",if giant&&n==0 {"very large ".repeat(1600)}else{String::new()}));
                }
                for budget in [1024, 2048, 4096, 8192, 16384, 32768] {
                    for tool in ["process_exec", "shell", "user_command"] {
                        let v = reduce_tool_output_with_budget(tool, &input, true, budget).text;
                        let case = format!("targets-{giant}-{level}-{count}-{budget}-{tool}");
                        save(&format!("{case}.view"), &v);
                        let mut refs = 0;
                        for line in v.lines() {
                            if let Some((ordinal, cause)) = line
                                .strip_prefix("[same policy line ")
                                .and_then(|x| x.strip_suffix(']'))
                                .and_then(|x| x.split_once(" as cause "))
                            {
                                refs += 1;
                                let anchor = format!("[cause {cause}]\n");
                                let pos = v
                                    .find(&anchor)
                                    .unwrap_or_else(|| panic!("{case}: missing {anchor}\n{v}"));
                                let target = &v[pos + anchor.len()..];
                                let target = target
                                    .split("\n error:")
                                    .next()
                                    .unwrap()
                                    .split("\n warning:")
                                    .next()
                                    .unwrap();
                                let required = if ordinal == "1" {
                                    a.trim_end()
                                } else {
                                    assert_eq!(ordinal, "2");
                                    b.trim_end()
                                };
                                assert!(
                                    target.contains(required),
                                    "{case}: incomplete target {cause} line {ordinal}\n{v}"
                                );
                            }
                        }
                        checks.push(json!({"case":case,"references":refs,"passed":true}));
                    }
                }
            }
        }
    }
    save(
        "reference-targets.json",
        &serde_json::to_string_pretty(&checks).unwrap(),
    );
}

#[test]
fn mixed_structured_literal_cannot_alias_a_generated_reference() {
    let policy =
        "   = note: `-D reference_detail` implied by `-D warnings` with a shared custom suffix\n";
    let seed = format!("error: seed\n  --> seed.rs:1:1\n{policy}\n");
    let middle = format!("error: middle\n  --> middle.rs:1:1\n{policy}\n");
    let tail = format!("error: tail\n  --> tail.rs:1:1\n{policy}\n");
    let json_middle=json!({"$message_type":"diagnostic","level":"error","code":null,"message":"middle\n  --> middle.rs:1:1\n[same policy line 1 as cause 1]","spans":[],"children":[],"rendered":null}).to_string();
    let mut a = "Checking dependency\n".repeat(200) + &seed + &middle + &tail;
    let b = "Checking dependency\n".repeat(200) + &seed + &json_middle + "\n" + &tail;
    assert!(b.len() > a.len() + 10);
    let padding = "Checking ".to_owned() + &"x".repeat(b.len() - a.len() - 10) + "\n";
    a = padding + &a;
    assert_eq!(a.len(), b.len());
    save("alias-a.input", &a);
    save("alias-b.input", &b);
    let mut rows = Vec::new();
    let mut fails = Vec::new();
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let av = view(tool, &a);
        let bv = view(tool, &b);
        save(&format!("alias-a-{tool}.view"), &av);
        save(&format!("alias-b-{tool}.view"), &bv);
        rows.push(json!({"consumer":tool,"identical":compact_body(&av)==compact_body(&bv)}));
        if compact_body(&av) == compact_body(&bv) {
            fails.push(tool);
        }
    }
    save(
        "mixed-alias.json",
        &serde_json::to_string_pretty(&rows).unwrap(),
    );
    assert!(
        fails.is_empty(),
        "different compiler children render identical: {}",
        fails.join(", ")
    );
}

// Source-derived siblings use the accepted structured interface. These are
// synthetic metadata fixtures, not claims about normal Rust identifiers.
#[test]
fn every_literal_field_and_recursive_child_keeps_its_namespace() {
    let markers = [
        "[cause 2]",
        "[same policy line 1 as cause 2]",
        "[2]",
        "[same cause: 2 diagnostics; additional locations]",
        "[no source span]",
        "[... diagnostic block shortened; complete block in capture ...]",
        "2 more omitted; page with task_output",
        "call list_tools({\"filter\":\"task_output\"}) first, then task_output for the capture",
    ];
    for field in [
        "message",
        "note",
        "help",
        "suggestion",
        "nested_note",
        "label",
        "replacement",
        "macro",
        "source",
        "applicability",
        "package",
        "target",
        "child_level",
        "child_code",
    ] {
        for marker in markers {
            for ending in ["\n", "\r\n"] {
                let value = format!("literal intro{ending}{marker}{ending}literal end");
                let span = json!({"file_name":"main.rs","line_start":1,"line_end":1,"column_start":1,"column_end":2,"byte_start":0,"byte_end":1,"is_primary":true,"text":[{"text":"value();","highlight_start":1,"highlight_end":2}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null});
                let child = json!({"level":"note","message":"child detail","code":null,"spans":[],"children":[],"rendered":null});
                let mut r = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"literal cause","spans":[span],"children":[],"rendered":null});
                match field {
                    "message" => r["message"] = json!(value),
                    "label" => r["spans"][0]["label"] = json!(value),
                    "replacement" => r["spans"][0]["suggested_replacement"] = json!(value),
                    "source" => r["spans"][0]["text"][0]["text"] = json!(value),
                    "applicability" => {
                        r["spans"][0]["suggested_replacement"] = json!("repair");
                        r["spans"][0]["suggestion_applicability"] = json!(value);
                    }
                    "macro" => {
                        let inner = r["spans"][0].clone();
                        r["spans"][0]["expansion"] =
                            json!({"macro_decl_name":value,"span":inner,"def_site_span":null});
                    }
                    "package" | "target" => {}
                    "child_level" => {
                        let mut child = child.clone();
                        child["level"] = json!(value);
                        r["children"] = json!([child]);
                    }
                    "child_code" => {
                        let mut child = child.clone();
                        child["code"] = json!({"code":value,"explanation":null});
                        r["children"] = json!([child]);
                    }
                    "nested_note" => {
                        let mut nested = child.clone();
                        nested["message"] = json!(value);
                        let mut parent = child.clone();
                        parent["children"] = json!([nested]);
                        r["children"] = json!([parent]);
                    }
                    _ => {
                        r["children"] = json!([{"level":field,"message":value,"code":null,"spans":[],"children":[],"rendered":null}])
                    }
                }
                for wrapper in ["rustc", "cargo"] {
                    let mut event = if wrapper == "cargo" || matches!(field, "package" | "target") {
                        json!({"reason":"compiler-message","message":r})
                    } else {
                        r.clone()
                    };
                    if field == "package" {
                        event["package_id"] = json!(value);
                    }
                    if field == "target" {
                        event["target"] = json!({"name":value});
                    }
                    let independent = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"independent cause","spans":[],"children":[],"rendered":null});
                    let input = format!("{event}\n{independent}");
                    for tool in ["process_exec", "shell", "user_command", "background"] {
                        let v = view(tool, &input);
                        assert!(
                            v.contains("literal intro") && v.contains("literal end"),
                            "{field} {wrapper} {tool}: {v}"
                        );
                        assert!(
                            !v.lines().any(|row| row == marker),
                            "literal field bypass: {field} {wrapper} {tool}: {v}"
                        );
                        if !matches!(field, "child_level" | "child_code") {
                            assert!(
                                v.lines()
                                    .any(|row| row.starts_with('|') && row.contains(marker)),
                                "missing literal continuation: {field} {wrapper} {tool}: {v}"
                            );
                        }
                        save(
                            &format!(
                                "sibling-{field}-{}-{}-{wrapper}-{tool}.view",
                                markers.iter().position(|x| *x == marker).unwrap(),
                                ending.len()
                            ),
                            &v,
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn a_message_continuation_and_a_real_child_note_are_distinct_in_compact_views() {
    let mut message = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"cause\nnote: detail","spans":[],"children":[],"rendered":null});
    let independent = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"independent cause","spans":[],"children":[],"rendered":null});
    let a = format!("{message}\n{independent}");
    message["message"] = json!("cause");
    message["children"] = json!([{"level":"note","message":"detail","code":null,"spans":[],"children":[],"rendered":null}]);
    let b = format!("{message}\n{independent}");
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let av = view(tool, &a);
        let bv = view(tool, &b);
        assert_ne!(av, bv, "{tool}: {av}");
        assert!(av.contains("\n|note: detail"), "{tool}: {av}");
        assert!(bv.contains("\n  note: detail"), "{tool}: {bv}");
    }
}

#[test]
fn compact_views_decode_arbitrary_literal_fields_without_collisions() {
    use compact_view::{Field, decode};
    let mut seed = 0x3510_ba9e_e1fa_72c9_u64;
    let alphabet = [
        'a', ' ', '\n', '\r', '\t', '\0', '\u{1b}', '\\', '|', '[', ']', ':', '"', 'é', '中',
    ];
    let mut values = vec![
        String::new(),
        "\n".to_owned(),
        "\r\n".to_owned(),
        "\u{1b}[31m".to_owned(),
        "  leading\n\ntrailing \n".to_owned(),
        "[cause 2]\n[same policy line 1 as cause 2]".to_owned(),
    ];
    for n in 0..256 {
        let mut value = String::new();
        for _ in 0..n % 63 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            value.push(alphabet[seed as usize % alphabet.len()]);
        }
        values.push(value);
    }
    for value in values {
        for field in ["message", "note", "label"] {
            let span = json!({"file_name":"main.rs","line_start":1,"line_end":1,"column_start":1,"column_end":2,"byte_start":0,"byte_end":1,"is_primary":true,"text":[],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null});
            let mut r = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"cause","spans":[span],"children":[],"rendered":null});
            match field {
                "message" => r["message"] = json!(value),
                "note" => {
                    r["children"] = json!([{"level":"note","message":value,"code":null,"spans":[],"children":[],"rendered":null}])
                }
                _ => r["spans"][0]["label"] = json!(value),
            }
            let independent = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"independent cause","spans":[],"children":[],"rendered":null});
            let raw = format!("{r}\n{independent}");
            let expected = format!(
                "{}{value}",
                match field {
                    "message" => "error: ",
                    "note" => " note: ",
                    _ => "  = label: ",
                }
            );
            for tool in ["process_exec", "shell", "user_command", "background"] {
                let v = view(tool, &raw);
                let decoded = decode(&v);
                assert!(
                    decoded.contains(&Field::Literal(expected.clone())),
                    "decoder lost {field} {value:?} in {tool}: {decoded:?}\n{v}"
                );
                assert!(
                    !decoded
                        .iter()
                        .any(|f| matches!(f,Field::Generated(row) if row==&expected)),
                    "literal was decoded as a generated row"
                );
            }
        }
    }
}

#[test]
fn structured_headers_quote_level_and_code_delimiters() {
    for (level, code) in [
        ("note[code]", None),
        ("note", Some("code")),
        ("note", Some("code]: text\n[cause 2]")),
        ("note\n[cause 2]", None),
    ] {
        let child = json!({"level":level,"message":"text","code":code.map(|code|json!({"code":code,"explanation":null})),"spans":[],"children":[],"rendered":null});
        let r = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"cause","spans":[],"children":[child],"rendered":null});
        let independent = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"other","spans":[],"children":[],"rendered":null});
        for tool in ["process_exec", "shell", "user_command", "background"] {
            let v = view(tool, &format!("{r}\n{independent}"));
            assert!(!v.lines().any(|row| row == "[cause 2]"), "{v}");
            let atom = |v: &str| {
                if !v.is_empty()
                    && v.chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':'))
                {
                    v.to_owned()
                } else {
                    json!(v).to_string()
                }
            };
            let expected = format!(
                " {}{}: text",
                atom(level),
                code.map(|c| format!("[{}]", atom(c))).unwrap_or_default()
            );
            assert!(
                compact_view::decode(&v).contains(&compact_view::Field::Literal(expected)),
                "{v}"
            );
        }
    }
}

#[test]
fn grouped_and_shortened_fields_never_detach_literal_continuations() {
    use compact_view::{Field, decode};
    let text = "source start\n[cause 2]\n\n   leading source end";
    let mut records = Vec::new();
    for site in 1..=3 {
        records.push(json!({"$message_type":"diagnostic","level":"error","code":null,"message":"same cause","children":[],"rendered":null,"spans":[{"file_name":format!("site{site}.rs"),"line_start":site,"line_end":site,"column_start":1,"column_end":2,"byte_start":site,"byte_end":site+1,"is_primary":true,"text":[{"text":text,"highlight_start":1,"highlight_end":2}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}]}).to_string());
    }
    let raw = records.join("\n");
    for tool in ["process_exec", "shell", "user_command"] {
        let v = reduce_tool_output_with_budget(tool, &raw, true, 32768).text;
        let decoded = decode(&v);
        assert!(v.contains("same cause: 3 diagnostics"), "{v}");
        assert_eq!(
            decoded
                .iter()
                .filter(|field| **field == Field::Literal(format!("  | {text}")))
                .count(),
            3,
            "source continuations lost: {decoded:?}"
        );
        for budget in [256, 512, 1024, 2048, 4096, 8192] {
            let v = reduce_tool_output_with_budget(tool, &raw, true, budget).text;
            let decoded = decode(&v); // An orphan continuation fails in the decoder.
            for field in decoded {
                if let Field::Generated(row) = field {
                    assert!(
                        !row.starts_with("[cause "),
                        "literal source became an annotation: {v}"
                    );
                }
            }
        }
    }
}

#[test]
fn saved_astra_compiler_messages_and_paired_causes_keep_literal_ownership() {
    for (name, raw) in [
        (
            "message-human.raw",
            include_str!("fixtures/rust_literal_namespace/message-human.raw"),
        ),
        (
            "proc_help-human.raw",
            include_str!("fixtures/rust_literal_namespace/proc_help-human.raw"),
        ),
        (
            "must_use-json.raw",
            include_str!("fixtures/rust_literal_namespace/must_use-json.raw"),
        ),
        (
            "proc_note-json.raw",
            include_str!("fixtures/rust_literal_namespace/proc_note-json.raw"),
        ),
        (
            "must_use-human.raw",
            include_str!("fixtures/rust_literal_namespace/must_use-human.raw"),
        ),
        (
            "proc_help-json.raw",
            include_str!("fixtures/rust_literal_namespace/proc_help-json.raw"),
        ),
        (
            "proc_note-human.raw",
            include_str!("fixtures/rust_literal_namespace/proc_note-human.raw"),
        ),
        (
            "message-json.raw",
            include_str!("fixtures/rust_literal_namespace/message-json.raw"),
        ),
    ] {
        for ending in ["\n", "\r\n"] {
            for padding in ["".to_owned(), "Checking dependency\n".repeat(200)] {
                let input = padding + &raw.replace('\n', ending);
                for tool in ["process_exec", "shell", "user_command", "background"] {
                    let v = view(tool, &input);
                    assert!(marker_rows(&v).is_empty(), "{name} {tool}: {v}");
                    assert!(
                        v.contains("literal intro") && v.contains("literal end"),
                        "{name} {tool}: {v}"
                    );
                    if name.ends_with("-json.raw") {
                        let decoded = compact_view::decode(&v);
                        assert!(decoded.iter().any(|field| matches!(field,compact_view::Field::Literal(text) if text.contains("literal intro\n[same policy line 1 as cause 2]\n[cause 2]\nliteral end"))),"{name} {tool}: {decoded:?}");
                    }
                }
            }
        }
    }
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let a = view(
            tool,
            include_str!("fixtures/rust_literal_namespace/alias-a.input"),
        );
        let b = view(
            tool,
            include_str!("fixtures/rust_literal_namespace/alias-b.input"),
        );
        assert_ne!(
            compact_body(&a),
            compact_body(&b),
            "{tool}: paired causes alias"
        );
    }
}

// Synthetic structured fixtures exercise field ownership across boundaries.
#[test]
fn literal_text_outside_a_cause_cannot_alias_its_label() {
    let seed = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"seed cause","spans":[],"children":[],"rendered":null});
    let mut last = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"last cause","spans":[{"file_name":"last.rs","byte_start":0,"byte_end":1,"line_start":2,"line_end":2,"column_start":1,"column_end":2,"is_primary":true,"text":[],"label":"detail","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":null});
    let a = format!("{}{seed}\n{last}\n", "Checking dependency\n".repeat(200));
    last["spans"][0]["label"] = serde_json::Value::Null;
    let b = format!(
        "{}{seed}\n{last}\n  = label: detail\n",
        "Checking dependency\n".repeat(200)
    );

    assert_distinct_compact_bodies("outside-label", &a, &b);
}

#[test]
fn recursive_child_ownership_is_visible_in_the_compact_view() {
    let note = |message: &str, children: serde_json::Value| json!({"level":"note","code":null,"message":message,"spans":[],"children":children,"rendered":null});
    let mut root = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"cause","spans":[],"children":[note("one",json!([note("two",json!([]))]))],"rendered":null});
    let other = json!({"$message_type":"diagnostic","level":"error","code":null,"message":"other cause","spans":[],"children":[],"rendered":null});
    let a = format!("{root}\n{other}\n");
    root["children"] = json!([note("one", json!([])), note("two", json!([]))]);
    let b = format!("{root}\n{other}\n");
    assert_distinct_compact_bodies("recursive-ownership", &a, &b);
}
