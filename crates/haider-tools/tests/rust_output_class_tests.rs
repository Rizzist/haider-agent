#![allow(clippy::expect_used)]
#[path = "support/subset_wave.rs"]
mod subset_wave;
use haider_tools::{
    OutputAdapter, REDUCED_TOOL_OUTPUT_MAX_BYTES, provider_request_text_projection_bytes,
    reduce_command_output, task_completion_digest_for_command,
};
use subset_wave::wave_output_route;
fn padded(body: &str) -> String {
    format!("{}{body}", "   Checking dependency v0.1.0\n".repeat(100))
}

#[test]
fn compiler_keeps_secondary_spans_macro_notes_and_multiline_suggestions() {
    let block = concat!(
        "error[E0382]: borrow of moved value: `value`\n",
        "  --> src/main.rs:9:5\n",
        "   |\n",
        "3  | let value = String::new();\n",
        "   |     ----- move occurs here\n",
        "5  | consume(value);\n",
        "   |         ----- value moved here\n",
        "   ::: src/macros.rs:4:1\n",
        "   |\n",
        "   = note: this error originates in the macro `show`\n",
        "help: consider cloning the value\n",
        "   |\n",
        "\n",
        "5 - consume(value);\n",
        "5 + consume(value.clone());\n",
        "\n",
        "note: the trait bound comes from this declaration\n",
        "  --> src/lib.rs:3:8\n",
    );
    let output = padded(&format!(
        "{block}\nerror: could not compile `fixture` due to 1 previous error\n"
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains(block.trim_end()));
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
}

#[test]
fn compiler_deduplication_preserves_distinct_line_endings_and_unicode() {
    let block = "error[E0308]: mismatch\n  --> src/main.rs:2:3\n   |\n2  | let value = \"猫\";\n   |             ^^^\nhelp: choose a string type\n";
    let output = padded(&(block.replace('\n', "\r\n") + block));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.text.matches("error[E0308]: mismatch").count(), 2);
    assert!(reduced.text.contains("let value = \"猫\";\r\n"));
    assert!(reduced.text.contains("let value = \"猫\";\n"));
    assert!(!reduced.text.contains("identical duplicate blocks removed"));
}

#[test]
fn diagnostic_messages_with_cargo_control_words_remain_whole_blocks() {
    for block in [
        "warning: this generated item is unused\n  --> src/lib.rs:2:3\nhelp: remove the generated item\n",
        "warning: build failed during macro expansion\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "error: aborting transaction in the macro\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "warning: `fixture` generated 2 warnings\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "warning: build failed, waiting for other jobs to finish...\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "error: aborting due to 2 previous errors\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "error: could not compile `fixture` due to 2 previous errors\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
        "error: test failed, to rerun pass `--lib`\n  --> src/lib.rs:2:3\nhelp: change the macro input\n",
    ] {
        let reduced = reduce_command_output(
            "process_exec",
            "cargo check",
            &padded(block),
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert!(reduced.text.contains(block.trim_end()));
        assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    }
}

#[test]
fn shell_compiler_output_retains_reported_totals_for_each_crate() {
    let output = padded(concat!(
        "error[E0308]: mismatched types\n  --> src/a.rs:2:3\n",
        "error: could not compile `a` due to 2 previous errors; 3 warnings emitted\n",
        "error[E0308]: mismatched types\n  --> src/b.rs:5:6\n",
        "error: could not compile `b` due to 1 previous error; 1 warning emitted\n",
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    subset_wave::assert_wave(&output);
    assert_eq!(
        reduced.adapter,
        wave_output_route::output_adapter("process_exec", &output)
    );
    assert!(
        reduced
            .text
            .contains("due to 2 previous errors; 3 warnings emitted")
    );
    assert!(
        reduced
            .text
            .contains("due to 1 previous error; 1 warning emitted")
    );
    assert!(reduced.text.contains("src/a.rs:2:3") && reduced.text.contains("src/b.rs:5:6"));
    assert!(reduced.text.starts_with("rust:"));
    assert!(reduced.text.contains("rustc reported 3 errors"));
    assert!(reduced.text.contains("rustc reported 4 warnings"));
    assert!(reduced.text.contains("same cause: 2 diagnostics"));
    assert!(reduced.text.contains("could not compile `a`"));
    assert!(reduced.text.contains("could not compile `b`"));
    assert!(!reduced.text.contains("all shown"));
}

#[test]
fn shell_output_retains_large_counts_without_parsing_or_overflow() {
    let maximum = usize::MAX;
    let output = padded(&format!(
        "error[E0308]: mismatch\n  --> src/lib.rs:2:3\nerror: could not compile `a` due to {maximum} previous errors; {maximum} warnings emitted\nerror: could not compile `b` due to 2 previous errors; 2 warnings emitted\n"
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains(&maximum.to_string()));
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert!(reduced.text.contains("could not compile `a`"));
    assert!(reduced.text.contains("could not compile `b`"));
    assert!(!reduced.text.contains("all shown"));
    let test_output = padded(&format!(
        "running 1 test\ntest broken ... FAILED\nfailures:\n\n---- broken stdout ----\nthread 'broken' panicked at src/lib.rs:2:3:\nrepair it\n\nfailures:\n    broken\n\ntest result: FAILED. {maximum} passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    ));
    subset_wave::assert_presentation_bounds(&test_output);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &test_output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("src/lib.rs:2:3"));
}

#[test]
fn cargo_process_failure_keeps_its_cause_without_invented_total() {
    let output = padded(concat!(
        "error: could not compile `fixture`\n\n",
        "Caused by:\n",
        "  process didn't exit successfully: `rustc src/lib.rs` (signal: 9, SIGKILL: kill)\n",
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert!(reduced.text.contains("Caused by:"));
    assert!(reduced.text.contains("signal: 9, SIGKILL: kill"));
}

#[test]
fn shell_compiler_output_caps_warning_locations_and_keeps_the_total() {
    // One warning exercises body-only omission; thirteen also exercise the
    // ten-location cap. The original thirteen-warning fixture is retained.
    for warning_count in [1, 13] {
        let mut output = padded("");
        for index in 0..warning_count {
            output.push_str(&format!(
                "warning: unused value {index}\n  --> src/w{index}.rs:2:3\n   |\n2  | let value = 1;\n   |     ^^^^^\n\n"
            ));
        }
        output.push_str("error[E0308]: mismatch\n  --> src/main.rs:8:9\nhelp: change the type\n");
        let noun = if warning_count == 1 {
            "warning"
        } else {
            "warnings"
        };
        output.push_str(&format!(
            "error: could not compile `fixture` due to 1 previous error; {warning_count} {noun} emitted\n"
        ));
        let reduced = reduce_command_output(
            "process_exec",
            "cargo check",
            &output,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        subset_wave::assert_wave(&output);
        assert_eq!(
            reduced.adapter,
            wave_output_route::output_adapter("process_exec", &output)
        );
        let shown = warning_count.min(10);
        for index in 0..shown {
            assert!(reduced.text.contains(&format!("src/w{index}.rs:2:3")));
        }
        for index in shown..warning_count {
            assert!(!reduced.text.contains(&format!("src/w{index}.rs:2:3")));
        }
        assert!(reduced.text.contains("src/main.rs:8:9"));
        assert_eq!(reduced.text.matches("warning: unused").count(), shown);
        assert!(reduced.text.contains(&format!(
            "shown 1 of 1 errors, {shown} of {warning_count} warnings"
        )));
        assert!(
            reduced.text.contains("task_output"),
            "warning repair detail requires paging: {}",
            reduced.text
        );
    }
}

#[test]
fn fitting_shell_clippy_output_groups_policy_and_keeps_all_locations() {
    let mut output = padded("");
    for (index, lint) in ["lint_one", "lint_one", "lint_two"].iter().enumerate() {
        output.push_str(&format!(
            "error: {lint}\n  --> src/main.rs:{index}:1\n   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#{lint}\n   = note: `-D clippy::{lint}` implied by `-D warnings`\n   = help: to override `-D warnings` add `#[allow(clippy::{lint})]`\n"
        ));
    }
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    subset_wave::assert_wave(&output);
    assert_eq!(
        reduced.adapter,
        wave_output_route::output_adapter("process_exec", &output)
    );
    assert_eq!(reduced.text.matches("index.html#lint_one").count(), 1);
    assert_eq!(reduced.text.matches("index.html#lint_two").count(), 1);
    assert_eq!(reduced.text.matches("src/main.rs:").count(), 3);
    assert!(reduced.text.contains("same cause: 2 diagnostics"));
}

#[test]
fn shell_compiler_output_caps_escaped_bodies_and_keeps_180_errors() {
    let mut output = String::new();
    for index in 0..180 {
        output.push_str(&format!(
            "error[E0308]: mismatch {index}\n  --> src/main.rs:{index}:1\n   |\n{index} | {}\n   | ^^^^^ expected `u64`\nhelp: repair type {index}\n\n",
            "\\\"".repeat(600)
        ));
    }
    output.push_str("error: could not compile `fixture` due to 180 previous errors\n");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(provider_request_text_projection_bytes(&reduced.text) < REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    for index in 0..180 {
        assert!(
            reduced
                .text
                .contains(&format!("error[E0308]: mismatch {index}\n"))
        );
        assert!(reduced.text.contains(&format!("--> src/main.rs:{index}:1")));
    }
    assert!(reduced.text.contains("task_output"));
}

fn failures(count: usize, body_bytes: usize, totals: bool) -> String {
    let mut output =
        "     Running unittests src/lib.rs (target/debug/deps/fixture)\nrunning 250 tests\n"
            .to_owned();
    for index in 0..200 {
        output.push_str(&format!("test pass_{index} ... ok\n"));
    }
    for index in 0..count {
        output.push_str(&format!("test fail_{index} ... FAILED\n"));
    }
    output.push_str("\nfailures:\n\n");
    for index in 0..count {
        output.push_str(&format!(
            "---- fail_{index} stdout ----\n{}\nthread 'fail_{index}' panicked at src/lib.rs:{}:7:\nrepair message {index}\n  left: {index}\n right: {}\n\n",
            "x".repeat(body_bytes), index + 10, index + 1
        ));
    }
    output.push_str("failures:\n");
    for index in 0..count {
        output.push_str(&format!("    fail_{index}\n"));
    }
    if totals {
        output.push_str(&format!("\ntest result: FAILED. 200 passed; {count} failed; 2 ignored; 0 measured; 0 filtered out\nerror: test failed, to rerun pass `--lib`\n"));
    }
    output
}

#[test]
fn large_libtest_preserves_each_name_location_message_assertion_and_rerun() {
    let output = failures(30, 3500, true);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Test);
    assert!(
        reduced
            .text
            .starts_with("cargo test: 30 failed, 200 passed, 2 ignored")
    );
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
    for index in 0..30 {
        assert!(
            reduced
                .text
                .contains(&format!("test fail_{index} ... FAILED"))
        );
        assert!(
            reduced
                .text
                .contains(&format!("src/lib.rs:{}:7:", index + 10))
        );
        assert!(reduced.text.contains(&format!("repair message {index}\n")));
        assert!(reduced.text.contains(&format!("  left: {index}\n")));
    }
    assert!(reduced.text.contains("Running unittests"));
    assert!(reduced.text.contains("test result: FAILED."));
    assert!(reduced.text.contains("to rerun pass `--lib`"));
    assert!(!reduced.text.contains("test pass_"));
}

#[test]
fn libtest_without_terminal_counts_reports_unknown_and_keeps_every_failure() {
    let output = failures(25, 8000, false);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("totals unknown"));
    for index in 0..25 {
        assert!(
            reduced
                .text
                .contains(&format!("test fail_{index} ... FAILED"))
        );
        assert!(reduced.text.contains(&format!("repair message {index}\n")));
    }
}

#[test]
fn oversized_panic_messages_shorten_bodies_before_any_name() {
    let mut output = failures(30, 0, true);
    for index in 0..30 {
        output = output.replace(
            &format!("repair message {index}\n"),
            &format!("repair message {index}: {}\n", "x".repeat(6000)),
        );
    }
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(reduced.text.contains("failure body shortened"));
    for index in 0..30 {
        assert!(
            reduced
                .text
                .contains(&format!("test fail_{index} ... FAILED"))
        );
        assert!(
            reduced
                .text
                .contains(&format!("src/lib.rs:{}:7:", index + 10))
        );
        assert!(reduced.text.contains(&format!("repair message {index}:")));
    }
}

#[test]
fn repeated_test_names_keep_both_binary_contexts_and_panic_messages() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let suite = |binary, line| {
        format!(
            "     Running tests/{binary}.rs (target/debug/deps/{binary})\nrunning 1 tests\ntest same_name ... FAILED\n\nfailures:\n\n---- same_name stdout ----\nthread 'same_name' panicked at src/lib.rs:{line}:4:\nrepair {binary}\n\nfailures:\n    same_name\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        )
    };
    let output = padded(&(suite("first", 3) + &suite("second", 9)));
    subset_wave::assert_presentation_bounds(&output);
}

#[test]
fn compiler_errors_after_a_passing_binary_survive_test_routing() {
    let output = padded(concat!(
        "     Running tests/first.rs (target/debug/deps/first)\n",
        "running 1 test\ntest pass ... ok\n",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        "error[E0308]: mismatch\n  --> src/second.rs:9:7\n",
        "   |\n9  | let a: u32 = false;\n   |              ^^^^^\n",
        "help: use an integer\n",
        "error: could not compile `second` due to 1 previous error\n",
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    for clue in [
        "error[E0308]: mismatch",
        "src/second.rs:9:7",
        "help: use an integer",
        "could not compile `second`",
    ] {
        assert!(reduced.text.contains(clue), "missing {clue}");
    }
}

#[test]
fn doctest_compiler_diagnostics_survive_a_large_failure_body() {
    let diagnostic = "error[E0308]: mismatch\n  --> src/lib.rs:17:7\n   |\n17 | let a: u32 = false;\n   |              ^^^^^\nhelp: use an integer\n";
    let output = format!(
        "   Doc-tests fixture\nrunning 1 test\ntest src/lib.rs - example (line 12) ... FAILED\n\nfailures:\n\n---- src/lib.rs - example (line 12) stdout ----\n{}\n{diagnostic}error: aborting due to 1 previous error\nCouldn't compile the test.\n\nfailures:\n    src/lib.rs - example (line 12)\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\nerror: doctest failed, to rerun pass `--doc`\n",
        "ordinary test context\n".repeat(400)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains(diagnostic.trim_end()));
    assert!(
        reduced
            .text
            .contains("src/lib.rs - example (line 12) ... FAILED")
    );
    assert!(reduced.text.contains("Couldn't compile the test."));
    assert!(reduced.text.contains("to rerun pass `--doc`"));
    assert!(provider_request_text_projection_bytes(&reduced.text) <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
}

#[test]
fn quiet_partial_libtest_keeps_multiline_assertion_and_unknown_counts() {
    let output = padded(concat!(
        "running 1 test\nF\nfailures:\n\n---- broken stdout ----\n",
        "thread 'broken' panicked at src/lib.rs:3:4:\n",
        "assertion `left == right` failed\n  left: [\n    1,\n    2,\n  ]\n right: [3]\n\n",
        "failures:\n    broken\n",
        "test result: FAILED. 0 passed; 1 failed;\n",
    ));
    subset_wave::assert_presentation_bounds(&output);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("src/lib.rs:3:4"));
    assert!(
        reduced
            .text
            .contains("  left: [\n    1,\n    2,\n  ]\n right: [3]")
    );
}

#[test]
fn summary_only_failed_capture_reports_missing_names_honestly() {
    let output = padded(concat!(
        "test result: FAILED. 7 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n",
        "error: test failed, to rerun pass `--test integration`\n",
    ));
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(
        reduced
            .text
            .contains("parsed 0 failing names; test result reported 2 failed")
    );
    assert!(!reduced.text.contains("all 2 failures shown"));
    assert!(reduced.text.contains("to rerun pass `--test integration`"));
}

#[test]
fn short_shell_compiler_output_stays_verbatim_and_background_matches() {
    let output = "error[E0308]: mismatch\n  --> src/main.rs:2:3\nhelp: change the type\n";
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
    assert!(reduced.text.ends_with(output));
    assert!(reduced.savings.is_none());
    let (digest, complete) =
        task_completion_digest_for_command("cargo check", output.as_bytes(), true).expect("digest");
    assert_eq!(digest, reduced.text);
    assert!(complete);
    let (digest, complete) =
        task_completion_digest_for_command("cargo test", failures(25, 500, true).as_bytes(), true)
            .expect("digest");
    assert!(!complete);
    assert!(digest.contains("cargo test:"));
}

#[test]
fn small_ansi_rust_accounts_for_transformation_and_keeps_source_lines() {
    let output = "\x1b[31merror[E0308]: mismatch\x1b[0m\n  --> src/main.rs:2:3\n";
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    let Some(savings) = reduced.savings else {
        assert_eq!(
            reduced.text, output,
            "a fitting ANSI capture stays whole when metadata would grow it"
        );
        return;
    };
    assert!(
        reduced
            .text
            .contains("error[E0308]: mismatch\n  --> src/main.rs:2:3")
    );
    assert!(savings.omitted_bytes_exact);
    assert_eq!(
        savings.input_bytes as usize,
        provider_request_text_projection_bytes(output)
    );
    assert_eq!(
        savings.output_bytes as usize,
        provider_request_text_projection_bytes(&reduced.text)
    );
}

#[test]
fn non_rust_and_unparsed_output_keep_existing_routes() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();
    for (input, adapter) in [
        ("command completed\n", OutputAdapter::Generic),
        ("npm WARN deprecated thing\n", OutputAdapter::PackageManager),
        (
            "Traceback\nCaused by: bad input\n",
            OutputAdapter::StackTrace,
        ),
    ] {
        let reduced = reduce_command_output(
            "process_exec",
            "cargo check",
            input,
            false,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert_eq!(reduced.adapter, adapter);
        assert_eq!(reduced.text, input);
    }
    let unfinished = "running 3 tests\n";
    assert!(subset_wave::assert_wave(unfinished).counts.is_none());
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        unfinished,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Generic);
    assert!(reduced.text.ends_with(unfinished));
    assert_eq!(
        subset_wave::assert_compiler_regions(unfinished, "bare test header"),
        3
    );
    for line in [
        "external application could not compile its settings\n",
        "rust: external application could not compile its settings\n",
    ] {
        let output = line.repeat(180);
        let inline = reduce_command_output(
            "process_exec",
            "cargo check",
            &output,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        let (digest, _) =
            task_completion_digest_for_command("cargo check", output.as_bytes(), true)
                .expect("digest");
        let cap = haider_protocol::task::TASK_TAIL_BYTES - 1024;
        assert!(provider_request_text_projection_bytes(&digest) <= cap);
        let marker: serde_json::Value = digest
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|v| v["haider_elision_v1"]["omitted_bytes_exact"] == true)
            .expect("digest omission marker");
        let info = &marker["haider_elision_v1"];
        let head = info["retained_head_bytes"].as_u64().expect("head") as usize;
        let tail = info["retained_tail_bytes"].as_u64().expect("tail") as usize;
        let omitted = info["omitted_bytes"].as_u64().expect("omitted") as usize;
        assert_eq!(info["omitted_bytes_exact"], true);
        assert_eq!(head + tail + omitted, inline.text.len());
        assert!(digest.starts_with(&inline.text[..head]));
        assert!(digest.ends_with(&inline.text[inline.text.len() - tail..]));
    }
}

#[test]
fn background_compiler_budget_preserves_indexes_and_exact_body_counts() {
    let blocks = (0..12).map(|index| format!(
        "error[E0308]: mismatch {index}\n  --> src/main.rs:{index}:1\n   |\n{index} | {}\nhelp: repair type {index}\n",
        "x".repeat(700)
    )).collect::<Vec<_>>();
    let output = padded(
        &(blocks.join("\n") + "\nerror: could not compile `fixture` due to 12 previous errors\n"),
    );
    let (digest, complete) =
        task_completion_digest_for_command("cargo check", output.as_bytes(), true).expect("digest");
    assert!(!complete);
    assert!(digest.len() <= haider_protocol::task::TASK_TAIL_BYTES);
    let mut shown = 0;
    for (index, block) in blocks.iter().enumerate() {
        assert!(digest.contains(&format!("error[E0308]: mismatch {index}\n")));
        assert!(digest.contains(&format!("--> src/main.rs:{index}:1")));
        if digest.contains(block.trim_end()) {
            shown += 1;
        }
    }
    let shortened = digest
        .matches("[... diagnostic block shortened; complete block in capture ...]")
        .count();
    let bodies_shown = shown + shortened;
    assert!(shown < blocks.len());
    assert!(bodies_shown <= blocks.len());
    assert!(!digest.lines().any(|line| line.starts_with("rust:")));
    assert!(digest.contains("compiler output lines omitted; page with task_output"));
    let (again, _) =
        task_completion_digest_for_command("cargo check", output.as_bytes(), true).expect("digest");
    assert_eq!(digest, again);
}

#[test]
fn background_libtest_budget_selects_whole_bodies_and_complete_prefix_indexes() {
    let output = failures(8, 800, true);
    let (digest, complete) =
        task_completion_digest_for_command("cargo test", output.as_bytes(), true).expect("digest");
    assert!(!complete);
    assert!(digest.len() <= haider_protocol::task::TASK_TAIL_BYTES);
    let mut shown = 0;
    let mut omitted_prefix = false;
    for index in 0..8 {
        if !digest.contains(&format!("test fail_{index} ... FAILED")) {
            omitted_prefix = true;
            continue;
        }
        assert!(!omitted_prefix, "identity index must retain a prefix");
        shown += 1;
        assert!(digest.contains(&format!("src/lib.rs:{}:7:", index + 10)));
        assert!(digest.contains(&format!("repair message {index}\n")));
        assert!(digest.contains(&format!("  left: {index}\n")));
        assert!(digest.contains(&format!(" right: {}\n", index + 1)));
    }
    assert!(shown > 0);
    let omitted = digest
        .lines()
        .find_map(|line| {
            line.strip_suffix(" more omitted; page with task_output")
                .and_then(|count| count.parse::<usize>().ok())
        })
        .unwrap_or(0);
    assert_eq!(shown + omitted, 8);
    assert!(
        digest.contains(&"x".repeat(800)),
        "fill a complete body first"
    );
    assert!(digest.contains("Running unittests"));
    assert!(digest.contains("test result: FAILED."));
    assert!(digest.contains("to rerun pass `--lib`"));
}

#[test]
fn partial_later_binary_does_not_turn_known_subset_into_complete_totals() {
    let first = concat!(
        "     Running unittests src/first.rs (target/debug/deps/first)\nrunning 1 test\n",
        "test first::broken ... FAILED\nfailures:\n\n---- first::broken stdout ----\n",
        "thread 'first::broken' panicked at src/first.rs:5:7:\nrepair the first binary\n\n",
        "failures:\n    first::broken\n\n",
        "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
    );
    let output = padded(
        &(first.to_owned()
            + "     Running unittests src/second.rs (target/debug/deps/second)\nrunning 1 test\ntest second::ok ... ok\n"),
    );
    subset_wave::assert_presentation_bounds(&output);
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("test first::broken ... FAILED"));
    assert!(reduced.text.contains("src/first.rs:5:7:"));
    assert!(reduced.text.contains("repair the first binary"));
}

#[test]
fn cargo_summary_text_in_failure_stdout_is_data_not_a_reported_total() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let printed =
        "test result: ok. 999 passed; 111 failed; 222 ignored; 0 measured; 0 filtered out";
    let output = padded(&format!(
        "running 1 test\ntest broken ... FAILED\nfailures:\n\n---- broken stdout ----\n{printed}\nthread 'broken' panicked at src/lib.rs:5:7:\nrepair it\n\nfailures:\n    broken\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    ));
    subset_wave::assert_presentation_bounds(&output);
}

#[test]
fn doctest_diagnostic_continuations_remain_owned_failure_text() {
    let diagnostic = concat!(
        "error[E0308]: mismatched types\n  --> src/lib.rs:17:7\n",
        "   |\n17 | let value: u32 = false;\n   |                  ^^^^^\n",
        "help: change the expression\n    WRAPPED_REPAIR_MARKER belongs to that help\n",
        "   = note: required by this example\n             continuation of the note\n",
    );
    for newline in ["\n", "\r\n"] {
        for padding in [1000, 4000] {
            let raw = format!(
                "   Doc-tests fixture\nrunning 1 test\ntest src/lib.rs - example (line 12) ... FAILED\n\nfailures:\n\n---- src/lib.rs - example (line 12) stdout ----\n{}{diagnostic}Couldn't compile the test.\n\nfailures:\n    src/lib.rs - example (line 12)\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: doctest failed, to rerun pass `--doc`\n",
                "ordinary unrelated context\n".repeat(padding),
            ).replace('\n', newline);
            let foreground = reduce_command_output(
                "process_exec",
                "cargo test",
                &raw,
                true,
                haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
            )
            .text;
            let (digest, _) = haider_tools::task_completion_digest_for_command(
                "cargo test",
                raw.as_bytes(),
                true,
            )
            .expect("digest");
            for view in [&foreground, &digest] {
                let normalized = view.replace("\r\n", "\n");
                assert!(normalized.contains(diagnostic.trim_end()), "{normalized}");
                assert!(!view.lines().any(|line| line.starts_with("rust:")));
                assert!(view.contains("Couldn't compile the test."));
            }
        }
    }
}
