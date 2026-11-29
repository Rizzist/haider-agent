#![allow(clippy::expect_used)]
#[path = "support/shell_output_routes.rs"]
mod shell_output_routes;

#[test]
fn direct_cargo_test_uses_wave_output_route() {
    shell_output_routes::command("cargo test");
}

#[test]
fn cargo_alias_uses_wave_output_route() {
    shell_output_routes::command("cargo t");
}

#[test]
fn cargo_bench_uses_wave_output_route() {
    shell_output_routes::command("cargo bench");
}

#[test]
fn cargo_nextest_uses_wave_output_route() {
    shell_output_routes::command("cargo nextest run");
}

#[test]
fn cargo_options_uses_wave_output_route() {
    shell_output_routes::command("cargo +nightly --config build.jobs=2 test");
}

#[test]
fn direct_compiler_uses_wave_output_route() {
    shell_output_routes::command("cargo check");
}

#[test]
fn rustc_uses_wave_output_route() {
    shell_output_routes::command("rustc src/lib.rs");
}

#[test]
fn assignment_uses_wave_output_route() {
    shell_output_routes::command("A=x cargo test");
}

#[test]
fn redirect_uses_wave_output_route() {
    shell_output_routes::command("2>out cargo test");
}

#[test]
fn pipeline_uses_wave_output_route() {
    shell_output_routes::command("echo cargo test | cargo check");
}

#[test]
fn and_list_uses_wave_output_route() {
    shell_output_routes::command("false && cargo test");
}

#[test]
fn or_list_uses_wave_output_route() {
    shell_output_routes::command("false || cargo test");
}

#[test]
fn sequence_uses_wave_output_route() {
    shell_output_routes::command("cargo test; cargo check");
}

#[test]
fn newline_uses_wave_output_route() {
    shell_output_routes::command("cargo test\ncargo check");
}

#[test]
fn subshell_uses_wave_output_route() {
    shell_output_routes::command("(cargo test)");
}

#[test]
fn group_uses_wave_output_route() {
    shell_output_routes::command("{ cargo test; }");
}

#[test]
fn negation_uses_wave_output_route() {
    shell_output_routes::command("! cargo test");
}

#[test]
fn function_uses_wave_output_route() {
    shell_output_routes::command("cargo() { :; }; cargo test");
}

#[test]
fn shell_wrapper_uses_wave_output_route() {
    shell_output_routes::command("sh -c 'cargo test'");
}

#[test]
fn env_wrapper_uses_wave_output_route() {
    shell_output_routes::command("env -u X cargo test");
}

#[test]
fn env_split_uses_wave_output_route() {
    shell_output_routes::command("env -S \"cargo test\"");
}

#[test]
fn env_escape_uses_wave_output_route() {
    shell_output_routes::command("env -S \"cargo 'test\\\\_x'\"");
}

#[test]
fn command_wrapper_uses_wave_output_route() {
    shell_output_routes::command("command -p cargo test");
}

#[test]
fn exec_wrapper_uses_wave_output_route() {
    shell_output_routes::command("exec -a display cargo test");
}

#[test]
fn sudo_wrapper_uses_wave_output_route() {
    shell_output_routes::command("sudo -u worker cargo test");
}

#[test]
fn timeout_wrapper_uses_wave_output_route() {
    shell_output_routes::command("timeout 1 cargo test");
}

#[test]
fn reserved_time_uses_wave_output_route() {
    shell_output_routes::command("time -f x cargo test");
}

#[test]
fn time_separator_uses_wave_output_route() {
    shell_output_routes::command("time ; cargo test");
}

#[test]
fn zsh_equals_uses_wave_output_route() {
    shell_output_routes::command("=cargo test");
}

#[test]
fn zsh_reserved_uses_wave_output_route() {
    shell_output_routes::command("nocorrect ; cargo test");
}

#[test]
fn brace_expansion_uses_wave_output_route() {
    shell_output_routes::command("cargo {test,}");
}

#[test]
fn parameter_expansion_uses_wave_output_route() {
    shell_output_routes::command("cargo \"$SUB\"");
}

#[test]
fn ansi_quote_uses_wave_output_route() {
    shell_output_routes::command("cargo $'test'");
}

#[test]
fn glob_uses_wave_output_route() {
    shell_output_routes::command("cargo t*");
}

#[test]
fn malformed_uses_wave_output_route() {
    shell_output_routes::command("| cargo test &&");
}

#[test]
fn quoted_words_uses_wave_output_route() {
    shell_output_routes::command("'cargo' \"test\"");
}

#[test]
fn windows_path_uses_wave_output_route() {
    shell_output_routes::command("\"C:\\Tools\\cargo.EXE\" test");
}

#[test]
fn comment_uses_wave_output_route() {
    shell_output_routes::command("echo ready # cargo test");
}

#[test]
fn empty_uses_wave_output_route() {
    shell_output_routes::command("");
}

#[test]
fn unicode_uses_wave_output_route() {
    shell_output_routes::command("工具 cargo test");
}

#[test]
fn astra_r17_native_commands_and_180_error_controls_use_wave_output_routes() {
    use sha2::Digest as _;
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r17/commands.unix.json"))
            .expect("commands");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut views = 0;
    for row in rows.as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        views += shell_output_routes::capture(
            row["command"].as_str().expect("command"),
            std::str::from_utf8(&bytes).expect("UTF-8"),
            row["rc"].as_i64().expect("exit") != 0,
        );
    }
    assert_eq!(views, (363 + 5) * 8);
    println!(
        "r17: 363 commands / 2904 views; 180-error controls: 5 / 40; 0 route differences or invented summaries"
    );
}

#[test]
fn earlier_native_captures_keep_wave_output_routes() {
    use sha2::Digest as _;
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/shell_route_history.json")).expect("history");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut views = 0;
    for row in rows.as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        views += shell_output_routes::capture(
            row["command"].as_str().expect("command"),
            std::str::from_utf8(&bytes).expect("UTF-8"),
            row["failed"].as_bool().expect("failed"),
        );
    }
    assert_eq!(views, rows.as_array().expect("rows").len() * 8);
    println!(
        "history: {} captures / {views} views",
        rows.as_array().expect("rows").len()
    );
}

#[test]
fn wrapper_cases_and_siblings_keep_wave_output_routes() {
    for json in [
        include_str!("fixtures/subset_r15/fresh-syntax-results.json"),
        include_str!("fixtures/subset_r15/syntax-siblings-results.json"),
    ] {
        let value: serde_json::Value = serde_json::from_str(json).expect("matrix");
        let rows = value
            .as_array()
            .unwrap_or_else(|| value["rows"].as_array().expect("rows"));
        assert!(rows.len() == 277 || rows.len() == 30);
        for row in rows {
            shell_output_routes::command(row["command"].as_str().expect("command"));
        }
    }
}

#[test]
fn random_shell_text_cannot_select_an_output_route() {
    let alphabet = b"cargo test!$`\\#;|&(){}[]*?~=<>\"' \n\t";
    let raw = "error[E0308]: example\n --> printed.rs:1:2\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n";
    let mut state = 0x9876_5432_1234_5678u64;
    for n in 0..100_000 {
        let mut command = String::new();
        for _ in 0..n % 64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            command.push(char::from(alphabet[state as usize % alphabet.len()]));
        }
        let view = haider_tools::reduce_command_output("shell", &command, raw, true, 65536);
        assert_eq!(
            view.adapter,
            haider_tools::OutputAdapter::RustCompiler,
            "{command}"
        );
        assert!(!view.text.starts_with("cargo test:"));
    }
}

#[test]
fn typed_test_run_keeps_test_presentation_for_unframed_output() {
    let raw = "error[E0308]: printed example\n --> printed.rs:1:2\n";
    let shell = haider_tools::reduce_command_output("process_exec", "cargo test", raw, true, 65536);
    let typed = haider_tools::reduce_command_output("test_run", "anything", raw, true, 65536);
    assert_eq!(shell.adapter, haider_tools::OutputAdapter::RustCompiler);
    assert_eq!(typed.adapter, haider_tools::OutputAdapter::Test);
    assert!(typed.text.contains(raw));
    assert!(!typed.text.lines().any(|line| line.starts_with("rust:")));
}

#[test]
fn shell_output_cap_keeps_exact_omitted_bytes() {
    let raw = (0..10_000)
        .map(|n| format!("ordinary output line {n}\n"))
        .collect::<String>();
    let view = haider_tools::reduce_command_output("shell", "cargo test", &raw, false, 1024);
    assert!(haider_tools::provider_request_text_projection_bytes(&view.text) <= 1024);
    let savings = view.savings.expect("capped output");
    assert!(savings.omitted_bytes_exact);
    assert_eq!(
        savings.omitted_bytes
            + savings.retained_head_bytes.expect("head")
            + savings.retained_tail_bytes.expect("tail"),
        raw.len() as u64
    );
}

#[test]
fn capped_test_output_keeps_a_paging_hint() {
    let raw = format!(
        "running 1 test\ntest owner ... FAILED\nfailures:\n---- owner stdout ----\nthread 'owner' panicked at owner.rs:7:8:\n{}\nfailures:\n    owner\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
        "repair text\n".repeat(5000)
    );
    let digest =
        haider_tools::task_completion_digest_for_command("cargo test", raw.as_bytes(), true)
            .expect("digest")
            .0;
    assert!(
        digest.contains("task_output"),
        "paging hint missing: {digest}"
    );
    assert!(haider_tools::provider_request_text_projection_bytes(&digest) <= 4096);
}

#[test]
fn attribution_fields_match_the_wave_for_a_failed_test() {
    let raw = "running 1 test\ntest owner ... FAILED\nfailures:\n---- owner stdout ----\nthread 'owner' panicked at owner.rs:7:8:\nrepair text\nfailures:\n    owner\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n";
    let actual = haider_tools::summarize_test_output(raw);
    let actual = serde_json::to_value(actual).expect("summary");
    assert_eq!(actual["format"], "cargo_test");
    assert_eq!(
        actual["counts"],
        serde_json::json!({"passed":0,"failed":1,"ignored":0})
    );
    assert_eq!(actual["failures"][0]["name"], "owner");
    assert!(
        actual["failures"][0]["detail"]
            .as_str()
            .expect("detail")
            .contains("owner.rs:7:8")
    );
}

#[test]
fn shell_compiler_omissions_count_every_source_line_and_keep_paging() {
    for newline in ["\n", "\r\n"] {
        let raw = (0..180).map(|n| format!("error[E0308]: mismatch {n}\n --> src/lib.rs:{n}:2\n   | {}\nhelp: repair {n}\n\n", "body ".repeat(300))).collect::<String>().replace('\n', newline);
        for cap in [1024, 4096, 65536] {
            let view = haider_tools::reduce_command_output("shell", "cargo test", &raw, true, cap);
            assert_eq!(view.adapter, haider_tools::OutputAdapter::RustCompiler);
            assert!(haider_tools::provider_request_text_projection_bytes(&view.text) <= cap);
            let omitted: usize = view
                .text
                .lines()
                .find_map(|line| {
                    line.strip_suffix(" more compiler output lines omitted; page with task_output")
                })
                .expect("paging and exact omitted lines")
                .parse()
                .expect("count");
            let source: std::collections::HashSet<_> = raw.lines().collect();
            let shown = view
                .text
                .lines()
                .filter(|line| !line.is_empty() && source.contains(line))
                .count();
            assert_eq!(shown + omitted, raw.lines().count(), "{cap}: {}", view.text);
            assert!(!view.text.lines().any(|line| line.starts_with("rust:")));
        }
    }
}

#[test]
fn escaped_shell_digests_keep_the_provider_cap_and_exact_byte_counts() {
    for newline in ["\n", "\r\n"] {
        let raw = (0..400)
            .map(|n| format!("ordinary {n}: \0\"\\猫{newline}"))
            .collect::<String>();
        let inline =
            haider_tools::reduce_command_output("process_exec", "cargo test", &raw, false, 65536)
                .text;
        let (digest, complete) =
            haider_tools::task_completion_digest_for_command("cargo test", raw.as_bytes(), false)
                .expect("digest");
        assert!(!complete);
        assert!(haider_tools::provider_request_text_projection_bytes(&digest) <= 3072);
        let marker: serde_json::Value = digest
            .lines()
            .find_map(|line| serde_json::from_str(line).ok())
            .expect("exact omission marker");
        let info = &marker["haider_elision_v1"];
        assert_eq!(info["scope"], "background_task_digest_byte_cap");
        assert_eq!(info["omitted_bytes_exact"], true);
        let head = info["retained_head_bytes"].as_u64().expect("head") as usize;
        let tail = info["retained_tail_bytes"].as_u64().expect("tail") as usize;
        let omitted = info["omitted_bytes"].as_u64().expect("omitted") as usize;
        assert_eq!(head + tail + omitted, inline.len());
        assert!(digest.starts_with(&inline[..head]));
        assert!(digest.ends_with(&inline[inline.len() - tail..]));
    }
}
