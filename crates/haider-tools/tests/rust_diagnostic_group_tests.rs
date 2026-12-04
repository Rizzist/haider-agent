#![allow(clippy::expect_used)]

#[path = "support/compact_view.rs"]
mod compact_view;
use compact_view::text as compiler_text;

use haider_tools::{
    OutputAdapter, provider_request_text_projection_bytes, reduce_tool_output,
    task_completion_digest,
};
#[path = "support/subset_wave.rs"]
mod subset_wave;
use subset_wave::wave_output_route;

use serde_json::{Value, json};

fn human(level: &str, file: &str, line: usize, help: &str) -> String {
    format!(
        "{level}[E0308]: mismatched types\n  --> {file}:{line}:9\n   |\n{line} | let value: u64 = \"text\";\n   |                 ^^^^^^ expected `u64`, found `&str`\nhelp: {help}\n"
    )
}

fn span(file: &str, line: usize, label: &str) -> Value {
    json!({"file_name":file,"byte_start":line * 10,"byte_end":line * 10 + 6,
        "line_start":line,"line_end":line,"column_start":9,"column_end":15,
        "is_primary":true,"text":[{"text":"let value: u64 = \"text\";","highlight_start":9,"highlight_end":15}],
        "label":label,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null})
}

fn diagnostic(file: &str, line: usize) -> Value {
    json!({"reason":"compiler-message","package_id":"path+file:///workspace/a#0.1.0","target":{"name":"a"},
        "message":{"level":"error","code":{"code":"E0308","explanation":null},"message":"mismatched types",
        "spans":[span(file,line,"expected `u64`, found `&str`")],
        "children":[{"level":"help","code":null,"message":"choose a string type","spans":[],"children":[],"rendered":null}],
        "rendered":null}})
}

fn reduce(input: &str) -> String {
    let result = reduce_tool_output("process_exec", input, true);
    assert_eq!(
        result.adapter,
        wave_output_route::output_adapter("process_exec", input)
    );
    assert_eq!(result, reduce_tool_output("process_exec", input, true));
    result.text
}

fn json_pair(change: impl FnOnce(&mut Value)) -> String {
    let first = diagnostic("src/a.rs", 2);
    let mut second = diagnostic("src/b.rs", 20);
    change(&mut second);
    reduce(&format!("{first}\n{second}\n"))
}

#[test]
fn thirty_human_sites_across_five_files_show_one_cause_and_every_original_location() {
    let mut input = String::new();
    for n in 0..30 {
        input.push_str(&human(
            "error",
            &format!("src/file_{}.rs", n % 5),
            n + 2,
            "choose a string type",
        ));
    }
    input.push_str("error: could not compile `sample` due to 30 previous errors\n");
    let output = reduce(&input);
    assert_eq!(output.matches("error[E0308]: mismatched types").count(), 1);
    assert!(output.contains("same cause: 30 diagnostics"));
    assert!(output.contains("shown 30 of 30 errors"));
    for n in 0..30 {
        assert!(output.contains(&format!("--> src/file_{}.rs:{}:9", n % 5, n + 2)));
        assert!(output.contains(&format!("{} | let value: u64", n + 2)));
    }
}

#[test]
fn human_different_messages_help_notes_labels_and_replacements_remain_separate() {
    let first = human("error", "src/a.rs", 2, "choose a string type");
    let second = human("error", "src/b.rs", 3, "choose a string type");
    for changed in [
        second.replace("mismatched types", "different mismatch"),
        second.replace("choose a string type", "parse the input"),
        second.replace("expected `u64`", "expected `i64`"),
        second.replace("^^^^^^ expected", "------ expected"),
        format!("{second}   = note: a distinct bound\n"),
        format!("{second}3 + value.clone()\n"),
    ] {
        let output = reduce(&format!(
            "{}{}",
            "Checking dependency\n".repeat(200),
            first.clone() + &changed
        ));
        assert!(!output.contains("same cause:"));
        assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:3:9"));
    }
}

#[test]
fn json_same_code_different_messages_do_not_group() {
    let output = json_pair(|second| {
        second["message"]["message"] = json!("expected a string, found integer")
    });
    assert!(!output.contains("same cause:"));
    assert!(
        output.contains("mismatched types") && output.contains("expected a string, found integer")
    );
}

#[test]
fn human_groups_count_identical_duplicates_at_each_location() {
    let first = human("error", "src/a.rs", 2, "choose a string type");
    let second = human("error", "src/b.rs", 3, "choose a string type");
    let output = reduce(&format!("{first}{first}{second}{second}{second}"));
    assert!(output.contains("same cause: 5 diagnostics"), "{output}");
    assert!(output.contains("shown 5 of 5 errors"), "{output}");
    assert!(output.contains("3 identical duplicate blocks removed"));
    assert_eq!(output.matches("error[E0308]: mismatched types").count(), 1);
    assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:3:9"));

    // Identical-only copies retain the previous deduplication behavior.
    let repeated = format!("{first}{first}");
    assert!(reduce(&repeated).ends_with(&repeated));
    let output = reduce(&("Checking dependency\n".repeat(200) + &repeated));
    assert!(!output.contains("same cause:"));
    assert!(output.contains("1 identical duplicate blocks removed"));
    assert!(output.contains("shown 1 of 2 errors"));
}

#[test]
fn json_groups_count_identical_duplicates_at_each_location() {
    let first = diagnostic("src/a.rs", 2);
    let second = diagnostic("src/b.rs", 3);
    let output = reduce(&format!("{first}\n{first}\n{second}\n{second}\n{second}"));
    assert!(output.contains("same cause: 5 diagnostics"), "{output}");
    assert!(output.contains("shown 5 of 5 errors"), "{output}");
    assert!(output.contains("3 identical duplicate blocks removed"));
    assert_eq!(output.matches("error[E0308]: mismatched types").count(), 1);
    assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:3:9"));
}

#[test]
fn grouped_warning_duplicate_counts_respect_the_location_cap() {
    let error = human("error", "src/error.rs", 1, "choose a string type");
    let first = human("warning", "src/warning.rs", 2, "choose a string type");
    let second = human("warning", "src/warning.rs", 3, "choose a string type");
    let output = reduce(&(error.clone() + &first.repeat(12) + &second));
    assert!(output.contains("same cause: 13 diagnostics"), "{output}");
    assert!(output.contains("shown 1 of 1 errors, 13 of 13 warnings"));
    assert!(output.contains("11 identical duplicate blocks removed"));
    assert_eq!(output.matches("--> src/warning.rs:").count(), 2);
    assert!(output.contains("--> src/warning.rs:3:9"));
    assert!(output.contains("task_output"));

    let mut capped = error.clone() + &first.repeat(12);
    for line in 3..15 {
        capped.push_str(&human(
            "warning",
            "src/warning.rs",
            line,
            "choose a string type",
        ));
    }
    let output = reduce(&capped);
    assert!(output.contains("same cause: 24 diagnostics"), "{output}");
    assert!(output.contains("shown 1 of 1 errors, 21 of 24 warnings"));
    assert_eq!(output.matches("--> src/warning.rs:").count(), 10);
    assert_eq!(output.matches("--> src/warning.rs:2:9").count(), 1);
    assert!(!output.contains("--> src/warning.rs:14:9"));
    assert!(output.contains("task_output"));

    let different = second.replace("choose a string type", "choose an integer type");
    let output = reduce(&(error + &first.repeat(12) + &different));
    assert!(!output.contains("same cause:"));
    assert!(output.contains("13 warnings"));
    assert!(output.contains("src/warning.rs:2:9") && output.contains("src/warning.rs:3:9"));
}

#[test]
fn warning_location_cap_counts_sites_across_groups_with_duplicates() {
    let mut input = human("error", "src/error.rs", 1, "choose a string type")
        + &human("warning", "src/first.rs", 2, "choose a string type").repeat(12)
        + &human("warning", "src/first.rs", 3, "choose a string type");
    for line in 1..9 {
        input.push_str(&human(
            "warning",
            "src/second.rs",
            line,
            "choose an integer type",
        ));
    }
    let output = reduce(&input);
    assert!(
        output.contains("shown 1 of 1 errors, 21 of 21 warnings"),
        "{output}"
    );
    assert!(output.contains("same cause: 13 diagnostics"));
    assert!(output.contains("same cause: 8 diagnostics"));
    assert_eq!(output.matches("--> src/first.rs:").count(), 2);
    assert_eq!(output.matches("--> src/second.rs:").count(), 8);
    assert!(output.contains("task_output"));
}

#[test]
fn json_multiline_and_empty_excerpts_are_location_content() {
    for count in [0, 2, 5] {
        let output = json_pair(|second| {
            second["message"]["spans"][0]["line_end"] = json!(20 + count);
            second["message"]["spans"][0]["text"] = json!(
                (0..count)
                    .map(|n| json!({"text":format!("source line {n}"),"highlight_start":1,"highlight_end":3}))
                    .collect::<Vec<_>>()
            );
        });
        assert!(output.contains("same cause: 2 diagnostics"), "{output}");
        assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:20:9"));
        for n in 0..count {
            assert!(output.contains(&format!("source line {n}")));
        }
    }
}

#[test]
fn json_source_metadata_and_exact_numbers_ignore_plain_excerpt_rows() {
    for field in ["spans", "children"] {
        let mut first = diagnostic("src/a.rs", 2);
        if field == "children" {
            first["message"]["children"][0]["spans"] = json!([span("src/child.rs", 5, "child")]);
        }
        let path = if field == "spans" {
            "/message/spans/0/text"
        } else {
            "/message/children/0/spans/0/text"
        };
        first.pointer_mut(path).expect("source")[0]["future"] = json!("EXACT_NUMBER");
        let mut second = first.clone();
        second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
        let rows = second
            .pointer_mut(path)
            .expect("source")
            .as_array_mut()
            .expect("rows");
        rows.insert(
            0,
            json!({"text":"another line","highlight_start":1,"highlight_end":5}),
        );
        rows.push(json!({"text":"last line","highlight_start":2,"highlight_end":8}));
        for (a, b) in [
            ("18446744073709551616", "18446744073709551617"),
            ("0.100000000000000000001", "0.100000000000000000002"),
        ] {
            let left = first.to_string().replace("\"EXACT_NUMBER\"", a);
            let same = second.to_string().replace("\"EXACT_NUMBER\"", a);
            assert!(reduce(&format!("{left}\n{same}")).contains("same cause: 2 diagnostics"));
            let changed = second.to_string().replace("\"EXACT_NUMBER\"", b);
            assert!(!reduce(&format!("{left}\n{changed}")).contains("same cause:"));
        }
    }
}

#[test]
fn human_connector_labels_keep_primary_secondary_roles() {
    let site = |file: &str, marker: &str, label: &str, inline: bool| {
        let annotation = if inline {
            format!("   | {marker} {label}\n")
        } else {
            format!("   | {marker}\n   | |\n   | {label}\n")
        };
        format!(
            "error[E0308]: mismatched types\n  --> {file}:1:1\n   |\n1  | call(x)\n{annotation}help: choose a string type\n"
        )
    };
    for role in ["^^^^", "----"] {
        let first = site("src/a.rs", role, "expected a string", false);
        let other_role = if role.starts_with('^') {
            "----"
        } else {
            "^^^^"
        };
        let changed = site("src/b.rs", other_role, "expected a string", false);
        assert!(!reduce(&format!("{first}{changed}")).contains("same cause:"));
        let inline = site("src/c.rs", role, "expected a string", true);
        assert!(reduce(&format!("{first}{inline}")).contains("same cause: 2 diagnostics"));
        let different = site("src/d.rs", role, "expected an integer", false);
        assert!(!reduce(&format!("{first}{different}")).contains("same cause:"));
    }
}

#[test]
fn human_multiple_connector_labels_keep_each_span_role() {
    let site = |file: &str, left: &str, right: &str| {
        format!(
            "error[E0308]: mismatched types\n  --> {file}:1:1\n   |\n1  | call(a, b)\n   | {left}  {right}\n   | |     |\n   | |     found here\n   | expected here\nhelp: choose a string type\n"
        )
    };
    let first = site("src/a.rs", "^^^^", "----");
    let same = site("src/b.rs", "^^^^", "----");
    assert!(reduce(&format!("{first}{same}")).contains("same cause: 2 diagnostics"));
    let swapped = site("src/c.rs", "----", "^^^^");
    assert!(!reduce(&format!("{first}{swapped}")).contains("same cause:"));
}

#[test]
fn json_children_labels_source_metadata_and_code_explanations_are_part_of_cause() {
    for change in ["help", "note", "label", "unknown", "code"] {
        let output = json_pair(|second| match change {
            "help" => second["message"]["children"][0]["message"] = json!("parse the input"),
            "note" => second["message"]["children"]
                .as_array_mut()
                .expect("children")
                .push(
                    json!({"level":"note","message":"a distinct bound","spans":[],"children":[]}),
                ),
            "label" => second["message"]["spans"][0]["label"] = json!("different label"),
            "unknown" => second["message"]["future_metadata"] = json!("different"),
            _ => second["message"]["code"]["explanation"] = json!("different explanation"),
        });
        assert!(!output.contains("same cause:"), "merged {change}");
        assert_eq!(output.matches("error[E0308]: mismatched types").count(), 2);
    }
}

#[test]
fn json_numeric_metadata_never_merges_through_float_rounding() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["future"] = json!("DUPLICATE_NUMBERS");
    let mut second = diagnostic("src/b.rs", 20);
    second["message"]["future"] = json!("DUPLICATE_NUMBERS");
    let first = first.to_string().replace(
        "\"DUPLICATE_NUMBERS\"",
        "{\"n\":18446744073709551616,\"n\":18446744073709551617}",
    );
    let second = second.to_string().replace(
        "\"DUPLICATE_NUMBERS\"",
        "{\"n\":18446744073709551617,\"n\":18446744073709551616}",
    );
    assert!(!reduce(&format!("{first}\n{second}")).contains("same cause:"));
    for path in [
        "/message/future",
        "/message/code/future",
        "/message/spans/0/future",
        "/message/spans/0/text/0/future",
        "/message/children/0/future",
    ] {
        for (a, b) in [
            ("18446744073709551616", "18446744073709551617"),
            ("0.100000000000000000001", "0.100000000000000000002"),
        ] {
            let mut first = diagnostic("src/a.rs", 2);
            let mut second = diagnostic("src/b.rs", 20);
            // Use literal JSON numbers, avoiding Value's rounding in the probe.
            let (parent, field) = path.rsplit_once('/').expect("metadata path");
            first.pointer_mut(parent).expect("parent")[field] =
                json!({"line_start":"EXACT_NUMBER"});
            second.pointer_mut(parent).expect("parent")[field] =
                json!({"line_start":"EXACT_NUMBER"});
            let first = first.to_string().replace("\"EXACT_NUMBER\"", a);
            let different = second.to_string().replace("\"EXACT_NUMBER\"", b);
            assert!(
                !reduce(&format!("{first}\n{different}")).contains("same cause:"),
                "merged {path}: {a} vs {b}"
            );
            let identical = second.to_string().replace("\"EXACT_NUMBER\"", a);
            assert!(reduce(&format!("{first}\n{identical}")).contains("same cause: 2 diagnostics"));
        }
    }
}

#[test]
fn single_json_diagnostics_keep_the_previous_raw_rendering() {
    let wrapped = diagnostic("src/a.rs", 2);
    let mut direct = wrapped["message"].clone();
    direct["$message_type"] = json!("diagnostic");
    for event in [wrapped, direct] {
        let input = format!("{event}\n");
        assert_eq!(reduce_tool_output("process_exec", &input, true).text, input);
    }
    let input = format!(
        "running 1 test\ntest good ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n{}\n",
        diagnostic("src/a.rs", 2)
    );
    let output = reduce_tool_output("process_exec", &input, true);
    assert_eq!(output.adapter, OutputAdapter::Test);
    subset_wave::assert_wave(&input);
    assert!(output.text.contains(&diagnostic("src/a.rs", 2).to_string()));
    assert!(output.text.contains("1 passed"));
}

#[test]
fn json_object_key_order_does_not_change_the_cause() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["future"] = json!("ORDERED_METADATA");
    let mut second = diagnostic("src/b.rs", 20);
    second["message"]["future"] = json!("ORDERED_METADATA");
    let first = first
        .to_string()
        .replace("\"ORDERED_METADATA\"", "{\"a\":1,\"b\":{\"c\":2,\"d\":3}}");
    let second = second
        .to_string()
        .replace("\"ORDERED_METADATA\"", "{\"b\":{\"d\":3,\"c\":2},\"a\":1}");
    assert!(reduce(&format!("{first}\n{second}")).contains("same cause: 2 diagnostics"));
}

#[test]
fn json_control_characters_in_filenames_keep_each_complete_location_on_one_line() {
    let input = ["src/a\nline.rs", "src/b\tline.rs", "src/c\u{1b}line.rs"]
        .iter()
        .enumerate()
        .map(|(index, file)| diagnostic(file, index + 2).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let output = reduce(&input);
    assert!(compiler_text(&output).contains("same cause: 3 diagnostics"));
    assert!(compiler_text(&output).contains("\"src/a\\nline.rs\":2:9"));
    assert!(compiler_text(&output).contains("\"src/b\\tline.rs\":3:9"));
    assert!(compiler_text(&output).contains("\"src/c\\u{1b}line.rs\":4:9"));
    assert!(!compiler_text(&output).contains('\u{1b}'));
}

#[test]
fn human_numeric_repair_expressions_are_literal_without_a_source_gutter() {
    let first = human("error", "src/a.rs", 2, "choose a string type");
    let second = human("error", "src/b.rs", 3, "choose a string type");
    let literal = format!(
        "{first}help: replace with:\n3 + value.clone()\n{second}help: replace with:\n4 + value.clone()\n"
    );
    assert!(!reduce(&literal).contains("same cause:"));
    let diff = format!(
        "{first}help: replace with:\n   |\n3 + value.clone()\n{second}help: replace with:\n   |\n4 + value.clone()\n"
    );
    let output = reduce(&diff);
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("3 + value.clone()") && output.contains("4 + value.clone()"));
}

#[test]
fn malformed_protocol_shaped_json_keeps_the_raw_record() {
    for field in [
        "file",
        "coordinate",
        "span-array",
        "source",
        "label",
        "expansion",
        "child",
        "rendered",
        "code",
    ] {
        let mut event = diagnostic("src/a.rs", 2);
        match field {
            "file" => event["message"]["spans"][0]["file_name"] = json!(null),
            "coordinate" => event["message"]["spans"][0]["line_start"] = json!("2"),
            "span-array" => event["message"]["spans"][0] = json!([span("src/a.rs", 2, "label")]),
            "source" => event["message"]["spans"][0]["text"][0]["text"] = json!(false),
            "label" => event["message"]["spans"][0]["label"] = json!(17),
            "expansion" => {
                event["message"]["spans"][0]["expansion"] =
                    json!({"span":[],"macro_decl_name":"broken!"})
            }
            "child" => event["message"]["children"][0]["level"] = json!(3),
            "rendered" => event["message"]["rendered"] = json!({"unknown":"keep"}),
            _ => event["message"]["code"]["code"] = json!(false),
        }
        let input = format!("{event}\n");
        assert_eq!(
            reduce_tool_output("process_exec", &input, true).text,
            input,
            "changed {field}"
        );
    }
}

#[test]
fn human_source_excerpts_and_caret_layout_are_location_content() {
    let at = |file: &str, line: usize, source: &str, start: usize, width: usize, label: &str| {
        format!(
            "error[E0308]: mismatched types\n  --> {file}:{line}:{}\n   |\n{line} | {source}\n   | {}{} {label}\nhelp: choose a string type\n",
            start + 1,
            " ".repeat(start),
            "^".repeat(width)
        )
    };
    let label = "expected `u64`, found `&str`";
    // Different excerpts, expressions, caret columns/widths, tabs and Unicode
    // display widths are what is at each location, not the cause.
    for (source, start, width) in [
        ("repeated + repeated", 11, 8),
        ("alpha + bravo", 8, 5),
        ("repeated\t+ repeated", 10, 8),
        ("repeated🦀+ repeated", 10, 8),
    ] {
        let first = at("src/a.rs", 2, "let value: u64 = 1;", 17, 1, label);
        let second = at("src/b.rs", 300, source, start, width, label);
        let output = reduce(&format!("{first}{second}"));
        assert!(output.contains("same cause: 2 diagnostics"), "{source}");
        assert_eq!(output.matches("error[E0308]: mismatched types").count(), 1);
        // Every location and its own excerpt and caret row stay visible.
        assert!(
            output.contains("--> src/a.rs:2:18")
                && output.contains(&format!("--> src/b.rs:300:{}", start + 1))
        );
        assert!(compiler_text(&output).contains(&format!("300 | {source}")));
    }
    // The label is cause text, wherever its row is drawn.
    let first = at("src/a.rs", 2, "alpha + bravo", 0, 5, label);
    let second = at(
        "src/b.rs",
        3,
        "alpha + bravo",
        0,
        5,
        "expected `u64`, found `String`",
    );
    assert!(!reduce(&format!("{first}{second}")).contains("same cause:"));
    let below = "error[E0308]: mismatched types\n  --> src/c.rs:9:5\n   |\n9  |     call(x)\n   |     ^^^^ - expected due to this\n   |     |\n   |     expected `u64`, found `&str`\nhelp: choose a string type\n";
    let inline = "error[E0308]: mismatched types\n  --> src/d.rs:19:1\n   |\n19 | call(xyz)\n   | ^^^^ --- expected due to this\n   | |\n   | expected `u64`, found `&str`\nhelp: choose a string type\n";
    let output = reduce(&format!("{below}{inline}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    let other = inline.replace("expected due to this", "found due to this");
    assert!(!reduce(&format!("{below}{other}")).contains("same cause:"));
}

#[test]
fn human_same_cause_in_a_real_capture_groups_across_different_source_lines() {
    let input = include_str!("fixtures/output_corpus/26-clippy-gate-windows_clippy.log");
    let output = reduce(input);
    assert_eq!(
        output
            .matches("error[E0433]: cannot find type `SqliteStoreHandle` in this scope")
            .count(),
        1
    );
    assert!(output.contains("same cause: 16 diagnostics"), "{output}");
    let mut sites = 0;
    let mut lines = input.lines().peekable();
    while let Some(line) = lines.next() {
        if line == "error[E0433]: cannot find type `SqliteStoreHandle` in this scope" {
            let location = lines.next().expect("location");
            assert!(
                compiler_text(&output).lines().any(|kept| kept == location),
                "{location}"
            );
            sites += 1;
        }
    }
    assert_eq!(sites, 16);
    // Different causes in the same capture stay separate.
    assert!(output.contains("error[E0425]: cannot find type `SqliteStoreHandle` in this scope"));
    assert!(output.contains("error[E0422]: cannot find struct, variant or union type `SessionCreateCommand` in this scope"));
}

#[test]
fn json_reserved_keys_and_escaped_metadata_remain_literal() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["future"] =
        json!({"$serde_json::private::RawValue":"1", "escaped\\\"🦀":"same"});
    let mut second = first.clone();
    second["message"]["spans"][0] = span("src/b.rs", 20, "expected `u64`, found `&str`");
    assert!(reduce(&format!("{first}\n{second}")).contains("same cause: 2 diagnostics"));
    second["message"]["future"]["$serde_json::private::RawValue"] = json!("1.0");
    assert!(!reduce(&format!("{first}\n{second}")).contains("same cause:"));
}

#[test]
fn clippy_replacements_are_literal_even_when_they_look_like_locations() {
    for replacement in ["value.clone()", "src/b.rs:20:9"] {
        let mut first = diagnostic("src/a.rs", 2);
        first["message"]["code"]["code"] = json!("clippy::lint");
        first["message"]["spans"][0]["suggested_replacement"] = json!("src/a.rs:2:9");
        first["message"]["spans"][0]["suggestion_applicability"] = json!("MachineApplicable");
        let mut second = first.clone();
        second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
        second["message"]["spans"][0]["suggested_replacement"] = json!(replacement);
        let output = reduce(&format!("{first}\n{second}"));
        assert!(!output.contains("same cause:"));
        assert!(output.contains(replacement));
    }
}

#[test]
fn identical_clippy_replacement_templates_group() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["code"]["code"] = json!("clippy::lint");
    first["message"]["spans"][0]["suggested_replacement"] = json!("value.clone()");
    first["message"]["spans"][0]["suggestion_applicability"] = json!("MachineApplicable");
    let mut second = first.clone();
    second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
    second["message"]["spans"][0]["line_start"] = json!(20);
    second["message"]["spans"][0]["line_end"] = json!(20);
    let output = reduce(&format!("{first}\n{second}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert_eq!(output.matches("help: choose a string type").count(), 1);
    assert_eq!(output.matches("replacement: value.clone()").count(), 1);
}

#[test]
fn clippy_child_suggestions_and_applicability_remain_part_of_the_cause() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["code"]["code"] = json!("clippy::lint");
    let mut suggestion = span("src/a.rs", 2, "suggestion");
    suggestion["suggested_replacement"] = json!("value.clone()");
    suggestion["suggestion_applicability"] = json!("MachineApplicable");
    first["message"]["children"][0]["spans"] = json!([suggestion]);
    for field in ["suggested_replacement", "suggestion_applicability"] {
        let mut second = first.clone();
        second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
        second["message"]["children"][0]["spans"][0]["file_name"] = json!("src/b.rs");
        second["message"]["children"][0]["spans"][0][field] = if field == "suggested_replacement" {
            json!("other.clone()")
        } else {
            json!("MaybeIncorrect")
        };
        let output = reduce(&format!("{first}\n{second}"));
        assert!(!output.contains("same cause:"), "merged {field}");
        assert_eq!(
            output
                .matches("error[clippy::lint]: mismatched types")
                .count(),
            2
        );
    }
}

#[test]
fn direct_rustc_json_and_unicode_excerpts_group_regardless_of_highlight() {
    let wrapped = diagnostic("src/a.rs", 2);
    let mut direct = diagnostic("src/b.rs", 20)["message"].clone();
    direct["$message_type"] = json!("diagnostic");
    let output = reduce(&format!("{wrapped}\n{direct}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:20:9"));
    let mut first = diagnostic("src/猫.rs", 2)["message"].clone();
    first["$message_type"] = json!("diagnostic");
    first["spans"][0]["text"][0] = json!({"text":"猫 + 猫", "highlight_start":1,"highlight_end":2});
    let mut second = first.clone();
    second["spans"][0]["file_name"] = json!("src/狗.rs");
    second["spans"][0]["column_start"] = json!(5);
    second["spans"][0]["text"][0]["highlight_start"] = json!(5);
    second["spans"][0]["text"][0]["highlight_end"] = json!(6);
    let output = reduce(&format!("{first}\n{second}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("src/猫.rs:2:9") && output.contains("src/狗.rs:2:5"));
    second["spans"][0]["text"][0] =
        json!({"text":"狗 + 狗 + 狗", "highlight_start":3,"highlight_end":4});
    let output = reduce(&format!("{first}\n{second}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("| 猫 + 猫") && output.contains("| 狗 + 狗 + 狗"));
    second["spans"][0]["label"] = json!("a different label");
    assert!(!reduce(&format!("{first}\n{second}")).contains("same cause:"));
}

#[test]
fn macro_expansion_primary_secondary_child_and_definition_spans_survive_grouping() {
    let mut input = Vec::new();
    for n in [2, 20] {
        let mut event = diagnostic("src/a.rs", n);
        event["message"]["spans"][0]["expansion"] = json!({"macro_decl_name":"wrap!", "span":span("src/invoke.rs", n + 1,"invocation"),"def_site_span":span("src/macros.rs", n + 2,"definition")});
        event["message"]["children"][0]["spans"] =
            json!([span("src/bound.rs", n + 3, "required by this bound")]);
        event["message"]["spans"]
            .as_array_mut()
            .expect("spans")
            .push(span("src/secondary.rs", n + 4, "secondary"));
        input.push(event.to_string());
    }
    let output = reduce(&input.join("\n"));
    assert!(output.contains("same cause: 2 diagnostics"));
    for n in [2, 20] {
        for (file, offset) in [
            ("a", 0),
            ("invoke", 1),
            ("macros", 2),
            ("bound", 3),
            ("secondary", 4),
        ] {
            assert!(output.contains(&format!("src/{file}.rs:{}:9", n + offset)));
        }
    }
    assert!(output.contains("in this macro invocation: wrap!"));
    assert!(output.contains("required by this bound"));
}

#[test]
fn human_macro_and_secondary_spans_survive_grouping() {
    let mut input = String::new();
    for n in [2, 20] {
        input.push_str(&human("error", "src/a.rs", n, "choose a string type"));
        input.push_str(&format!("   ::: src/macros.rs:{}:1\n   = note: in this macro invocation\nnote: required by this bound\n  --> src/bound.rs:{}:4\n", n+1,n+2));
    }
    let output = reduce(&input);
    assert!(output.contains("same cause: 2 diagnostics"));
    for n in [2, 20] {
        assert!(output.contains(&format!("src/macros.rs:{}:1", n + 1)));
        assert!(output.contains(&format!("src/bound.rs:{}:4", n + 2)));
    }
}

#[test]
fn nested_macro_expansions_keep_all_invocations_and_definition_sites() {
    let mut input = Vec::new();
    for base in [1, 101] {
        let mut event = diagnostic("src/a.rs", base);
        let mut nested = span("src/nested.rs", base, "nested invocation");
        for depth in 1..=24 {
            let mut outer = span("src/nested.rs", base + depth, "nested invocation");
            outer["expansion"] = json!({"macro_decl_name":"wrap!", "span":nested,"def_site_span":span("src/definition.rs",base+depth,"definition")});
            nested = outer;
        }
        event["message"]["spans"][0]["expansion"] =
            json!({"macro_decl_name":"root!","span":nested,"def_site_span":null});
        input.push(event.to_string());
    }
    let output = reduce(&input.join("\n"));
    assert!(output.contains("same cause: 2 diagnostics"));
    for base in [1, 101] {
        for depth in 0..=24 {
            assert!(output.contains(&format!("src/nested.rs:{}:9", base + depth)));
            if depth > 0 {
                assert!(output.contains(&format!("src/definition.rs:{}:9", base + depth)));
            }
        }
    }
}

#[test]
fn json_span_roles_macro_names_and_unknown_source_fields_keep_causes_separate() {
    for field in ["role", "macro", "source"] {
        let mut first = diagnostic("src/a.rs", 2);
        first["message"]["spans"][0]["expansion"] = json!({"macro_decl_name":"a!","span":span("src/macros.rs",3,"invocation"),"def_site_span":null});
        let mut second = first.clone();
        second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
        match field {
            "role" => second["message"]["spans"][0]["is_primary"] = json!(false),
            "macro" => second["message"]["spans"][0]["expansion"]["macro_decl_name"] = json!("b!"),
            _ => second["message"]["spans"][0]["text"][0]["future_metadata"] = json!("different"),
        }
        let output = reduce(&format!("{first}\n{second}"));
        assert!(!output.contains("same cause:"), "merged {field}");
        assert_eq!(output.matches("error[E0308]: mismatched types").count(), 2);
    }
}

#[test]
fn levels_never_merge_and_errors_precede_warnings() {
    let input = format!(
        "{}{}",
        "Checking dependency\n".repeat(200),
        human("warning", "src/w.rs", 2, "choose a string type")
            + &human("error", "src/e.rs", 3, "choose a string type")
    );
    let output = reduce(&input);
    assert!(!output.contains("same cause:"));
    assert!(
        output.find("error[E0308]").expect("error")
            < output.find("warning[E0308]").expect("warning")
    );
    let output = json_pair(|second| second["message"]["level"] = json!("warning"));
    assert!(!output.contains("same cause:"));
}

#[test]
fn internal_compiler_error_json_keeps_its_exact_level_in_the_cause() {
    let mut first = diagnostic("src/a.rs", 2);
    first["message"]["level"] = json!("error: internal compiler error");
    first["message"]["code"] = Value::Null;
    first["message"]["message"] = json!("compiler failed");
    let mut second = first.clone();
    second["message"]["spans"][0]["file_name"] = json!("src/b.rs");
    let output = reduce(&format!("{first}\n{second}"));
    assert!(output.contains("same cause: 2 diagnostics"));
    second["message"]["level"] = json!("error");
    let output = reduce(&format!("{first}\n{second}"));
    assert!(!output.contains("same cause:"));
    assert!(output.contains("\"error: internal compiler error\": compiler failed"));
    assert!(output.contains("error: compiler failed"));
}

#[test]
fn grouped_warnings_with_errors_preserve_the_ten_location_cap_and_exact_total() {
    let mut input = human("error", "src/error.rs", 2, "choose a string type");
    for n in 2..32 {
        input.push_str(&human(
            "warning",
            "src/warning.rs",
            n,
            "choose a string type",
        ));
    }
    let output = reduce(&input);
    assert!(output.contains("30 warnings"));
    assert!(output.contains("shown 1 of 1 errors, 10 of 30 warnings"));
    assert_eq!(
        output.matches("warning[E0308]: mismatched types").count(),
        1
    );
    assert_eq!(output.matches("--> src/warning.rs:").count(), 10);
    assert!(output.contains("task_output"));
}

#[test]
fn multi_crate_groups_keep_each_crate_target_and_location() {
    let output = json_pair(|second| {
        second["package_id"] = json!("path+file:///workspace/b#0.1.0");
        second["target"]["name"] = json!("b");
    });
    assert!(output.contains("same cause: 2 diagnostics"));
    for needle in [
        "workspace/a#0.1.0",
        "workspace/b#0.1.0",
        "target: a",
        "target: b",
        "src/a.rs:2:9",
        "src/b.rs:20:9",
    ] {
        assert!(output.contains(needle), "missing {needle}");
    }
}

#[test]
fn json_rendered_presence_does_not_change_cause_or_drop_build_script_lines() {
    let first = diagnostic("src/a.rs", 2);
    let mut second = diagnostic("src/b.rs", 20);
    second["message"]["rendered"] = json!(human("error", "src/b.rs", 20, "choose a string type"));
    let output = reduce(&format!(
        "{{\"reason\":\"compiler-artifact\",\"target\":{{}}}}\nbuild script: regenerate bindings\n{first}\n{second}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"
    ));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("build script: regenerate bindings"));
    assert!(!output.contains("compiler-artifact"));
    assert!(output.contains("build-finished"));
}

#[test]
fn spanless_json_totals_are_control_records_but_macro_control_words_are_diagnostics() {
    let first = diagnostic("src/a.rs", 2);
    let second = diagnostic("src/b.rs", 20);
    let total = json!({"$message_type":"diagnostic","level":"error","message":"aborting due to 2 previous errors","code":null,"spans":[],"children":[],"rendered":null});
    let output = reduce(&format!("{first}\n{second}\n{total}"));
    assert!(output.starts_with("rust: 2 errors"));
    assert!(output.contains("aborting due to 2 previous errors"));
    let mut partial = total.clone();
    partial["message"] = json!("aborting due to 99 previous errors; 3 warnings emitted");
    for control in [
        partial.clone(),
        json!({"reason":"compiler-message","message":partial}),
    ] {
        let output = reduce(&format!("{first}\n{second}\n{control}"));
        assert!(output.contains("parsed 2 errors; rustc reported 99 errors"));
        assert!(output.contains("parsed 0 warnings; rustc reported 3 warnings"));
        assert!(!output.contains("all shown"));
        let terminal_input = control.to_string();
        subset_wave::assert_wave(&terminal_input);
        assert!(reduce(&terminal_input).contains("parsed 0 errors; rustc reported 99 errors"));
        let input = format!("running 1 test\n{control}\n");
        subset_wave::assert_wave(&input);
        let open_test = reduce_tool_output("process_exec", &input, true);
        assert_eq!(
            open_test.adapter,
            wave_output_route::output_adapter("process_exec", &input)
        );
        assert_eq!(open_test.text, input);
    }
    let mut macro_error = first.clone();
    macro_error["message"]["message"] = json!("aborting due to 2 previous errors");
    let output = reduce(&format!("{macro_error}\n{second}"));
    assert!(output.starts_with("rust: 2 errors"));
    assert!(output.contains("error[E0308]: aborting due to 2 previous errors"));
    let mut child_only = first.clone();
    child_only["message"]["message"] = json!("aborting due to 2 previous errors");
    child_only["message"]["code"] = Value::Null;
    child_only["message"]["spans"] = json!([]);
    child_only["message"]["children"][0]["spans"] =
        json!([span("src/child.rs", 11, "macro invocation")]);
    let mut other = child_only.clone();
    other["message"]["children"][0]["spans"][0]["line_start"] = json!(22);
    other["message"]["children"][0]["spans"][0]["line_end"] = json!(22);
    let output = reduce(&format!("{child_only}\n{other}"));
    assert!(output.starts_with("rust: 2 errors"));
    assert!(output.contains("same cause: 2 diagnostics"));
    assert!(output.contains("src/child.rs:11:9") && output.contains("src/child.rs:22:9"));
}

#[test]
fn thousand_locations_are_exact_and_small_digest_is_bounded_with_paging_hint() {
    let mut input = String::new();
    for n in 1..=1000 {
        input.push_str(&diagnostic("src/all.rs", n).to_string());
        input.push('\n');
    }
    let output = reduce(&input);
    assert!(output.contains("same cause: 1000 diagnostics"));
    assert!(output.contains("shown 1000 of 1000 errors"));
    for n in 1..=1000 {
        assert!(output.contains(&format!("--> src/all.rs:{n}:9")));
    }
    let (digest, complete) = task_completion_digest(input.as_bytes(), true).expect("digest");
    assert!(!complete);
    assert!(provider_request_text_projection_bytes(&digest) <= 4096);
    assert!(digest.contains("1000 errors"));
    assert!(digest.contains("capture") || digest.contains("task_output"));
    assert!(!digest.contains("shown 1000 of 1000 errors"));
}

#[test]
fn runtime_failures_are_not_cause_grouped() {
    let input = include_str!("fixtures/output_corpus/51-test-generated-test-many.log");
    let output = reduce_tool_output("process_exec", input, true);
    assert_eq!(output.adapter, OutputAdapter::Test);
    assert!(!output.text.contains("same cause:"));
    for line in input
        .lines()
        .filter(|line| line.contains(" ... FAILED") || line.contains("panicked at "))
    {
        assert!(output.text.contains(line));
    }
}

#[test]
fn cargo_test_compile_groups_keep_wave_attribution_in_mixed_output() {
    let test =
        "running 1 test\ntest good ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n";
    let human_errors = human("error", "src/a.rs", 2, "choose a string type")
        + &human("error", "src/b.rs", 20, "choose a string type");
    let json_errors = format!(
        "{}\n{}\n",
        diagnostic("src/a.rs", 2),
        diagnostic("src/b.rs", 20)
    );
    for errors in [human_errors, json_errors] {
        let input =
            format!("{test}{errors}error: could not compile `fixture` due to 2 previous errors\n");
        let output = reduce_tool_output("process_exec", &input, true);
        // Ownership and route come from the wave for this same mixed fixture.
        subset_wave::assert_wave(&input);
        assert_eq!(
            output.adapter,
            wave_output_route::output_adapter("process_exec", &input)
        );
        assert!(output.text.contains("src/a.rs") && output.text.contains("src/b.rs"));
        assert!(output.text.contains("1 passed"));
        // The compiler-only part still groups when no test section owns it.
        let grouped = reduce_tool_output("process_exec", &errors, true);
        assert!(grouped.text.contains("same cause: 2 diagnostics"));
        assert!(grouped.text.contains("src/a.rs:2:9") && grouped.text.contains("src/b.rs:20:9"));
    }
}

#[test]
fn single_human_diagnostic_and_non_rust_output_keep_existing_rendering() {
    let input = human("error", "src/a.rs", 2, "choose a string type");
    let output = reduce(&input);
    assert_eq!(output, input);
    for input in [
        "TypeError: invalid value\n  at script.ts:2:9\n",
        "plain output\n",
        "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\"}}\n",
    ] {
        let output = reduce_tool_output("process_exec", input, true);
        assert_ne!(output.adapter, OutputAdapter::RustCompiler);
        assert_eq!(output.text, input);
    }
}

#[test]
fn literal_grouping_markers_do_not_change_singleton_rendering_or_counts() {
    let input = human(
        "error",
        "src/a.rs",
        2,
        "[same cause: 99 diagnostics; additional locations]",
    );
    assert_eq!(reduce(&input), input);
    let giant = format!(
        "error[E0308]: literal [same cause: 99 diagnostics]\n  --> src/a.rs:2:9\n   | ^^^ expected type\nhelp: {}\n",
        "long repair text ".repeat(2000)
    );
    let (digest, complete) = task_completion_digest(giant.as_bytes(), true).expect("digest");
    assert!(!complete);
    subset_wave::assert_wave(&giant);
    assert!(digest.contains("error[E0308]: literal [same cause: 99 diagnostics]"));
    let (selected, _) =
        haider_tools::task_completion_digest_with_segments("", giant.as_bytes(), true, None)
            .expect("source-bearing digest");
    assert_eq!(selected.text, digest);
    for segment in selected.source.segments(digest.len()) {
        if let haider_tools::OutputSegment::Generated { range, .. } = segment {
            assert!(!digest[range].contains("same cause: 99 diagnostics"));
        }
    }
}

#[test]
fn human_line_endings_unicode_and_location_like_repair_text_do_not_broaden_groups() {
    let first = human("error", "src/猫.rs", 2, "replace with src/a.rs:2:9");
    for second in [
        human("error", "src/狗.rs", 20, "replace with src/b.rs:20:9"),
        human("error", "src/狗.rs", 20, "replace with src/a.rs:2:9").replace('\n', "\r\n"),
    ] {
        let output = reduce(&format!(
            "{}{}",
            "Checking dependency\n".repeat(200),
            first.clone() + &second
        ));
        assert!(!compiler_text(&output).contains("same cause:"));
    }
    let output = reduce(
        &(first
            + &human(
                "error",
                "C:\\source path\\猫.rs",
                20,
                "replace with src/a.rs:2:9",
            )),
    );
    assert!(compiler_text(&output).contains("same cause: 2 diagnostics"));
    assert!(compiler_text(&output).contains("C:\\source path\\猫.rs:20:9"));
}

#[test]
fn human_location_digit_width_padding_is_not_a_cause_difference() {
    let first = human("error", "src/a.rs", 2, "choose a string type")
        .replace("  -->", " -->")
        .replace("   |", "  |")
        + "  = note: required by this bound\n";
    let second = human("error", "src/b.rs", 200, "choose a string type")
        .replace("  -->", "   -->")
        .replace("   |", "    |")
        + "    = note: required by this bound\n";
    let output = reduce(&(first + &second));
    assert_eq!(output.matches("error[E0308]: mismatched types").count(), 1);
    assert!(output.contains("src/a.rs:2:9") && output.contains("src/b.rs:200:9"));
    assert!(output.contains("same cause: 2 diagnostics"));
}

/// The layout of rustc 1.95 output for moved `thing` values (as in a real
/// capture from the output-reducers AX proof): different source lines and
/// columns, the same labels and the same inline `.clone()` edit.
fn moved(line: usize, name: &str, edit: &str) -> String {
    let code = format!(
        "fn {name}() {{ let thing = String::from(\"{name}\"); drop(thing); println!(\"{{thing}}\"); }}"
    );
    let patched = code.replacen("drop(thing)", &format!("drop(thing{edit})"), 1);
    let row = |cells: &[(usize, &str)]| {
        let mut row = String::new();
        for (at, text) in cells {
            while row.chars().count() < *at {
                row.push(' ');
            }
            row.push_str(text);
        }
        row
    };
    let moved_at = code.find("thing =").expect("binding");
    let drop_at = code.find("(thing)").expect("drop") + 1;
    let use_at = code.find("{thing}").expect("use") + 1;
    let edit_at = patched.find(edit).expect("edit");
    let pad = " ".repeat(line.to_string().len());
    [
        "error[E0382]: borrow of moved value: `thing`".to_owned(),
        format!("{pad}--> src/main.rs:{line}:{}", use_at + 1),
        format!("{pad} |"),
        format!("{line} | {code}"),
        format!("{pad} | {}", row(&[(moved_at, "-----"), (drop_at, "-----"), (use_at, "^^^^^ value borrowed here after move")])),
        format!("{pad} | {}", row(&[(moved_at, "|"), (drop_at, "|")])),
        format!("{pad} | {}", row(&[(moved_at, "|"), (drop_at, "value moved here")])),
        format!("{pad} | {}", row(&[(moved_at, "move occurs because `thing` has type `String`, which does not implement the `Copy` trait")])),
        format!("{pad} |"),
        "help: consider cloning the value if the performance cost is acceptable".to_owned(),
        format!("{pad} |"),
        format!("{line} | {patched}"),
        format!("{pad} | {}", row(&[(edit_at, &"+".repeat(edit.len()))])),
        String::new(),
        String::new(),
    ]
    .join("\n")
}

#[test]
fn human_inline_suggestion_edits_group_by_the_inserted_text() {
    let input = [
        moved(2, "first", ".clone()"),
        moved(3, "second", ".clone()"),
        moved(4, "third", ".clone()"),
    ]
    .concat()
        + "error: could not compile `output_ax` (bin \"output_ax\") due to 3 previous errors\n";
    let output = reduce(&input);
    assert!(output.contains("same cause: 3 diagnostics"), "{output}");
    assert_eq!(
        output
            .matches("error[E0382]: borrow of moved value")
            .count(),
        1
    );
    for (line, name) in [(2, "first"), (3, "second"), (4, "third")] {
        assert!(output.contains(&format!("--> src/main.rs:{line}:")));
        // Each site keeps its own excerpt and its own patched line.
        assert!(output.contains(&format!(
            "{line} | fn {name}() {{ let thing = String::from(\"{name}\"); drop(thing);"
        )));
        assert!(output.contains(&format!(
            "{line} | fn {name}() {{ let thing = String::from(\"{name}\"); drop(thing.clone());"
        )));
    }
    // A different inserted text is a different repair.
    let input = moved(2, "first", ".clone()") + &moved(3, "second", ".to_owned()");
    assert!(!reduce(&input).contains("same cause:"));
    // Without a pure `+`/`~` marker row (or on non-ASCII source) the patched
    // line itself is the repair text and stays literal.
    let unmarked = moved(2, "first", ".clone()").replace("++++++++", "++++++++ note");
    let second = moved(3, "second", ".clone()").replace("++++++++", "++++++++ note");
    assert!(!reduce(&(unmarked + &second)).contains("same cause:"));
    let unicode = moved(2, "first", ".clone()").replace("\"first\"", "\"fürst\"");
    let second = moved(3, "second", ".clone()").replace("\"second\"", "\"sëcond\"");
    assert!(!reduce(&(unicode + &second)).contains("same cause:"));
}

fn labelled_site(file: &str, marker: &str, label: &str) -> String {
    format!(
        "error[E0308]: mismatched types\n  --> {file}:1:1\n   |\n1  | call(x)\n   | {marker} {label}\nhelp: choose a string type\n"
    )
}

fn grouped(first: &str, second: &str) -> bool {
    reduce(&format!("{first}{second}")).contains("same cause: 2 diagnostics")
}

#[test]
fn human_label_text_starting_with_drawing_characters_stays_literal() {
    for prefix in ["_", "/", "\\", "|", "^", "-"] {
        for label in [
            format!("{prefix}expected here"),
            format!("{prefix} expected here"),
        ] {
            let first = labelled_site("src/a.rs", "^^^^", &label);
            let plain = labelled_site("src/b.rs", "^^^^", "expected here");
            assert!(!grouped(&first, &plain), "label={label:?}");
            // The same literal label under a different caret width groups.
            let same = labelled_site("src/c.rs", "^^^^^^", &label);
            assert!(grouped(&first, &same), "label={label:?}");
        }
    }
    // A literal leading dash is not a secondary marker for the primary label.
    let primary = labelled_site("src/a.rs", "^^^^", "-expected here");
    let secondary = labelled_site("src/b.rs", "----", "expected here");
    assert!(!grouped(&primary, &secondary));
}

#[test]
fn human_drawing_only_labels_and_extra_spans_are_cause_content() {
    for label in ["_", "/", "\\", "|", "^", "-", "__", "^^"] {
        let first = labelled_site("src/a.rs", "^^^^", label);
        let unlabelled = labelled_site("src/b.rs", "^^^^", "");
        assert!(!grouped(&first, &unlabelled), "label={label:?}");
        let same = labelled_site("src/c.rs", "^^^^^^^^", label);
        assert!(grouped(&first, &same), "label={label:?}");
    }
    // Negative control: an unlabelled caret's width is location content.
    let first = labelled_site("src/a.rs", "^^^^", "");
    let wide = labelled_site("src/b.rs", "^^^^^^^^", "");
    assert!(grouped(&first, &wide));
}

#[test]
fn human_label_whitespace_is_literal_content() {
    for label in [
        " expected here",
        "expected here ",
        " expected here ",
        "\texpected here",
        "expected here\t",
        "\u{3000}expected here",
        "expected here\u{3000}",
        "\u{a0}expected here",
    ] {
        let first = labelled_site("src/a.rs", "^^^^", label);
        let plain = labelled_site("src/b.rs", "^^^^", "expected here");
        assert!(!grouped(&first, &plain), "label={label:?}");
        let same = labelled_site("src/c.rs", "^^^^^^", label);
        assert!(grouped(&first, &same), "label={label:?}");
    }
}

#[test]
fn human_label_drawing_prefix_and_token_multiplicity_stays_literal() {
    for (left, right) in [
        ("_", "__"),
        ("/", "//"),
        ("\\", "\\\\"),
        ("|", "||"),
        ("_/", "__/"),
        ("/_", "/__"),
        ("^expected", "^^expected"),
        ("-expected", "--expected"),
        ("_^expected", "__^expected"),
        ("/-expected", "//-expected"),
    ] {
        let first = labelled_site("src/a.rs", "^^^^", left);
        let different = labelled_site("src/b.rs", "^^^^^^", right);
        assert!(!grouped(&first, &different), "{left:?} vs {right:?}");
        let same = labelled_site("src/c.rs", "^^^^^^^^", left);
        assert!(grouped(&first, &same), "identical {left:?}");
    }
}

#[test]
fn human_label_and_edit_separators_are_literal_content() {
    let two_labels = "error[E0308]: mismatched types\n  --> src/a.rs:1:1\n   |\n1  | call(x)\n   | ^^^^ first\n   | ^^^^ second\nhelp: choose a string type\n";
    for joined in [
        "first\u{1f}^second",
        "first\u{1f}second",
        "first,L(Some('^'), true, \"second\")",
    ] {
        let one = labelled_site("src/b.rs", "^^^^", joined);
        assert!(!grouped(two_labels, &one), "label={joined:?}");
    }
    let edit = |file: &str, code: &str, markers: &str| {
        format!(
            "error[E0308]: mismatched types\n  --> {file}:1:1\n   |\n1  | call(x)\n   | ^^^^ expected here\nhelp: try the edit\n   |\n1  | {code}\n   | {markers}\n"
        )
    };
    let one_run = edit("src/a.rs", "a\u{1f}+b", "++++");
    let two_runs = edit("src/b.rs", "a b", "+ +");
    assert!(!grouped(&one_run, &two_runs));
    let one_run = edit("src/a.rs", "a\", '+', \"b", "+++++++++++");
    assert!(!grouped(&one_run, &two_runs));
    // Negative control: the same runs at another column still group.
    let shifted = edit("src/c.rs", "  a b", "  + +");
    assert!(grouped(&two_runs, &shifted));
}

#[test]
fn human_whitespace_only_filenames_keep_grouping_and_every_location() {
    let site = |file: &str, row: usize, prefix: &str, marker: &str| {
        format!(
            "error[E0308]: mismatched types\n  {prefix} {file}:{row}:1\n   |\n{row} | let thing: u64 = \"text\";\n   | {marker} expected `u64`, found `&str`\n\n"
        )
    };
    let names = [" ", "  ", "\t", "\u{00a0}", "\u{3000}"];
    for (prefix, marker) in [("-->", "^^^^"), (":::", "----")] {
        let input = names
            .iter()
            .enumerate()
            .map(|(n, file)| site(file, n + 1, prefix, marker))
            .collect::<String>();
        let output = reduce_tool_output("process_exec", &input, true).text;
        assert!(
            compiler_text(&output).contains("same cause: 5 diagnostics"),
            "prefix={prefix}: {output}"
        );
        for (n, file) in names.iter().enumerate() {
            assert!(
                compiler_text(&output).contains(&format!("  {prefix} {file}:{}:1", n + 1)),
                "{output}"
            );
        }
        let invalid = format!(
            "{}{}",
            site("", 1, prefix, marker),
            site("", 2, prefix, marker)
        );
        let output = reduce_tool_output("process_exec", &invalid, true).text;
        assert!(
            !compiler_text(&output).contains("same cause:"),
            "an absent filename must not become a source span: {output}"
        );
    }
}

#[test]
fn json_whitespace_only_warning_filenames_keep_quoted_locations() {
    let warning = |file: &str| {
        let mut value = diagnostic(file, 1)["message"].clone();
        value["$message_type"] = json!("diagnostic");
        value["spans"][0]["column_start"] = json!(1);
        value["level"] = json!("warning");
        value["code"] = json!({"code":"unused_variables","explanation":null});
        value["message"] = json!("unused variable: `thing`");
        value["spans"][0]["label"] = json!("`thing` is unused");
        value
    };
    // The accepted JSON schema permits an empty filename string; retain its
    // coordinates explicitly. Ordinary and internal-space filenames are controls.
    let names = [
        ("", true),
        (" ", true),
        ("\t", true),
        ("\n", true),
        ("\u{00a0}", true),
        ("\u{3000}", true),
        (" leading.rs", true),
        ("trailing.rs ", true),
        ("middle space.rs", false),
        ("src/plain.rs", false),
    ];
    let warnings = names
        .iter()
        .map(|(file, _)| format!("{}\n", warning(file)))
        .collect::<String>();
    let input = format!(
        "error[E0433]: missing type\n  --> src/error.rs:1:1\n   |\n1  | let value: Missing;\n   | ^^^^^^^ missing type\n\n{warnings}"
    );
    let output = reduce_tool_output("process_exec", &input, true).text;
    assert!(
        compiler_text(&output).contains("same cause: 10 diagnostics"),
        "{output}"
    );
    assert!(
        !compiler_text(&output).contains("[no source span]"),
        "an accepted filename string must retain its coordinates: {output}"
    );
    for (file, quoted) in names {
        let name = if quoted {
            format!("{file:?}")
        } else {
            file.to_owned()
        };
        assert!(
            compiler_text(&output).contains(&format!("--> {name}:1:1")),
            "filename={file:?} must remain distinguishable from layout padding: {output}"
        );
    }

    let span = |file: &str, primary: bool| {
        let mut span = diagnostic(file, 1)["message"]["spans"][0].clone();
        span["column_start"] = json!(1);
        span["is_primary"] = json!(primary);
        span
    };
    let mut first = diagnostic("src/root.rs", 1)["message"].clone();
    first["$message_type"] = json!("diagnostic");
    first["spans"][0]["expansion"] = json!({
        "macro_decl_name":"nested!",
        "span":span(" leading.rs", true),
        "def_site_span":span("", false),
    });
    first["spans"]
        .as_array_mut()
        .expect("fixture spans are an array")
        .push(span("\u{3000}", false));
    first["children"] = json!([{
        "message":"required by this bound", "level":"note", "code":null,
        "spans":[span("trailing.rs ", false)], "children":[], "rendered":null,
    }]);
    let mut second = first.clone();
    second["spans"][0]["file_name"] = json!("src/other.rs");
    let output = reduce_tool_output("process_exec", &format!("{first}\n{second}"), true).text;
    assert!(
        compiler_text(&output).contains("same cause: 2 diagnostics"),
        "{output}"
    );
    for (file, marker) in [
        (" leading.rs", "-->"),
        ("", ":::"),
        ("\u{3000}", ":::"),
        ("trailing.rs ", ":::"),
    ] {
        let location = format!("{marker} {file:?}:1:1");
        assert_eq!(
            compiler_text(&output).matches(&location).count(),
            2,
            "every child/secondary/macro span is retained per diagnostic: {output}"
        );
    }
}

#[test]
fn json_quoted_filename_literals_never_alias_escaped_paths() {
    for original in [
        "",
        " ",
        "\t",
        "\n",
        "\u{a0}",
        "\u{3000}",
        " leading.rs",
        "trailing.rs ",
    ] {
        let mut file = original.to_owned();
        for depth in 0..3 {
            let quoted_spelling = format!("{file:?}");
            // Both diagnostics have the same coordinates. Only the actual
            // filename differs, even when one name spells the other's display.
            let first = diagnostic(&file, 7);
            let second = diagnostic(&quoted_spelling, 7);
            let output = reduce(&format!("{first}\n{second}"));
            assert!(
                compiler_text(&output).contains("same cause: 2 diagnostics"),
                "depth={depth}, file={file:?}: {output}"
            );
            assert!(
                !compiler_text(&output).contains("identical duplicate blocks removed"),
                "distinct filenames are not duplicate sites: {output}"
            );
            for location in [
                format!("--> {quoted_spelling}:7:9"),
                format!("--> {quoted_spelling:?}:7:9"),
            ] {
                assert_eq!(
                    compiler_text(&output).matches(&location).count(),
                    1,
                    "depth={depth}, file={file:?}, location={location:?}: {output}"
                );
            }
            assert_eq!(
                compiler_text(&output).matches("--> ").count(),
                2,
                "{output}"
            );
            file = quoted_spelling;
        }
    }
    // An internal quote or a Windows separator cannot be confused with a
    // complete quoted filename. Preserve these ordinary raw location strings.
    for file in [
        r#"src/"literal".rs"#,
        r"C:\source path\猫.rs",
        "middle space.rs",
        "src/plain.rs",
    ] {
        let first = diagnostic("src/root.rs", 7);
        let second = diagnostic(file, 7);
        let output = reduce(&format!("{first}\n{second}"));
        assert!(
            compiler_text(&output).contains("same cause: 2 diagnostics"),
            "{output}"
        );
        assert!(
            compiler_text(&output).contains(&format!("--> {file}:7:9")),
            "{output}"
        );
    }
}

fn lint_site(level: &str, code: &str, file: &str, row: usize, prefix: &str, cue: &str) -> String {
    let marker = if prefix == "-->" { "^^^^^" } else { "-----" };
    let note = if cue.is_empty() {
        String::new()
    } else if let Some(flag) = cue.strip_prefix("cli:") {
        format!("   = note: requested on the command line with `{flag}`\n")
    } else if let Some(flag) = cue.strip_prefix("implied:") {
        format!("   = note: `{flag}` implied by `-D warnings`\n")
    } else {
        format!("   = note: `#[{cue}(unused_variables)]` on by default\n")
    };
    format!(
        "{level}{code}: unused variable: `thing`\n  {prefix} {file}:{row}:5\n   |\n{row} | let thing = 42;\n   |     {marker} unused variable\n{note}\n"
    )
}

#[test]
fn human_rust_lint_groups_ignore_filename_extension_and_span_role() {
    for file in [
        " ",
        "  ",
        "\t",
        "\u{a0}",
        "\u{3000}",
        "extensionless",
        "src/data.txt",
        r"C:\source path\unit",
    ] {
        for prefix in ["-->", ":::"] {
            for (level, cue) in [
                ("warning", "warn"),
                ("error", "deny"),
                ("error", "forbid"),
                ("warning", "expect"),
                ("warning", "cli:-W unused_variables"),
                ("warning", "cli:-Wunused_variables"),
                ("warning", "cli:--warn unused_variables"),
                ("warning", "cli:--warn=unused_variables"),
                ("warning", "cli:--force-warn unused_variables"),
                ("warning", "cli:--force-warn=unused_variables"),
                ("error", "cli:-D unused_variables"),
                ("error", "cli:-Dunused_variables"),
                ("error", "cli:--deny unused_variables"),
                ("error", "cli:--deny=unused_variables"),
                ("error", "cli:-F unused_variables"),
                ("error", "cli:-Funused_variables"),
                ("error", "cli:--forbid unused_variables"),
                ("error", "cli:--forbid=unused_variables"),
                ("error", "implied:-D unused_variables"),
            ] {
                for first_note_only in [true, false] {
                    let input = (1..=3)
                        .map(|row| {
                            lint_site(
                                level,
                                "",
                                file,
                                row,
                                prefix,
                                if !first_note_only || row == 1 {
                                    cue
                                } else {
                                    ""
                                },
                            )
                        })
                        .collect::<String>();
                    let output = if cue.starts_with("implied:") {
                        // Small policy-bearing captures keep every original
                        // child verbatim, independent of policy classification.
                        let small = reduce_tool_output("process_exec", &input, level == "error");
                        assert_eq!(small.text, input);
                        assert!(small.text.contains(&input));
                        // Keep the filename/span-role grouping check on the
                        // compact view outside the small-capture floor.
                        let medium = "Checking dependency\n".repeat(200) + &input;
                        reduce_tool_output("process_exec", &medium, level == "error")
                    } else {
                        reduce_tool_output("process_exec", &input, level == "error")
                    };
                    let count = if first_note_only { 2 } else { 3 };
                    assert_eq!(
                        output.adapter,
                        wave_output_route::output_adapter("process_exec", &input),
                        "{input}"
                    );
                    assert!(
                        output
                            .text
                            .contains(&format!("same cause: {count} diagnostics")),
                        "{}",
                        output.text
                    );
                    for row in 1..=3 {
                        assert!(
                            compiler_text(&output.text)
                                .contains(&format!("  {prefix} {file}:{row}:5")),
                            "{}",
                            output.text
                        );
                    }
                }
                if level == "warning" {
                    let singleton = lint_site(level, "", file, 1, prefix, cue);
                    let distinct = singleton.clone() + &lint_site(level, "", file, 2, prefix, "");
                    // A lint note is cause metadata. Without a repeated cause,
                    // retain the old generic rendering, including singletons.
                    for input in [singleton, distinct] {
                        let output = reduce_tool_output("process_exec", &input, false);
                        assert_eq!(output.adapter, OutputAdapter::Generic);
                        assert_eq!(output.text, input);
                    }
                }
            }
            // A Rust-like layout alone does not identify its language.
            let ambiguous = lint_site("warning", "", file, 1, prefix, "")
                + &lint_site("warning", "", file, 2, prefix, "");
            let output = reduce_tool_output("process_exec", &ambiguous, false);
            assert_eq!(output.adapter, OutputAdapter::Generic);
            assert_eq!(output.text, ambiguous);
            for cue in [
                "cli:-X unused_variables",
                "cli:--warnish unused_variables",
                "cli:--force-warnish unused_variables",
                "cli:-W",
                "cli:--warn=",
            ] {
                let input = lint_site("warning", "", file, 1, prefix, cue)
                    + &lint_site("warning", "", file, 2, prefix, cue);
                let output = reduce_tool_output("process_exec", &input, false);
                assert_eq!(output.adapter, OutputAdapter::Generic, "{input}");
                assert_eq!(output.text, input);
            }
        }
    }
}

#[test]
fn human_coded_warning_groups_ignore_filename_extension() {
    for file in [
        " ",
        "\t",
        "\u{3000}",
        "extensionless",
        "src/data.txt",
        r"C:\source path\unit",
    ] {
        for prefix in ["-->", ":::"] {
            for code in ["[unused_variables]", "[clippy::unused_async]", "[E0308]"] {
                let first = lint_site("warning", code, file, 1, prefix, "");
                let second = lint_site("warning", code, file, 2, prefix, "");
                let output = reduce_tool_output("process_exec", &(first.clone() + &second), false);
                assert_eq!(
                    output.adapter,
                    wave_output_route::output_adapter("process_exec", &(first.clone() + &second))
                );
                assert!(
                    output.text.contains("same cause: 2 diagnostics"),
                    "{}",
                    output.text
                );
                for row in 1..=2 {
                    assert!(
                        compiler_text(&output.text).contains(&format!("{prefix} {file}:{row}:5")),
                        "{}",
                        output.text
                    );
                }
                for input in [
                    first.clone(),
                    first + &second.replace("unused variable: `thing`", "different warning"),
                ] {
                    let output = reduce_tool_output("process_exec", &input, false);
                    assert_eq!(output.adapter, OutputAdapter::Generic);
                    assert_eq!(output.text, input);
                }
            }
        }
    }
}

#[test]
fn rustc_warning_totals_are_controls_without_hiding_spanned_messages() {
    let warnings = (1..=3)
        .map(|row| lint_site("warning", "", "src/lint.rs", row, "-->", ""))
        .collect::<String>();
    for footer in [
        "warning: 3 warnings emitted\n".to_owned(),
        "warning: 3 warnings emitted\nwarning: `demo` (bin \"demo\") generated 3 warnings\n"
            .to_owned(),
    ] {
        let input = warnings.clone() + &footer;
        let output = reduce_tool_output("process_exec", &input, false).text;
        assert!(
            output.starts_with("rust: 0 errors, 3 warnings;"),
            "{output}"
        );
        assert!(output.contains("same cause: 3 diagnostics"), "{output}");
        for row in 1..=3 {
            assert!(
                output.contains(&format!("--> src/lint.rs:{row}:5")),
                "{output}"
            );
        }
        assert!(
            compiler_text(&output).contains(footer.trim_end()),
            "{output}"
        );
    }
    let single =
        lint_site("warning", "", "src/lint.rs", 1, "-->", "") + "warning: 1 warning emitted\n";
    let output = reduce_tool_output("process_exec", &single, false).text;
    assert_eq!(output, single);
    assert!(output.contains("--> src/lint.rs:1:5"), "{output}");

    for footer in [
        format!(
            "warning: {} warnings emitted\nwarning: 2 warnings emitted\n",
            usize::MAX
        ),
        format!("warning: {}0 warnings emitted\n", usize::MAX),
    ] {
        let output = reduce_tool_output("process_exec", &(warnings.clone() + &footer), false).text;
        assert!(
            output.contains("parsed 3 warnings; rustc total unknown (count overflow)"),
            "{output}"
        );
        assert!(
            compiler_text(&output).contains(footer.trim_end()),
            "{output}"
        );
    }
    // A real source span makes these literal diagnostic messages, including
    // totals with a Unicode digit or a suffix that is not part of rustc's footer.
    for message in [
        "3 warnings emitted",
        "1 warning emitted",
        "３ warnings emitted",
        "3 warnings emitted by macro",
    ] {
        let input = (1..=2)
            .map(|row| {
                lint_site("warning", "", "src/macro.rs", row, "-->", "")
                    .replace("unused variable: `thing`", message)
            })
            .collect::<String>();
        let output = reduce_tool_output("process_exec", &input, false).text;
        assert!(output.starts_with("rust: 0 errors, 2 warnings"), "{output}");
        assert!(output.contains("same cause: 2 diagnostics"), "{output}");
        assert!(output.contains(&format!("warning: {message}")), "{output}");
        for row in 1..=2 {
            assert!(
                output.contains(&format!("--> src/macro.rs:{row}:5")),
                "{output}"
            );
        }
    }
}

#[test]
fn json_warning_totals_keep_their_level_and_spanned_literal_diagnostics() {
    let warnings = (1..=3)
        .map(|row| {
            let mut event = diagnostic("src/lint.rs", row);
            event["message"]["level"] = json!("warning");
            event
        })
        .collect::<Vec<_>>();
    let mut total = warnings[0].clone();
    total["message"]["code"] = Value::Null;
    total["message"]["spans"] = json!([]);
    total["message"]["children"] = json!([]);
    total["message"]["rendered"] = Value::Null;
    for (message, expected_count) in [
        ("3 warnings emitted".to_owned(), "3 warnings;"),
        (
            "1 warning emitted".to_owned(),
            "parsed 3 warnings; rustc reported 1 warning",
        ),
        (
            format!("{}0 warnings emitted", usize::MAX),
            "parsed 3 warnings; rustc total unknown (count overflow)",
        ),
    ] {
        total["message"]["message"] = json!(message);
        let mut direct = total["message"].clone();
        direct["$message_type"] = json!("diagnostic");
        for footer in [total.clone(), direct] {
            let input = warnings
                .iter()
                .map(|event| format!("{event}\n"))
                .collect::<String>()
                + &format!("{footer}\n");
            let output = reduce_tool_output("process_exec", &input, false).text;
            assert!(output.starts_with("rust: 0 errors, "), "{output}");
            assert!(output.contains(expected_count), "{output}");
            assert!(output.contains("same cause: 3 diagnostics"), "{output}");
            assert!(output.contains(&format!("warning: {message}")), "{output}");
            for row in 1..=3 {
                assert!(
                    output.contains(&format!("--> src/lint.rs:{row}:9")),
                    "{output}"
                );
            }
        }
    }
    for message in [
        " 3 warnings emitted",
        "3 warnings emitted ",
        "3\twarnings emitted",
        "3 warnings emitted\n",
        "３ warnings emitted",
        "3 warnings emitted by macro",
    ] {
        total["message"]["message"] = json!(message);
        let input = format!("{total}\n");
        assert_eq!(
            reduce_tool_output("process_exec", &input, false).text,
            input
        );
    }
    total["message"]["message"] = json!("3 warnings emitted");
    total["message"]["spans"] = warnings[0]["message"]["spans"].clone();
    let mut second = total.clone();
    second["message"]["spans"][0]["file_name"] = json!("src/other.rs");
    let output = reduce_tool_output("process_exec", &format!("{total}\n{second}"), false).text;
    assert!(output.starts_with("rust: 0 errors, 2 warnings"), "{output}");
    assert!(output.contains("same cause: 2 diagnostics"), "{output}");
    assert!(output.contains("warning: 3 warnings emitted"), "{output}");
    assert!(output.contains("--> src/lint.rs:1:9"), "{output}");
    assert!(output.contains("--> src/other.rs:1:9"), "{output}");
}

#[test]
fn human_signature_control_tokens_are_literal_diagnostic_content() {
    let site = |file: &str, body: &str| {
        format!("error[E0308]: mismatched types\n  --> {file}:1:1\n{body}\n")
    };
    let pairs = [
        (
            "span",
            "error[E0308]: mismatched types\n--><span>\n  --> src/a.rs:1:1\n".to_owned(),
            site("src/b.rs", "  --> src/extra.rs:2:1"),
        ),
        (
            "labels",
            site("src/a.rs", r#"<labels>L(Some('^'), true, "expected"),R^"#),
            site("src/b.rs", "   |\n1 | x\n   | ^ expected"),
        ),
        (
            "source line",
            site("src/a.rs", "help: choose a value\n<line>| x"),
            site("src/b.rs", "help: choose a value\n1 | x"),
        ),
        (
            "edit",
            site("src/a.rs", "help: clone value\n<edit>[('+', \".clone()\")]"),
            site(
                "src/b.rs",
                "help: clone value\n1 | x.clone()\n  |  ++++++++",
            ),
        ),
        (
            "literal escape",
            site("src/a.rs", "<literal>\"--><span>\""),
            site("src/b.rs", "--><span>"),
        ),
    ];
    for (kind, first, different) in pairs {
        for ending in ["\n", "\r\n"] {
            let first = first.replace('\n', ending);
            let different = different.replace('\n', ending);
            let output = reduce(&(first.clone() + &different));
            assert!(
                !output.contains("same cause:"),
                "literal {kind} token must not impersonate a signature record: {output}"
            );
            let same = first.replace("src/a.rs", "src/same.rs");
            let output = reduce(&(first + &same));
            assert!(
                output.contains("same cause: 2 diagnostics"),
                "identical literal {kind} tokens must still group across locations: {output}"
            );
        }
    }
}

#[test]
fn json_warning_locations_never_come_from_diagnostic_text() {
    let fake = "literal text\n  --> forged.rs:404:1";
    let error = "error[E0001]: distinct error\n  --> src/error.rs:1:1\n\n";
    let views = |input: &str| {
        let background = "Compiling pointer-probe\n".repeat(200) + input;
        [
            ("foreground", reduce(input)),
            (
                "background",
                task_completion_digest(background.as_bytes(), true)
                    .expect("Rust background view")
                    .0,
            ),
        ]
    };
    for field in [
        "message",
        "code",
        "explanation",
        "label",
        "replacement",
        "applicability",
        "macro",
        "excerpt",
        "help",
        "note",
        "crate",
        "target",
        "rendered",
    ] {
        for selection in ["parent", "secondary", "child", "invocation", "definition"] {
            for direct in [false, true] {
                for copies in [1, 2] {
                    let mut input = error.to_owned();
                    let mut expected = Vec::new();
                    for row in 1..=copies {
                        let root = format!("src/root-{row}.rs");
                        let child = format!("src/child-{row}.rs");
                        let invocation = format!("src/invocation-{row}.rs");
                        let definition = format!("src/definition-{row}.rs");
                        let mut value = diagnostic(&root, row);
                        value["message"]["level"] = json!("warning");
                        value["message"]["spans"][0]["is_primary"] = json!(selection == "parent");
                        let mut child_span = span(&child, row, "child label");
                        child_span["is_primary"] = json!(selection == "child");
                        value["message"]["children"][0]["spans"] = json!([child_span]);
                        let mut invocation_span = span(&invocation, row, "invocation label");
                        invocation_span["is_primary"] = json!(selection == "invocation");
                        let mut definition_span = span(&definition, row, "definition label");
                        definition_span["is_primary"] = json!(selection == "definition");
                        value["message"]["spans"][0]["expansion"] = json!({
                            "macro_decl_name":"probe!", "span":invocation_span,
                            "def_site_span":definition_span,
                        });
                        match field {
                            "message" => value["message"]["message"] = json!(fake),
                            "code" => {
                                value["message"]["code"]["code"] =
                                    json!(format!("lint\n{fake}\nend"))
                            }
                            "explanation" => value["message"]["code"]["explanation"] = json!(fake),
                            "label" => value["message"]["spans"][0]["label"] = json!(fake),
                            "replacement" => {
                                value["message"]["spans"][0]["suggested_replacement"] = json!(fake)
                            }
                            "applicability" => {
                                value["message"]["spans"][0]["suggested_replacement"] =
                                    json!("literal replacement");
                                value["message"]["spans"][0]["suggestion_applicability"] =
                                    json!(fake);
                            }
                            "macro" => {
                                value["message"]["spans"][0]["expansion"]["macro_decl_name"] =
                                    json!(fake)
                            }
                            "excerpt" => {
                                value["message"]["spans"][0]["text"][0]["text"] = json!(fake)
                            }
                            "help" => value["message"]["children"][0]["message"] = json!(fake),
                            "note" => value["message"]["children"]
                                .as_array_mut()
                                .expect("children")
                                .push(json!({
                                    "level":"note", "code":null, "message":fake,
                                    "spans":[], "children":[], "rendered":null,
                                })),
                            "crate" => value["package_id"] = json!(fake),
                            "target" => value["target"]["name"] = json!(fake),
                            "rendered" => value["message"]["rendered"] = json!(fake),
                            _ => unreachable!(),
                        }
                        let selected = match selection {
                            "child" => child,
                            "invocation" => invocation,
                            "definition" => definition,
                            _ => root,
                        };
                        expected.push(format!("{selected}:{row}:9"));
                        if direct {
                            value = value["message"].clone();
                            value["$message_type"] = json!("diagnostic");
                        }
                        input.push_str(&format!("{value}\n"));
                    }
                    for (surface, output) in views(&input) {
                        for location in &expected {
                            assert!(
                                output.contains(location.as_str()),
                                "{surface} {field} {selection} {direct} {copies}: lost {location}\n{output}"
                            );
                        }
                        assert!(
                            !compact_view::decode(&output).iter().any(|field| matches!(field,
                                compact_view::Field::Literal(value) if value.lines().any(|line|
                                    (line.trim_start().starts_with("--> ") || line.trim_start().starts_with("::: ")) && line.contains("forged.rs:404:1")))),
                            "literal content became a warning pointer: {surface} {field} {selection} {direct} {copies}\n{output}"
                        );
                    }
                }
            }
        }
    }
    let mut spanless = diagnostic("src/unused.rs", 1);
    spanless["message"]["level"] = json!("warning");
    spanless["message"]["message"] = json!(fake);
    spanless["message"]["spans"] = json!([]);
    spanless["message"]["children"] = json!([]);
    for (surface, output) in views(&format!("{error}{spanless}\n")) {
        assert!(output.contains("[no source span]"), "{surface}: {output}");
        assert!(!output.contains("forged.rs:404:1"), "{surface}: {output}");
    }
}

#[test]
fn json_error_indexes_use_structured_spans_instead_of_literal_locations() {
    for (kind, fake) in [
        (
            "span",
            format!("mismatched types\n  --> {}.rs:404:1", "forged".repeat(3000)),
        ),
        (
            "attached_caret",
            format!("mismatched types\n | ^{}", "literal".repeat(3000)),
        ),
        (
            "message_caret",
            format!("mismatched types\n | ^^^ {}", "literal".repeat(3000)),
        ),
        ("source_caret", format!("^^^ {}", "literal".repeat(3000))),
    ] {
        for direct in [false, true] {
            let mut input = String::new();
            for (file, row) in [("src/actual-a.rs", 1), ("src/actual-b.rs", 2)] {
                let mut value = diagnostic(file, row);
                if kind == "source_caret" {
                    value["message"]["spans"][0]["text"][0]["text"] = json!(fake);
                } else {
                    value["message"]["message"] = json!(fake);
                }
                if direct {
                    value = value["message"].clone();
                    value["$message_type"] = json!("diagnostic");
                }
                input.push_str(&format!("{value}\n"));
            }
            for (surface, output) in [
                (
                    "foreground",
                    haider_tools::reduce_tool_output_with_budget(
                        "process_exec",
                        &input,
                        true,
                        4096,
                    )
                    .text,
                ),
                (
                    "background",
                    task_completion_digest(input.as_bytes(), true)
                        .expect("Rust background index")
                        .0,
                ),
            ] {
                assert!(
                    output.contains("error[E0308]: mismatched types"),
                    "{surface} {kind} {direct}: {output}"
                );
                assert!(
                    output.contains("src/actual-a.rs:1:9"),
                    "{surface} {kind} {direct}: {output}"
                );
                assert!(
                    output.contains("remaining locations in capture")
                        || (kind != "span" && output.contains("diagnostic block shortened")),
                    "{surface} {kind} {direct}: {output}"
                );
                assert!(
                    !output.contains(fake.strip_prefix("mismatched types\n").unwrap_or(&fake)),
                    "{surface} {kind} {direct}: {output}"
                );
                assert!(provider_request_text_projection_bytes(&output) <= 4096);
            }
        }
    }
}

#[test]
fn human_message_gutters_before_the_first_span_stay_literal() {
    let site = |file: &str, row: usize, preamble: &str| {
        format!(
            "error[E0308]: mismatched types\n{preamble}\n  --> {file}:{row}:1\n   |\n{row} | call(x)\n   | ^^^ actual label\n"
        )
    };
    let views = |input: &str| {
        let background = "Compiling preamble-probe\n".repeat(200) + input;
        [
            ("foreground", reduce(input)),
            (
                "background",
                task_completion_digest(background.as_bytes(), true)
                    .expect("Rust background preamble")
                    .0,
            ),
        ]
    };
    for (kind, first, different) in [
        ("caret width", " | ^^^ literal", " | ^^^^^ literal"),
        ("number", "1 | literal", "2 | literal"),
        ("source text", "1 | alpha", "1 | beta"),
        ("connectors", " | |", " | ||"),
        ("indent", " | ^^^ literal", "\t| ^^^ literal"),
        ("note indent", " = note: literal", "   = note: literal"),
        (
            "suggestion row",
            "help: keep literal\n1 | thing.clone()",
            "help: keep literal\n2 | thing.clone()",
        ),
    ] {
        for ending in ["\n", "\r\n"] {
            let first = site("src/a.rs", 1, first).replace('\n', ending);
            let different = site("src/b.rs", 2, different).replace('\n', ending);
            for (surface, output) in views(&(first.clone() + &different)) {
                assert!(
                    !output.contains("same cause:"),
                    "{surface} pre-span {kind} must stay literal: {output}"
                );
            }
            let same = first.replace("src/a.rs:1:1", "src/b.rs:2:1");
            for (surface, output) in views(&(first + &same)) {
                assert!(
                    output.contains("same cause: 2 diagnostics"),
                    "{surface} identical pre-span {kind} must still group: {output}"
                );
            }
        }
    }
    let preamble = format!(" | ^^^ {}", "literal".repeat(3000));
    let input = site("src/a.rs", 1, &preamble) + &site("src/b.rs", 2, &preamble);
    for role in ["primary", "secondary"] {
        let input = if role == "secondary" {
            input
                .replace("  -->", "  :::")
                .replace("^^^ actual label", "--- actual label")
        } else {
            input.clone()
        };
        for (surface, output) in [
            (
                "foreground",
                haider_tools::reduce_tool_output_with_budget("process_exec", &input, true, 4096)
                    .text,
            ),
            (
                "background",
                task_completion_digest(input.as_bytes(), true)
                    .expect("Rust background preamble index")
                    .0,
            ),
        ] {
            assert!(
                output.contains("src/a.rs:1:1")
                    && (role == "secondary" || output.contains("^^^ actual label")),
                "{surface} pre-span index: {role}: {output}"
            );
            assert!(
                output.contains("remaining locations in capture")
                    || output.contains("diagnostic block shortened"),
                "{surface} pre-span disclosure: {output}"
            );
            assert!(!output.contains(&preamble));
            assert!(provider_request_text_projection_bytes(&output) <= 4096);
        }
    }
}

#[test]
fn partial_libtest_json_records_use_wave_attribution_and_retain_source() {
    let spanned = diagnostic("src/partial.rs", 7);
    let mut error_total = spanned.clone();
    error_total["message"] = json!({"level":"error","code":null,
        "message":"aborting due to 99 previous errors", "spans":[],"children":[],"rendered":null});
    let mut warning_total = error_total.clone();
    warning_total["message"]["level"] = json!("warning");
    warning_total["message"]["message"] = json!("3 warnings emitted");
    for event in [spanned, error_total, warning_total] {
        for direct in [false, true] {
            let mut event = event.clone();
            if direct {
                event = event["message"].clone();
                event["$message_type"] = json!("diagnostic");
            }
            for banner in [
                "running 1 test",
                "running 0 tests",
                "running 42 tests",
                "  running 1 test",
                "Running unittests src/lib.rs (target/debug/deps/partial)",
                "  Running tests/partial.rs (target/debug/deps/partial)",
                "Running integration/custom (target/debug/deps/partial)",
                "Running tests\\partial.rs (target\\debug\\deps\\partial.exe)",
                "Doc-tests partial",
                "  Doc-tests partial",
            ] {
                for ending in ["\n", "\r\n"] {
                    let input = format!("{banner}{ending}{event}{ending}");
                    subset_wave::assert_wave(&input);
                    let output = reduce_tool_output("process_exec", &input, true);
                    assert_eq!(
                        output.adapter,
                        wave_output_route::output_adapter("process_exec", &input)
                    );
                    assert!(output.text.contains(&event.to_string()), "{}", output.text);
                    assert!(!output.text.starts_with("cargo test:"));
                }
            }
        }
    }
}

#[test]
fn partial_libtest_banner_controls_do_not_reclassify_other_output() {
    let event = diagnostic("src/ordinary.rs", 1);
    for banner in [
        "running tests",
        "running +1 test",
        "running 1  test",
        "running １ test",
        "running 18446744073709551616 tests",
        "Running 1 test",
        "Running `target/debug/command`",
        "Running source ()",
        "Running source (binary",
        "Doc-tests ",
    ] {
        let output = reduce_tool_output("process_exec", &format!("{banner}\n{event}\n"), true);
        let input = format!("{banner}\n{event}\n");
        subset_wave::assert_wave(&input);
        assert_eq!(
            output.adapter,
            wave_output_route::output_adapter("process_exec", &input),
            "{banner}"
        );
        assert!(output.text.contains(&event.to_string()));
    }
    for input in [
        "running 3 tests\n",
        "running 1 test\n{\"$message_type\":\"diagnostic\"}\n",
    ] {
        let output = reduce_tool_output("process_exec", input, false);
        assert_eq!(output.adapter, OutputAdapter::Generic);
        assert_eq!(output.text, input);
    }
    let input = human("error", "src/message.rs", 1, "choose a string type")
        .replace("mismatched types", "mismatched types\nrunning 1 test");
    assert_eq!(
        reduce_tool_output("process_exec", &input, true).adapter,
        OutputAdapter::RustCompiler
    );
    let mut literal = event.clone();
    literal["message"]["message"] = json!("running 1 test");
    assert_eq!(
        reduce_tool_output("process_exec", &literal.to_string(), true).adapter,
        wave_output_route::output_adapter("process_exec", &literal.to_string())
    );
    for launch in ["running 1 test", "Doc-tests partial"] {
        assert_eq!(
            reduce_tool_output("process_exec", &format!("{event}\n{launch}\n"), true).adapter,
            wave_output_route::output_adapter("process_exec", &format!("{event}\n{launch}\n")),
            "a compiler record before the suite opens follows the wave route"
        );
    }
}

#[test]
fn human_drawing_only_label_width_and_whitespace_are_literal() {
    let site = |level: &str, file: &str, marker: &str, label: &str, style: &str| {
        let annotation = match style {
            "inline" => format!("   | {marker} {label}\n"),
            "next row" => format!("   | {marker}\n   | {label}\n"),
            "connector" => format!("   | {marker}\n   | |\n   | {label}\n"),
            "outdented" => format!("   |       {marker}\n   |       |\n   | {label}\n"),
            _ => unreachable!(),
        };
        let column = if style == "outdented" { 7 } else { 1 };
        format!(
            "{level}[E0308]: mismatched types\n  --> {file}:1:{column}\n   |\n1  | call(value, extra_value)\n{annotation}help: choose a string type\n"
        )
    };
    let padding = "    Checking drawing-probe v0.1.0\n".repeat(180);
    let views = |input: &str| {
        [
            (
                "foreground",
                haider_tools::reduce_tool_output_with_budget("process_exec", input, true, 4096)
                    .text,
            ),
            (
                "background",
                haider_tools::task_completion_digest(input.as_bytes(), true)
                    .expect("Rust drawing-label digest")
                    .0,
            ),
        ]
    };
    for (left, right) in [
        ("^", "^^"),
        ("-", "--"),
        ("^ -", "^^ -"),
        ("- ^", "-- ^"),
        ("^ ", "^"),
        ("- ", "-"),
        ("", " "),
        (" ", "  "),
        ("_^", "__^"),
        ("/^", "//^"),
        ("\\-", "\\\\-"),
        ("|^", "||^"),
        ("^|", "^^|"),
        ("-\\", "--\\"),
        ("_ /", "/ _"),
        ("_ /", "_  /"),
        ("| _", "_ |"),
        ("^ -", "- ^"),
        ("_\n   | /", "/\n   | _"),
        ("^ \n   | -", "- \n   | ^"),
    ] {
        for level in ["error", "warning"] {
            for (marker, wider) in [("^^^^", "^^^^^^^^"), ("----", "--------")] {
                for style in ["inline", "next row", "connector", "outdented"] {
                    let column = if style == "outdented" { 7 } else { 1 };
                    for ending in ["\n", "\r\n"] {
                        let first =
                            site(level, "src/a.rs", marker, left, style).replace('\n', ending);
                        let different =
                            site(level, "src/b.rs", wider, right, style).replace('\n', ending);
                        for (surface, output) in views(&format!("{padding}{first}{different}")) {
                            assert!(
                                !output.contains("same cause:"),
                                "{surface} {level} {marker} {style} label {left:?} vs {right:?}: {output}"
                            );
                            assert!(
                                output.contains(&format!("src/a.rs:1:{column}"))
                                    && output.contains(&format!("src/b.rs:1:{column}")),
                                "{surface}: {output}"
                            );
                        }
                        let same =
                            site(level, "src/c.rs", wider, left, style).replace('\n', ending);
                        for (surface, output) in views(&format!("{padding}{first}{same}")) {
                            assert!(
                                output.contains("same cause: 2 diagnostics"),
                                "{surface} identical {level} {marker} {style} label {left:?}: {output}"
                            );
                            assert!(
                                output.contains(&format!("src/a.rs:1:{column}"))
                                    && output.contains(&format!("src/c.rs:1:{column}")),
                                "{surface}: {output}"
                            );
                        }
                    }
                }
            }
        }
    }
}

// A multiline human message can itself contain rows shaped like `--> f:l:c`
// or `::: f:l:c`. rustc writes one `-->` per diagnostic or child, first, so
// pointer-shaped rows directly before that `-->` are message text: they stay
// in the cause key and never become the location or the compact identity.
fn message_pointer_site(level: &str, file: &str, prefix: &str, row: usize) -> String {
    format!(
        "{level}: same error\n{prefix} fictional.rs:{row}:7\n  --> {file}:1:1\n   |\n1  | call(value)\n   | ^^^ actual label\n"
    )
}

fn message_pointer_views(input: &str) -> [(&'static str, String); 2] {
    let padded = "    Checking message-span-probe\n".repeat(180) + input;
    [
        (
            "foreground",
            haider_tools::reduce_tool_output_with_budget("process_exec", &padded, true, 4096).text,
        ),
        (
            "background",
            task_completion_digest(padded.as_bytes(), true)
                .expect("Rust message pointer digest")
                .0,
        ),
    ]
}

#[test]
fn human_message_pointer_rows_before_the_source_pointer_are_message_text() {
    let prefixes = [
        "-->", " -->", "  -->", "    -->", ":::", "::: ", "  :::", "\t-->",
    ];
    for level in ["error", "warning"] {
        for prefix in prefixes {
            for ending in ["\n", "\r\n"] {
                let site = |file: &str, row: usize| {
                    message_pointer_site(level, file, prefix, row).replace('\n', ending)
                };
                let differing = site("src/actual-a.rs", 40) + &site("src/actual-b.rs", 41);
                for (surface, view) in message_pointer_views(&differing) {
                    assert!(
                        !view.contains("same cause:"),
                        "{surface} {level} {prefix:?} {ending:?}: message coordinates differ\n{view}"
                    );
                    for pointer in ["--> src/actual-a.rs:1:1", "--> src/actual-b.rs:1:1"] {
                        assert!(
                            view.contains(pointer),
                            "{surface}: missing {pointer}\n{view}"
                        );
                    }
                }
                // Negative control: identical message text still groups, and
                // the shared message row is not repeated as a location.
                let same = site("src/actual-a.rs", 40) + &site("src/actual-b.rs", 40);
                for (surface, view) in message_pointer_views(&same) {
                    assert!(
                        view.contains("same cause: 2 diagnostics"),
                        "{surface} {level} {prefix:?} {ending:?}: identical messages\n{view}"
                    );
                    for pointer in ["--> src/actual-a.rs:1:1", "--> src/actual-b.rs:1:1"] {
                        assert!(
                            view.contains(pointer),
                            "{surface}: missing {pointer}\n{view}"
                        );
                    }
                    if surface == "foreground" {
                        assert_eq!(
                            view.matches("fictional.rs:40:7").count(),
                            1,
                            "{prefix:?}: message row is not a location\n{view}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn human_message_pointer_runs_and_child_messages_stay_message_text() {
    // A run of several message rows, mixing both markers, before the real
    // primary pointer; and a child note whose own multiline message quotes a
    // pointer just before the child's real pointer.
    let site = |file: &str, row: usize| {
        format!(
            "error[E0277]: trait bound\n  --> fictional-{row}.rs:1:1\n  ::: quoted-{row}.rs:2:2\n  --> {file}:3:5\n   |\n3  | bound(value)\n   | ^^^^^ unsatisfied\n   |\nnote: required by\n  --> child-quote-{row}.rs:9:9\n  --> src/lib.rs:10:1\n   |\n10 | fn bound<T: Trait>(t: T) {{}}\n   |             ^^^^^ required here\n"
        )
    };
    for (surface, view) in message_pointer_views(&(site("src/a.rs", 40) + &site("src/b.rs", 41))) {
        assert!(!view.contains("same cause:"), "{surface}: {view}");
        assert!(view.contains("--> src/a.rs:3:5") && view.contains("--> src/b.rs:3:5"));
    }
    for (surface, view) in message_pointer_views(&(site("src/a.rs", 40) + &site("src/b.rs", 40))) {
        assert!(
            view.contains("same cause: 2 diagnostics"),
            "{surface}: {view}"
        );
        assert!(view.contains("--> src/a.rs:3:5") && view.contains("--> src/b.rs:3:5"));
        if surface == "foreground" {
            for literal in ["fictional-40.rs", "quoted-40.rs", "child-quote-40.rs"] {
                assert_eq!(view.matches(literal).count(), 1, "{literal}\n{view}");
            }
        }
    }
}

#[test]
fn human_compact_identity_skips_message_pointer_rows() {
    let text = "same error\n".to_owned()
        + &(0..500)
            .map(|row| format!("  --> fictional-{row}.rs:404:7\n"))
            .collect::<String>();
    for level in ["error", "warning"] {
        let site = |file: &str| {
            format!(
                "{level}: {text}  --> {file}:1:1\n   |\n1  | call(value)\n   | ^^^ actual label\n"
            )
        };
        // Warnings are summarized by location only when an error is present.
        let error =
            "error[E0001]: distinct error\n  --> src/error.rs:1:1\n   |\n1  | x\n   | ^ here\n";
        let input = error.to_owned() + &site("src/actual-a.rs") + &site("src/actual-b.rs");
        for (surface, view) in [
            (
                "foreground",
                haider_tools::reduce_tool_output_with_budget("process_exec", &input, true, 4096)
                    .text,
            ),
            (
                "background",
                task_completion_digest(input.as_bytes(), true)
                    .expect("Rust message index digest")
                    .0,
            ),
        ] {
            assert!(
                view.contains("--> src/actual-a.rs:1:1"),
                "{surface} {level}: compact identity must use the source pointer\n{view}"
            );
            assert!(
                view.contains("--> src/actual-b.rs:1:1")
                    || view.contains("same cause: 2 diagnostics; remaining locations in capture"),
                "{surface} {level}: second site\n{view}"
            );
            if level == "error" {
                assert!(view.contains("^^^ actual label"), "{surface}: {view}");
            }
            assert!(
                provider_request_text_projection_bytes(&view) <= 4096,
                "{surface}"
            );
        }
    }
}

#[test]
fn human_message_row_spelled_like_the_pointer_keeps_the_caret_label() {
    // The message quotes the exact pointer row. Hundreds of child pointers
    // make even the shortened body too large, so the compact index is used:
    // it must take the label below the real pointer, not stop at the quote.
    let notes: String = (0..300)
        .map(|n| {
            format!(
                "note: also here\n  --> src/n{n}.rs:2:2\n   |\n2  | other\n   | --- note label\n"
            )
        })
        .collect();
    let input = format!(
        "error: same error\n  --> src/a.rs:1:1\n  --> src/a.rs:1:1\n   |\n1  | call(value)\n   | ^^^ actual label\n{notes}"
    );
    let view =
        haider_tools::reduce_tool_output_with_budget("process_exec", &input, true, 4096).text;
    assert!(view.contains("--> src/a.rs:1:1"), "{view}");
    assert!(view.contains("^^^ actual label"), "{view}");
    assert!(
        !view.contains("src/n299.rs"),
        "the compact index must be in use: {view}"
    );
}

#[test]
fn human_real_pointer_layouts_remain_locations() {
    // Negative controls for real rustc layouts: a primary pointer followed by
    // a secondary `:::` file (primary source unavailable), and a pointer with
    // no excerpt at all. These are locations, so differing coordinates still
    // group and every one of them is kept.
    let collapsed = |row: usize| {
        format!(
            "error[E0004]: non-exhaustive patterns\n  --> src/match.rs:{row}:5\n   |\n{row}  | match value {{\n   |       ^^^^^ pattern not covered\n   |\nnote: `Kind` defined here\n   --> src/kind.rs:{row}:0\n   ::: src/kind.rs:{}:4\n    |\n    = note: not covered\n",
            row + 30
        )
    };
    let unavailable = |row: usize| {
        format!(
            "error[E0277]: the trait bound is not satisfied\n  --> src/use.rs:{row}:9\n   |\n{row}  | takes(value);\n   |         ^^^^^ unsatisfied\n   |\nnote: required by a bound in `takes`\n  --> /rustc/0000/library/core/src/lib.rs:{row}:5\n"
        )
    };
    for (name, site) in [
        ("collapsed", &collapsed as &dyn Fn(usize) -> String),
        ("unavailable", &unavailable),
    ] {
        let view = reduce(&(site(10) + &site(20)));
        assert!(view.contains("same cause: 2 diagnostics"), "{name}: {view}");
        for row in [10, 20] {
            let first = site(row);
            for pointer in first.lines().filter(|line| {
                line.trim_start().starts_with("-->") || line.trim_start().starts_with(":::")
            }) {
                assert!(
                    view.contains(pointer.trim_start()),
                    "{name}: {pointer}\n{view}"
                );
            }
        }
    }
}

// Real rustc 1.95 layouts (captured in the lane evidence): every continuation
// row of a multiline message is indented to the message column, and may be
// followed by more message text before the real pointer.
#[test]
fn human_rustc_indented_message_rows_are_message_text() {
    let compile_error = |file: &str, row: usize| {
        format!(
            "error: same error\n       \n         --> fictional.rs:{row}:7\n           Tab\n --> {file}:1:1\n  |\n1 | compile_error!(\"same error\");\n  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n\n"
        )
    };
    let deprecated = |file: &str, row: usize| {
        format!(
            "warning: use of deprecated function `old`: first line\n           --> fictional.rs:{row}:9\n         last\n --> {file}:6:13\n  |\n6 | fn user() {{ old(); }}\n  |             ^^^\n  |\n  = note: `#[warn(deprecated)]` on by default\n\n"
        )
    };
    let gutter_note = |file: &str, row: usize| {
        format!(
            "error[E0277]: m\n --> {file}:4:15\n  |\n4 | fn main() {{ f(1u8); }}\n  |             - ^^^ the trait `T` is not implemented for `u8`\n  |             |\n  |             required by a bound introduced by this call\n  |\n  = note: first\n            --> fictional.rs:{row}:9\nhelp: this trait has no implementations, consider adding one\n --> src/lib.rs:2:1\n  |\n2 | trait T {{}}\n  | ^^^^^^^\n\n"
        )
    };
    let error = "error[E0001]: distinct error\n --> src/error.rs:1:1\n  |\n1 | x\n  | ^ here\n\n";
    for (name, site) in [
        (
            "compile_error",
            &compile_error as &dyn Fn(&str, usize) -> String,
        ),
        ("deprecated", &deprecated),
        ("gutter note", &gutter_note),
    ] {
        for ending in ["\n", "\r\n"] {
            let differing = (error.to_owned() + &site("src/a.rs", 40) + &site("src/b.rs", 41))
                .replace('\n', ending);
            for (surface, view) in message_pointer_views(&differing) {
                assert!(!view.contains("same cause:"), "{surface} {name}: {view}");
                assert!(
                    view.contains("src/a.rs:") && view.contains("src/b.rs:"),
                    "{surface} {name}: {view}"
                );
            }
            let same = (error.to_owned() + &site("src/a.rs", 40) + &site("src/b.rs", 40))
                .replace('\n', ending);
            for (surface, view) in message_pointer_views(&same) {
                assert!(
                    view.contains("same cause: 2 diagnostics"),
                    "{surface} {name}: {view}"
                );
                assert!(
                    view.contains("src/a.rs:") && view.contains("src/b.rs:"),
                    "{surface} {name}: {view}"
                );
                // Warning summaries and indexes name the source pointer.
                for line in view.lines().filter(|line| line.contains("fictional.rs")) {
                    assert!(
                        !line.starts_with("warning: ") && !line.starts_with("error"),
                        "{surface} {name}: message row used as a location: {line}\n{view}"
                    );
                }
            }
        }
    }
}

#[test]
fn human_wide_gutter_pointers_at_the_message_column_remain_locations() {
    // A 6-digit line number indents the pointer to the `note: ` message
    // column; its aligned gutter still identifies it as a source pointer.
    let site = |file: &str, row: usize| {
        format!(
            "error[E0277]: trait bound\n      --> src/use.rs:{row}:9\n       |\n{row} | takes(value);\n       |         ^^^^^ unsatisfied\n       |\nnote: required by a bound in `takes`\n      --> {file}:100000:5\n       |\n100000 | fn takes<T: Trait>(t: T) {{}}\n       |             ^^^^^ required here\n\n"
        )
    };
    let view = reduce(&(site("src/lib-a.rs", 123456) + &site("src/lib-b.rs", 123457)));
    assert!(view.contains("same cause: 2 diagnostics"), "{view}");
    for pointer in [
        "--> src/use.rs:123456:9",
        "--> src/use.rs:123457:9",
        "--> src/lib-a.rs:100000:5",
        "--> src/lib-b.rs:100000:5",
    ] {
        assert!(view.contains(pointer), "{pointer}\n{view}");
    }
}

#[test]
fn human_message_pointers_with_aligned_follow_rows_stay_literal() {
    let error = "error[E0001]: distinct error\n --> src/error.rs:1:1\n  |\n1 | x\n  | ^ here\n\n";
    for level in ["error", "warning"] {
        for tail in [
            "       ::: imaginary.rs:5:9\n",
            "        |\n       1 | literal code\n        | ^^^ literal label\n",
            "       ::: imaginary.rs:5:9\n        |\n       1 | literal code\n        | ^^^ literal label\n",
        ] {
            let site = |file: &str, row: usize| {
                format!(
                    "{level}: first line\n       --> fictional.rs:{row}:7\n{tail}  --> {file}:1:1\n   |\n1  | call(value)\n   | ^^^ actual label\n\n"
                )
            };
            for ending in ["\n", "\r\n"] {
                let different = (error.to_owned() + &site("src/a.rs", 40) + &site("src/b.rs", 41))
                    .replace('\n', ending);
                for (surface, view) in message_pointer_views(&different) {
                    assert!(
                        !view.contains("same cause:"),
                        "{surface} {level} {tail:?}: {view}"
                    );
                    assert!(
                        view.contains("src/a.rs:1:1") && view.contains("src/b.rs:1:1"),
                        "{view}"
                    );
                }
                let same = (error.to_owned() + &site("src/a.rs", 40) + &site("src/b.rs", 40))
                    .replace('\n', ending);
                for (surface, view) in message_pointer_views(&same) {
                    assert!(
                        view.contains("same cause: 2 diagnostics"),
                        "{surface} {level} {tail:?}: {view}"
                    );
                    assert!(
                        view.contains("src/a.rs:1:1") && view.contains("src/b.rs:1:1"),
                        "{view}"
                    );
                }
            }
        }
    }
}

#[test]
fn human_wide_gutter_secondary_pointer_runs_remain_locations() {
    let site = |file: &str, row: usize| {
        format!(
            "error[E0277]: bound\nnote: required here\n      --> {file}:{row}:5\n      ::: src/other.rs:100000:5\n       |\n100000 | call(value);\n       | ^^^ required here\n\n"
        )
    };
    let view = reduce(&(site("src/a.rs", 123456) + &site("src/b.rs", 123457)));
    assert!(view.contains("same cause: 2 diagnostics"), "{view}");
    for pointer in [
        "src/a.rs:123456:5",
        "src/b.rs:123457:5",
        "src/other.rs:100000:5",
    ] {
        assert!(view.contains(pointer), "{pointer}: {view}");
    }
}

#[test]
fn human_multiline_child_message_gutters_are_literal_after_a_source_span() {
    for header in ["  = note: first", "note: first", "help: first"] {
        let column = header.find(": ").expect("message separator") + 2;
        for (left, right) in [
            ("1 | alpha", "1 | beta"),
            ("1 | code", "2 | code"),
            ("| ^ literal", "| ^^^ literal"),
            ("| |", "| ||"),
            ("| ^ ", "| ^"),
        ] {
            let site = |file: &str, message: &str| {
                format!(
                    "error[E0277]: trait bound\n --> {file}:1:1\n  |\n1 | call(value);\n  | ^^^ actual label\n{header}\n{:column$}{message}\n\n",
                    ""
                )
            };
            for ending in ["\n", "\r\n"] {
                let different =
                    (site("src/a.rs", left) + &site("src/b.rs", right)).replace('\n', ending);
                for (surface, view) in message_pointer_views(&different) {
                    assert!(
                        !view.contains("same cause:"),
                        "{surface} {header} {left:?} vs {right:?}: {view}"
                    );
                }
                let same = (site("src/a.rs", left) + &site("src/b.rs", left)).replace('\n', ending);
                for (surface, view) in message_pointer_views(&same) {
                    assert!(
                        view.contains("same cause: 2 diagnostics"),
                        "{surface} {header} {left:?}: {view}"
                    );
                }
            }
        }
    }
}

#[test]
fn human_message_header_shaped_continuations_do_not_reset_the_message_column() {
    for header in ["  = note: first", "note: first", "help: first"] {
        let column = header.find(": ").expect("message separator") + 2;
        for quoted in [
            "= note: quoted",
            "= help: quoted",
            "= label: quoted",
            "= future-kind: quoted",
        ] {
            let site = |file: &str, message: &str| {
                format!(
                    "error[E0277]: trait bound\n --> {file}:1:1\n  |\n1 | call(value);\n  | ^^^ actual label\n{header}\n{:column$}{quoted}\n{:column$}1 | {message}\n\n",
                    "", ""
                )
            };
            for ending in ["\n", "\r\n"] {
                let different =
                    (site("src/a.rs", "alpha") + &site("src/b.rs", "beta")).replace('\n', ending);
                for (surface, view) in message_pointer_views(&different) {
                    assert!(
                        !view.contains("same cause:"),
                        "{surface} {header} {quoted}: {view}"
                    );
                }
                let same =
                    (site("src/a.rs", "alpha") + &site("src/b.rs", "alpha")).replace('\n', ending);
                for (surface, view) in message_pointer_views(&same) {
                    assert!(
                        view.contains("same cause: 2 diagnostics"),
                        "{surface} {header} {quoted}: {view}"
                    );
                }
            }
        }
    }
}

#[test]
fn human_multiline_message_display_padding_is_location_but_user_spaces_are_literal() {
    let site = |file: &str, padding: usize, user_spaces: &str| {
        let column = padding + "= note: ".len();
        format!(
            "error[E0277]: trait bound\n --> {file}:1:1\n  |\n1 | call(value);\n  | ^^^ actual label\n{:padding$}= note: first\n{:column$}{user_spaces}1 | literal message\n\n",
            "", ""
        )
    };
    for ending in ["\n", "\r\n"] {
        let same = (site("src/a.rs", 2, "") + &site("src/b.rs", 7, "")).replace('\n', ending);
        for (surface, view) in message_pointer_views(&same) {
            assert!(
                view.contains("same cause: 2 diagnostics"),
                "{surface}: display padding is not message text: {view}"
            );
        }
        let different = (site("src/a.rs", 2, "") + &site("src/b.rs", 7, " ")).replace('\n', ending);
        for (surface, view) in message_pointer_views(&different) {
            assert!(
                !view.contains("same cause:"),
                "{surface}: user whitespace is literal message text: {view}"
            );
        }
    }
}

#[test]
fn human_wide_multiline_source_gutters_remain_locations() {
    // The earlier numbered source row is padded to the width of the later
    // row. It must not interrupt corroboration of the real note pointer.
    let site = |file: &str| {
        format!(
            "error[E0277]: bound\nnote: required here\n      --> {file}:99999:5\n       |\n 99999 | call(\n       | ^^^^ required here\n100000 | value);\n       | ^^^^^ required here\n\n"
        )
    };
    for ending in ["\n", "\r\n"] {
        let raw = (site("src/a.rs") + &site("src/b.rs")).replace('\n', ending);
        for (surface, view) in message_pointer_views(&raw) {
            assert!(
                view.contains("same cause: 2 diagnostics"),
                "{surface} {ending:?}: {view}"
            );
            for pointer in ["src/a.rs:99999:5", "src/b.rs:99999:5"] {
                assert!(view.contains(pointer), "{surface}: {pointer}\n{view}");
            }
        }
    }
}

#[test]
fn human_multiple_connector_columns_follow_the_source_layout() {
    let raw = moved(2, "a", ".clone()") + &moved(3, "much_longer_name", ".clone()");
    for (surface, view) in message_pointer_views(&raw) {
        assert!(
            view.contains("same cause: 2 diagnostics"),
            "{surface}: {view}"
        );
        for row in [2, 3] {
            assert!(view.contains(&format!("src/main.rs:{row}:")), "{view}");
        }
    }
    // Pipes that are literal labels do not become continuation columns.
    for (left, right) in [("| |", "|  |"), ("||", "|||")] {
        let first = labelled_site("src/a.rs", "^^^^", left);
        assert!(!grouped(&first, &labelled_site("src/b.rs", "^^^^", right)));
        assert!(grouped(
            &first,
            &labelled_site("src/b.rs", "^^^^^^^^", left)
        ));
    }
}

#[test]
fn human_grouped_locations_keep_each_complete_excerpt() {
    let site = |file: &str, row: usize| {
        format!(
            "error[E0308]: mismatched types\n --> {file}:{row}:1\n  |\n{row} | let value: u64 = \"text\";\n  | --- ^^^ expected `u64`, found `&str`\n  | |\n  | expected due to this\n\n"
        )
    };
    let raw = site("src/a.rs", 1) + &site("src/b.rs", 2);
    for (surface, view) in message_pointer_views(&raw) {
        assert!(
            view.contains("same cause: 2 diagnostics"),
            "{surface}: {view}"
        );
        assert_eq!(view.matches("expected due to this").count(), 2, "{view}");
        assert_eq!(
            view.matches("^^^ expected `u64`, found `&str`").count(),
            2,
            "{view}"
        );
        for pointer in ["src/a.rs:1:1", "src/b.rs:2:1"] {
            assert!(view.contains(pointer), "{view}");
        }
    }
}

#[test]
fn human_ellipsis_rows_survive_complete_groups_and_compact_indexes_with_either_line_ending() {
    let site = |row: usize| {
        format!(
            "error[E0308]: mismatch\n --> src/ellipsis.rs:{row}:1\n  |\n{row} | call(value)\n...\n  | ^^^ actual primary label\n\n"
        )
    };
    for ending in ["\n", "\r\n"] {
        let small_capture = (site(1) + &site(2)).replace('\n', ending);
        for view in [
            haider_tools::reduce_tool_output("process_exec", &small_capture, true).text,
            task_completion_digest(small_capture.as_bytes(), true)
                .expect("complete ellipsis group")
                .0,
        ] {
            assert!(view.contains("same cause: 2 diagnostics"));
            assert_eq!(
                compiler_text(&view)
                    .lines()
                    .filter(|line| *line == "...")
                    .count(),
                2,
                "complete {ending:?}: preserve every site's ellipsis row"
            );
        }
        let mut input = String::new();
        for row in 1..=1000 {
            input.push_str(&site(row));
        }
        let input = input.replace('\n', ending);
        // All pointers cannot fit. The compact index must still cross the
        // excerpt's ellipsis row to retain the first primary caret label.
        for (surface, view) in [
            (
                "foreground",
                haider_tools::reduce_tool_output_with_budget("process_exec", &input, true, 4096)
                    .text,
            ),
            (
                "background",
                task_completion_digest(input.as_bytes(), true)
                    .expect("ellipsis group digest")
                    .0,
            ),
        ] {
            assert!(view.contains("src/ellipsis.rs:1:1"), "{surface}: {view}");
            assert!(
                view.contains("^^^ actual primary label"),
                "{surface}: {view}"
            );
            assert!(
                view.contains("same cause: 1000 diagnostics"),
                "{surface}: {view}"
            );
            assert!(
                view.contains("remaining locations in capture"),
                "{surface}: {view}"
            );
            assert!(provider_request_text_projection_bytes(&view) <= 4096);
        }
    }
}

fn ambiguous_json_record(
    site: usize,
    wrapped: bool,
    level: &str,
    parent: &str,
    metadata: &str,
) -> String {
    let mut event = diagnostic(&format!("src/duplicate-{site}.rs"), site);
    let mut message = event["message"].take();
    message["level"] = json!(level);
    message.pointer_mut(parent).expect("metadata parent")["future"] =
        json!("DUPLICATE_METADATA_SLOT");
    let event = if wrapped {
        event["message"] = message;
        event
    } else {
        message["$message_type"] = json!("diagnostic");
        message
    };
    event
        .to_string()
        .replace("\"DUPLICATE_METADATA_SLOT\"", metadata)
}

#[test]
fn duplicate_json_metadata_values_preserve_ambiguous_raw_records() {
    for wrapped in [false, true] {
        for level in ["error", "warning"] {
            for ending in ["\n", "\r\n"] {
                for parent in ["", "/code", "/spans/0", "/spans/0/text/0", "/children/0"] {
                    for key in ["hidden", "hid\\u0064en"] {
                        for (left, right) in [
                            ("\"alpha\"", "\"beta\""),
                            ("true", "false"),
                            ("null", "true"),
                            ("{\"tag\":\"alpha\"}", "{\"tag\":\"beta\"}"),
                            ("[\"alpha\"]", "[\"beta\"]"),
                        ] {
                            let first = ambiguous_json_record(
                                2,
                                wrapped,
                                level,
                                parent,
                                &format!("{{\"{key}\":{left},\"hidden\":\"last\"}}"),
                            );
                            let second = ambiguous_json_record(
                                20,
                                wrapped,
                                level,
                                parent,
                                &format!("{{\"{key}\":{right},\"hidden\":\"last\"}}"),
                            );
                            let input = format!("{first}{ending}{second}{ending}");
                            for (surface, view) in [
                                (
                                    "foreground",
                                    haider_tools::reduce_tool_output_with_budget(
                                        "process_exec",
                                        &input,
                                        true,
                                        4096,
                                    )
                                    .text,
                                ),
                                (
                                    "background",
                                    task_completion_digest(input.as_bytes(), true)
                                        .expect("ambiguous metadata digest")
                                        .0,
                                ),
                            ] {
                                assert!(
                                    !view.contains("same cause:"),
                                    "{surface} {wrapped} {level} {parent}: duplicate fields must not erase a cause: {view}"
                                );
                                assert!(
                                    compiler_text(&view).contains(&first)
                                        && compiler_text(&view).contains(&second),
                                    "{surface}: preserve both ambiguous raw records: {view}"
                                );
                                assert!(provider_request_text_projection_bytes(&view) <= 4096);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn giant_ambiguous_json_records_keep_source_identities_and_capture_disclosure() {
    for wrapped in [false, true] {
        for level in ["error", "warning"] {
            for ending in ["\n", "\r\n"] {
                let metadata = format!(
                    "{{\"hidden\":\"{}\",\"hidden\":\"last\"}}",
                    "alpha ".repeat(10000)
                );
                let first = ambiguous_json_record(2, wrapped, level, "", &metadata);
                let second = ambiguous_json_record(20, wrapped, level, "", &metadata);
                let input = format!("{first}{ending}{second}{ending}");
                for view in [
                    haider_tools::reduce_tool_output_with_budget(
                        "process_exec",
                        &input,
                        true,
                        4096,
                    )
                    .text,
                    task_completion_digest(input.as_bytes(), true)
                        .expect("large ambiguous digest")
                        .0,
                ] {
                    for pointer in ["src/duplicate-2.rs:2:9", "src/duplicate-20.rs:20:9"] {
                        assert!(
                            view.contains(pointer),
                            "keep source identity {pointer}: {view}"
                        );
                    }
                    assert!(
                        !view.contains("same cause:"),
                        "ambiguous records stay separate: {view}"
                    );
                    assert!(
                        view.contains("capture"),
                        "disclose incomplete raw records: {view}"
                    );
                    assert!(provider_request_text_projection_bytes(&view) <= 4096);
                }
            }
        }
    }
}

#[test]
fn duplicate_metadata_cannot_turn_ambiguous_records_into_spanless_totals() {
    for wrapped in [false, true] {
        for (level, total) in [
            ("error", "aborting due to 2 previous errors"),
            ("warning", "2 warnings emitted"),
        ] {
            let record = |value: &str| {
                let mut event = diagnostic("src/unused.rs", 2);
                let mut message = event["message"].take();
                message["level"] = json!(level);
                message["message"] = json!(total);
                message["code"] = Value::Null;
                message["spans"] = json!([]);
                message["children"] = json!([]);
                message["future"] = json!("DUPLICATE_METADATA_SLOT");
                let event = if wrapped {
                    event["message"] = message;
                    event
                } else {
                    message["$message_type"] = json!("diagnostic");
                    message
                };
                event.to_string().replace(
                    "\"DUPLICATE_METADATA_SLOT\"",
                    &format!("{{\"hidden\":\"{value}\",\"hidden\":\"last\"}}"),
                )
            };
            let first = record("alpha");
            let second = record("beta");
            let view = reduce(&format!("{first}\n{second}\n"));
            assert!(
                compiler_text(&view).contains(&first) && compiler_text(&view).contains(&second),
                "ambiguous total records must survive: {view}"
            );
            assert!(!view.contains("same cause:"));
        }
    }
}

#[test]
fn duplicate_json_metadata_reserved_names_stay_context_sensitive() {
    let record = |site: usize, metadata: &str| {
        serde_json::json!({
            "$message_type":"diagnostic", "level":"error",
            "code":{"code":"E0308","explanation":null},
            "message":"mismatched types", "future":"DUPLICATE_METADATA_SLOT",
            "spans":[{"file_name":format!("src/duplicate-{site}.rs"),
                "byte_start":site * 10,"byte_end":site * 10 + 1,
                "line_start":site,"line_end":site,"column_start":1,"column_end":2,
                "is_primary":true,"text":[{"text":"x","highlight_start":1,"highlight_end":2}],
                "label":"expected type","suggested_replacement":null,
                "suggestion_applicability":null,"expansion":null}],
            "children":[],"rendered":null
        })
        .to_string()
        .replace("\"DUPLICATE_METADATA_SLOT\"", metadata)
    };
    for (key, name) in [
        ("hidden", "hidden"),
        ("hid\\u0064en", "hidden"),
        ("file_name", "file_name"),
        ("file_\\u006eame", "file_name"),
        ("rendered", "rendered"),
        ("rend\\u0065red", "rendered"),
        ("line_start", "line_start"),
        ("line_\\u0073tart", "line_start"),
    ] {
        for (left, right) in [
            ("\"alpha\"", "\"beta\""),
            ("true", "false"),
            ("null", "true"),
            ("{\"tag\":\"alpha\"}", "{\"tag\":\"beta\"}"),
            ("[\"alpha\"]", "[\"beta\"]"),
        ] {
            let left = format!("{{\"{key}\":{left},\"{name}\":\"last\"}}");
            let right = format!("{{\"{key}\":{right},\"{name}\":\"last\"}}");
            let first = record(2, &left);
            let second = record(20, &right);
            let input = format!("{first}\n{second}\n");
            for (surface, view) in [
                (
                    "foreground",
                    haider_tools::reduce_tool_output("process_exec", &input, true).text,
                ),
                (
                    "background",
                    haider_tools::task_completion_digest(input.as_bytes(), true)
                        .expect("duplicate metadata digest")
                        .0,
                ),
            ] {
                assert!(
                    !view.contains("same cause:"),
                    "{surface}: duplicate metadata must not erase a cause: {view}"
                );
                assert!(
                    compiler_text(&view).contains(&first) && compiler_text(&view).contains(&second),
                    "{surface}: preserve each ambiguous raw record: {view}"
                );
            }
        }
    }
    for kind in [
        "unique",
        "duplicate location",
        "escaped duplicate location",
        "duplicate rendered",
    ] {
        let control = |site: usize| {
            let record = record(site, "{\"hidden\":\"same\"}");
            if kind == "duplicate rendered" {
                record.replace(
                    "\"rendered\":null",
                    &format!("\"rendered\":\"older-{site}\",\"rendered\":null"),
                )
            } else if kind.ends_with("duplicate location") {
                let key = if kind.starts_with("escaped") {
                    "file_\\u006eame"
                } else {
                    "file_name"
                };
                let field = format!("\"file_name\":\"src/duplicate-{site}.rs\"");
                record.replace(&field, &format!("\"{key}\":\"earlier-{site}.rs\",{field}"))
            } else {
                record
            }
        };
        let input = format!("{}\n{}\n", control(2), control(20));
        assert!(
            haider_tools::reduce_tool_output("process_exec", &input, true)
                .text
                .contains("same cause: 2 diagnostics"),
            "{kind}: ignored locations/derived display fields must remain ignored"
        );
    }
}

#[test]
fn grouped_excerpts_preserve_literal_shortening_words() {
    let literal = "literal failure body shortened value; ";
    let site = |file: &str, row: usize, note: &str| {
        format!(
            "error[E0308]: mismatch\n --> {file}:{row}:1\n  |\n{row} | call(value)\n  | ^^^ actual primary label\nnote: {note}\n\n"
        )
    };
    for ending in ["\n", "\r\n"] {
        let note = literal.repeat(2000);
        let raw = (site("src/a.rs", 2, &note) + &site("src/b.rs", 20, &note)).replace('\n', ending);
        for (surface, view) in [
            (
                "foreground",
                haider_tools::reduce_tool_output_with_budget("process_exec", &raw, true, 4096).text,
            ),
            (
                "background",
                haider_tools::task_completion_digest(raw.as_bytes(), true)
                    .expect("literal marker grouped digest")
                    .0,
            ),
        ] {
            assert!(
                view.contains("same cause: 2 diagnostics"),
                "{surface}: {view}"
            );
            assert!(
                view.contains(literal.trim_end()),
                "{surface}: shortening must not rename the literal repair text: {view}"
            );
            assert!(
                view.contains("diagnostic line shortened"),
                "{surface}: explicit excerpt marker: {view}"
            );
            assert!(haider_tools::provider_request_text_projection_bytes(&view) <= 4096);
        }
        let raw =
            (site("src/a.rs", 2, literal) + &site("src/b.rs", 20, literal)).replace('\n', ending);
        let view =
            haider_tools::reduce_tool_output_with_budget("process_exec", &raw, true, 4096).text;
        assert!(
            view.contains(literal.trim_end()),
            "complete note must remain literal: {view}"
        );
        assert!(
            !view.contains("diagnostic line shortened"),
            "complete note needs no excerpt marker: {view}"
        );
    }
}

#[test]
fn decoded_json_displays_preserve_the_redaction_boundary() {
    // Deliberately generated, synthetic known-shape token; never an account
    // credential. Exercise the actual redactor-before-reducer call order.
    let synthetic = format!("sk-{}", "q".repeat(24));
    let colored = format!("sk-\u{1b}[31m{}", "q".repeat(24));
    let hidden = format!("\u{1b}]2;{synthetic}\u{7}");
    let record = |site: usize, wrapped: bool, level: &str, field: &str, payload: &str| {
        let source_span = serde_json::json!({
            "file_name":format!("src/decoded-{site}.rs"),
            "byte_start":site * 10,"byte_end":site * 10 + 1,
            "line_start":site,"line_end":site,"column_start":1,"column_end":2,
            "is_primary":true,"text":[{"text":"x","highlight_start":1,"highlight_end":2}],
            "label":"expected type","suggested_replacement":null,
            "suggestion_applicability":null,"expansion":null
        });
        let mut message = serde_json::json!({
            "level":level,"code":{"code":"E0308","explanation":null},
            "message":"mismatched types","spans":[source_span],
            "children":[],"rendered":null
        });
        match field {
            "message" => message["message"] = serde_json::json!("DECODED_DISPLAY_SLOT"),
            "label" => message["spans"][0]["label"] = serde_json::json!("DECODED_DISPLAY_SLOT"),
            "source" => {
                message["spans"][0]["text"][0]["text"] = serde_json::json!("DECODED_DISPLAY_SLOT")
            }
            "replacement" => {
                message["spans"][0]["suggested_replacement"] =
                    serde_json::json!("DECODED_DISPLAY_SLOT");
                message["spans"][0]["suggestion_applicability"] =
                    serde_json::json!("MachineApplicable");
            }
            "file" => message["spans"][0]["file_name"] = serde_json::json!("DECODED_DISPLAY_SLOT"),
            "code" => message["code"]["code"] = serde_json::json!("DECODED_DISPLAY_SLOT"),
            "macro" => {
                let call = message["spans"][0].clone();
                message["spans"][0]["expansion"] = serde_json::json!({"macro_decl_name":"DECODED_DISPLAY_SLOT","span":call,"def_site_span":null});
            }
            "summary" => {
                message["message"] = serde_json::json!("DECODED_DISPLAY_SLOT");
                message["code"] = serde_json::Value::Null;
                message["spans"] = serde_json::json!([]);
            }
            "help" | "note" => {
                message["children"] = serde_json::json!([{"level":field,"code":null,"message":"DECODED_DISPLAY_SLOT","spans":[],"children":[],"rendered":null}])
            }
            _ => {}
        }
        let mut event = if wrapped {
            serde_json::json!({"reason":"compiler-message","message":message})
        } else {
            message["$message_type"] = serde_json::json!("diagnostic");
            message
        };
        if field == "package" {
            event["package_id"] = serde_json::json!("DECODED_DISPLAY_SLOT");
        } else if field == "target" {
            event["target"] = serde_json::json!({"name":"DECODED_DISPLAY_SLOT"});
        }
        let escaped: String = payload
            .chars()
            .map(|c| format!("\\u{:04x}", u32::from(c)))
            .collect();
        event
            .to_string()
            .replace("\"DECODED_DISPLAY_SLOT\"", &format!("\"{escaped}\""))
    };
    for wrapped in [false, true] {
        for level in ["error", "warning"] {
            for ending in ["\n", "\r\n"] {
                for field in [
                    "message",
                    "label",
                    "source",
                    "replacement",
                    "file",
                    "macro",
                    "help",
                    "note",
                    "code",
                    "package",
                    "target",
                ] {
                    for payload in [&synthetic, &colored, &hidden] {
                        let input = format!(
                            "{}{ending}{}{ending}",
                            record(2, wrapped, level, field, payload),
                            record(20, wrapped, level, field, payload)
                        );
                        let safe = haider_tools::redact_output_text(&input);
                        for (surface, view) in [
                            (
                                "foreground",
                                haider_tools::reduce_tool_output_with_budget(
                                    "process_exec",
                                    &safe,
                                    true,
                                    4096,
                                )
                                .text,
                            ),
                            (
                                "background",
                                haider_tools::task_completion_digest(safe.as_bytes(), true)
                                    .expect("decoded display digest")
                                    .0,
                            ),
                        ] {
                            assert!(
                                !view.contains(&synthetic),
                                "{surface} {wrapped} {level} {field}: decoding must not expose the synthetic token"
                            );
                            assert!(
                                view.contains("[REDACTED:api_key]"),
                                "{surface} {wrapped} {level} {field}: redact decoded/ANSI-normalized known shapes"
                            );
                            assert!(
                                haider_tools::provider_request_text_projection_bytes(&view) <= 4096
                            );
                        }
                    }
                }
            }
        }
        let input = format!(
            "{}\n{}\n",
            record(2, wrapped, "error", "message", "ordinary repair 猫"),
            record(20, wrapped, "error", "message", "ordinary repair 猫")
        );
        let safe = haider_tools::redact_output_text(&input);
        let view = haider_tools::reduce_tool_output("process_exec", &safe, true).text;
        assert!(view.contains("ordinary repair 猫"));
        assert!(view.contains("src/decoded-2.rs:2:1") && view.contains("src/decoded-20.rs:20:1"));
        assert!(view.contains("same cause: 2 diagnostics"));
        assert!(!view.contains("[REDACTED:"));
        // Encoded non-secret controls are literal cause content. Security
        // classification must not erase them into a broader cause match.
        for payload in [
            "literal\u{1f}value",
            "literal\u{1b}[31mvalue",
            "literal\u{1b}]2;value\u{7}",
        ] {
            let input = format!(
                "{}\n{}\n",
                record(2, wrapped, "error", "label", payload),
                record(20, wrapped, "error", "label", "literalvalue")
            );
            let safe = haider_tools::redact_output_text(&input);
            let view = haider_tools::reduce_tool_output("process_exec", &safe, true).text;
            assert!(
                !view.contains("same cause:"),
                "non-secret encoded control text must still distinguish a cause"
            );
            assert!(
                compiler_text(&view).contains(payload),
                "preserve non-secret literal control text in complete bodies"
            );
        }
        let total = format!("aborting due to 2 previous errors: {synthetic}");
        let input = format!(
            "{}\n{}\n",
            record(2, wrapped, "error", "summary", &total),
            record(20, wrapped, "error", "summary", &total)
        );
        let safe = haider_tools::redact_output_text(&input);
        for view in [
            haider_tools::reduce_tool_output("process_exec", &safe, true).text,
            haider_tools::task_completion_digest(safe.as_bytes(), true)
                .expect("decoded summary digest")
                .0,
        ] {
            assert!(
                !view.contains(&synthetic),
                "decoded aggregate summaries must not expose the synthetic token"
            );
            assert!(view.contains("[REDACTED:api_key]"));
        }
    }
}

#[test]
fn medium_single_error_cause_retains_complete_warning_details() {
    // Derived diagnostic blocks from a frozen real compiler capture. The
    // original fixture stays byte-identical and remains a raw-output control.
    let original = include_str!("fixtures/output_corpus/62-ax-build.log");
    let warning_start = original.find("warning: unused import:").expect("warning");
    let warning_end = warning_start
        + original[warning_start..]
            .find("\n\nerror[")
            .expect("warning end");
    let warning = &original[warning_start..warning_end];
    let moved_start = original.find("error[E0382]:").expect("moved error");
    let moved_end = moved_start
        + original[moved_start..]
            .find("\n\nSome errors")
            .expect("moved end");
    let moved = &original[moved_start..moved_end];
    let errors: String = ["src/first.rs", "src/second.rs", "src/third.rs"]
        .into_iter()
        .map(|file| moved.replace("src/lib.rs:9:67", &format!("{file}:9:67")) + "\n\n")
        .collect();
    let raw = format!(
        "{warning}\n\n{errors}error: could not compile `fixture` due to 3 previous errors; 1 warning emitted\n"
    );
    for ending in ["\n", "\r\n"] {
        let input = raw.replace('\n', ending);
        assert!(input.len() > haider_tools::PROCESS_INLINE_RETENTION_BYTES);
        let view = haider_tools::reduce_tool_output("process_exec", &input, true).text;
        assert!(
            view.contains("same cause: 3 diagnostics"),
            "one error cause must remain grouped with complete warning bodies"
        );
        assert_eq!(view.matches("error[E0382]:").count(), 1);
        for pointer in [
            "src/first.rs:9:67",
            "src/second.rs:9:67",
            "src/third.rs:9:67",
        ] {
            assert!(
                view.contains(pointer),
                "missing grouped source identity {pointer}"
            );
        }
        assert_eq!(view.matches(".clone()").count(), 3);
        for line in warning.lines().filter(|line| !line.is_empty()) {
            assert!(
                view.contains(line),
                "complete fitting warning detail must survive: {line}"
            );
        }
        // The same policy must retain the previous verbatim fallback if one
        // warning carries more source pointers than the reduced warning cap.
        let mut wide_warning = warning.to_owned();
        for row in 0..10 {
            wide_warning.push_str(&format!("\n  ::: src/related-{row}.rs:1:1\n   |\n1  | related();\n   | --- related location\n"));
        }
        let capped = format!("{wide_warning}\n\n{errors}error: could not compile `fixture` due to 3 previous errors; 1 warning emitted\n").replace('\n', ending);
        assert_eq!(
            haider_tools::reduce_tool_output("process_exec", &capped, true).text,
            capped,
            "a mixed capture beyond the warning pointer cap keeps its full verbatim repair detail"
        );
    }
}
