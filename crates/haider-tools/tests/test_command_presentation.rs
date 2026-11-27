#![allow(clippy::expect_used)]
#[path = "support/shell_grammar.rs"]
mod shell_grammar;
#[path = "support/wave_output_route.rs"]
mod wave_output_route;
use haider_tools::{
    OutputAdapter, REDUCED_TOOL_OUTPUT_MAX_BYTES, is_test_command,
    provider_request_text_projection_bytes, reduce_command_output, reduce_tool_output,
    task_completion_digest_for_command,
};

fn diagnostics() -> String {
    (0..40)
        .map(|n| {
            format!(
                "error[E0308]: example_{n}\n  --> src/lib.rs:{n}:59\nwarning: example_warning_{n}\n"
            )
        })
        .collect()
}

#[test]
fn command_routing_without_output_framing() {
    let raw = diagnostics();
    assert!(raw.len() > haider_tools::PROCESS_INLINE_RETENTION_BYTES);
    for command in [
        "cargo test",
        "cargo t --lib",
        "cargo bench --bench custom",
        "cargo nextest run",
        "cargo nextest --color always --config-file nextest.toml run",
        "cargo nextest -P ci --tool-config-file probe:/tmp/tool.toml --user-config-file none run",
        "cargo nextest --manifest-path /tmp/Cargo.toml run --profile ci",
        "cargo +nightly --color always --config build.jobs=2 test -q",
        "cargo --locked --offline -v nextest --color=never run",
        "cargo check --features bad; cargo test --lib",
        "cargo t && cargo check",
        "cargo check\ncargo test",
        "cargo +nightly -Z unstable-options test --all-targets",
        "false||cargo bench",
        "cargo check || { cargo test; }",
        "echo ready | cargo t",
        "(cargo test)",
        "CARGO_TERM_COLOR=never /usr/bin/cargo t",
        "CARGO_TERM_COLOR='never' /usr/bin/cargo t",
        "env RUST_BACKTRACE=1 cargo test",
        "cargo --color '' test",
        "cargo --config '' t",
        "env -u RUSTC_WRAPPER cargo test",
        "env --unset=RUSTFLAGS --chdir /tmp cargo t",
        "env -P '/tmp/tool chain' cargo bench",
        "env -vu RUSTC_WRAPPER cargo test",
        "env -S 'cargo test --lib'",
        "env --split-string='cargo' test --lib",
        "env -iS 'cargo test'",
        "env -S '' cargo t",
        "command -p cargo test",
        "exec -a displayed cargo test",
        "exec -a '' cargo t",
        "sudo -n -u worker -g staff cargo test",
        "sudo -nEu worker cargo bench",
        "sudo --user=worker -- cargo t",
        "time -f '%E' -o /tmp/test.log cargo test",
        "timeout -s TERM -k 1s 30s cargo bench",
        "gtimeout --signal TERM --kill-after=1s 1.5m cargo nextest run",
        "2>/tmp/test.log cargo test",
        ">/tmp/test.log cargo t",
        "2>&1 cargo bench",
        "cargo check; 2>/tmp/test.log cargo nextest run",
        "env -u UNUSED > /tmp/test.log cargo t",
        "cat <<EOF\nfixture\nEOF\ncargo test",
        "cargo test <<'EOF'\nnot a command\nEOF",
        "command cargo t",
        "timeout 30 cargo bench",
        "cargo \\\n        test",
        "'cargo' \"test\"",
        "cargo.exe test",
        "CARGO test",
        "\"C:\\Tools\\cargo.EXE\" test",
        "\"/tmp/tool chain/Cargo\" t",
    ] {
        if !shell_grammar::allowed(command) {
            assert_eq!(
                haider_tools::classify_command(command),
                haider_tools::CommandClass::Unknown,
                "{command}"
            );
            for tool in ["process_exec", "shell"] {
                let view =
                    reduce_command_output(tool, command, &raw, true, REDUCED_TOOL_OUTPUT_MAX_BYTES);
                assert_eq!(
                    view.adapter,
                    wave_output_route::output_adapter(tool, &raw),
                    "{command}"
                );
                let digest = task_completion_digest_for_command(command, raw.as_bytes(), true)
                    .expect("digest")
                    .0;
                assert!(
                    !digest.lines().any(|line| line.starts_with("rust:")),
                    "{command}: {digest}"
                );
            }
            continue;
        }
        assert!(is_test_command(command), "missed test command: {command}");
        for failed in [false, true] {
            let view = reduce_command_output(
                "process_exec",
                command,
                &raw,
                failed,
                REDUCED_TOOL_OUTPUT_MAX_BYTES,
            );
            assert_eq!(view.adapter, OutputAdapter::Test, "{command}");
            assert!(
                !view.text.lines().any(|line| line.starts_with("rust:")),
                "{command}: {}",
                view.text
            );
            for line in raw.lines() {
                assert!(view.text.contains(line), "{command}: lost {line}");
            }
            let digest = task_completion_digest_for_command(command, raw.as_bytes(), failed)
                .expect("digest")
                .0;
            assert!(
                !digest.lines().any(|line| line.starts_with("rust:")),
                "{command}: {digest}"
            );
            assert!(provider_request_text_projection_bytes(&digest) <= 4096);
            if !raw.lines().all(|line| digest.contains(line)) {
                assert!(
                    digest.contains("omitted") && digest.contains("task_output"),
                    "{digest}"
                );
            }
        }
    }
}

#[test]
fn non_test_commands_keep_real_compiler_counts() {
    let raw = format!(
        "{}{}",
        "    Checking dependency v0.1.0\n".repeat(300),
        diagnostics()
    );
    for command in [
        "cargo check",
        "cargo build -v",
        "cargo clippy",
        "cargo fmt",
        "cargo b",
        "cargo test-help",
        "echo cargo test",
        "printf '%s' 'cargo test'",
        "cargo check # cargo test",
        "cargo --config test check",
        "cargo nextest list",
        "cargo --config '' check",
        "cargo nextest --profile run list",
        "env -u RUSTC_WRAPPER echo cargo test",
        "env -S 'echo cargo test'",
        "env -S 'echo ready; cargo test'",
        "env --help cargo test",
        "command -v cargo test",
        "command -pv cargo test",
        "sudo --list cargo test",
        "sudo -nlu worker cargo test",
        "sudo -p 'cargo test' cargo check",
        "time --help cargo test",
        "time -f 'cargo test' cargo check",
        "timeout --help cargo test",
        "exec -a 'cargo test' cargo check",
        "sh --rcfile 'cargo test' script.sh",
        "sh -c 'echo ready' -c 'cargo test'",
        "sh --help -c 'cargo test'",
        "2>/tmp/test.log echo cargo test",
        "echo ready &>/tmp/test.log cargo test",
        "cat <<'EOF'\ncargo test\nEOF",
        "cat <<-EOF\n\tcargo test\n\tEOF",
        "cat <<< 'cargo test'",
        "'' cargo test",
        "cargo nextest list --test run",
        "cargo nextest help run",
        "cargo nextest --color always list --test run",
    ] {
        assert!(!is_test_command(command), "{command}");
        let view = reduce_command_output(
            "process_exec",
            command,
            &raw,
            true,
            REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert_eq!(view.adapter, OutputAdapter::RustCompiler, "{command}");
        if haider_tools::classify_command(command) == haider_tools::CommandClass::Compiler {
            assert!(
                view.text.starts_with("rust: 40 errors"),
                "{command}: {}",
                view.text
            );
        } else {
            assert!(
                !view.text.lines().any(|line| line.starts_with("rust:")),
                "{command}: {}",
                view.text
            );
        }
    }
}

#[test]
fn explicit_test_route_retains_medium_output_without_framing() {
    let raw = diagnostics();
    let view = reduce_tool_output("test_run", &raw, true);
    assert_eq!(view.text, raw, "fitting test output stays byte-identical");
    assert_eq!(view.adapter, OutputAdapter::Test);
    for line in raw.lines() {
        assert!(view.text.contains(line), "lost {line}");
    }
    assert!(!view.text.lines().any(|line| line.starts_with("rust:")));
}

#[test]
fn unknown_test_output_has_exact_omitted_lines() {
    // Escaping is part of the digest budget even when the source is short.
    let escaped = format!("{}\n", "error[E0308]: ".to_owned() + &"\u{1}".repeat(50)).repeat(20);
    for command in ["cargo test", "cargo bench", "cargo nextest run"] {
        let digest = task_completion_digest_for_command(command, escaped.as_bytes(), true)
            .expect("escaped digest")
            .0;
        assert!(provider_request_text_projection_bytes(&digest) <= 4096);
        assert!(digest.contains("omitted") && digest.contains("task_output"));
    }
    let raw = diagnostics().repeat(100);
    for command in ["cargo test", "cargo bench", "cargo nextest run"] {
        let view = reduce_command_output("process_exec", command, &raw, true, 4096);
        assert!(provider_request_text_projection_bytes(&view.text) <= 4096);
        let disclosure = view
            .text
            .lines()
            .find(|line| line.contains("more Cargo output lines omitted"))
            .expect("omitted lines");
        let omitted: usize = disclosure
            .split_whitespace()
            .next()
            .expect("number")
            .parse()
            .expect("count");
        let shown = view
            .text
            .lines()
            .filter(|line| raw.lines().any(|source| source == *line))
            .count();
        assert_eq!(
            shown + omitted,
            raw.lines().count(),
            "{command}: {}",
            view.text
        );
        assert!(view.text.contains("task_output"));
    }
}

#[test]
fn script_test_framing_adds_test_presentation() {
    let raw = "test result: ok. 1 passed; 0 failed; 0 ignored;";
    assert_eq!(
        reduce_command_output(
            "process_exec",
            "./tests.sh",
            raw,
            false,
            REDUCED_TOOL_OUTPUT_MAX_BYTES
        )
        .adapter,
        OutputAdapter::Test
    );
}

#[test]
fn public_test_output_keeps_fitting_unframed_diagnostics() {
    let raw = diagnostics();
    let view = haider_tools::render_test_run_output(
        &haider_tools::summarize_test_output(&raw),
        &raw,
        &haider_tools::TestRunRenderContext {
            call_id: "unframed",
            exit_code: Some(9),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    for line in raw.lines() {
        assert!(view.contains(line), "lost {line}");
    }
    assert!(
        provider_request_text_projection_bytes(&view)
            <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
    );
    let raw = raw.repeat(100);
    let view = haider_tools::render_test_run_output(
        &haider_tools::summarize_test_output(&raw),
        &raw,
        &haider_tools::TestRunRenderContext {
            call_id: "unframed-large",
            exit_code: Some(9),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
    );
    assert!(
        provider_request_text_projection_bytes(&view)
            <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
    );
    let disclosure = view
        .lines()
        .find(|line| line.contains("more Cargo output lines omitted"))
        .expect("omitted lines");
    let omitted: usize = disclosure
        .split_whitespace()
        .next()
        .expect("number")
        .parse()
        .expect("count");
    let shown = view
        .lines()
        .filter(|line| raw.lines().any(|source| source == *line))
        .count();
    assert_eq!(shown + omitted, raw.lines().count());
    assert!(view.contains("task_output"));
}

#[test]
fn astra_r13_command_syntax_matrix() {
    use haider_tools::{CommandClass, classify_command};
    let matrix: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r13/command-matrix-results.json"
    ))
    .expect("matrix");
    let classes: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r13/command-classes.json"))
            .expect("classes");
    let mut checked = 0;
    let mut limits = 0;
    for (row, class_row) in matrix["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .zip(classes.as_array().expect("classes"))
    {
        let command = row["command"].as_str().expect("command");
        let Some(expected) = row["expected"].as_bool() else {
            limits += 1;
            continue;
        };
        let class = classify_command(command);
        assert_eq!(class_row["command"], command);
        if !shell_grammar::allowed(command)
            || command.starts_with("sh ")
            || command.starts_with("bash ")
            || command.starts_with("if ")
            || command.starts_with("while ")
            || command == "rustup which cargo"
        {
            assert_eq!(class, CommandClass::Unknown, "{command}");
            checked += 1;
            continue;
        }
        assert_eq!(
            format!("{class:?}"),
            class_row["expected"].as_str().expect("class"),
            "{command}"
        );
        assert_eq!(
            class == CommandClass::Test,
            expected,
            "{command}: {class:?}"
        );
        checked += 1;
    }
    assert_eq!(checked, 71);
    assert_eq!(limits, 4);
}

#[test]
fn astra_r13_native_command_views() {
    use haider_tools::{CommandClass, classify_command};
    use sha2::Digest as _;
    let inputs: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r13/inputs.json")).expect("inputs");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r13");
    let mut checked = 0;
    for row in inputs.as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        if row["limit"] == true {
            continue;
        }
        let command = row["command"].as_str().expect("command");
        let class = classify_command(command);
        assert_eq!(
            format!("{class:?}"),
            shell_grammar::expected_name(command, row["class_"].as_str().expect("class")),
            "{command}"
        );
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        if row["raw"]
            .as_str()
            .expect("path")
            .contains("build-framing-")
        {
            continue;
        } // No actual compiler diagnostic in these build-script controls.
        let failed = row["failed"].as_bool().expect("exit");
        let view = reduce_command_output(
            "process_exec",
            command,
            raw,
            failed,
            REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        let digest = task_completion_digest_for_command(command, &bytes, failed)
            .expect("digest")
            .0;
        assert_eq!(
            view.adapter,
            match class {
                CommandClass::Test => OutputAdapter::Test,
                CommandClass::Compiler => OutputAdapter::RustCompiler,
                CommandClass::Unknown => wave_output_route::output_adapter("process_exec", raw),
            },
            "{command}"
        );
        for text in [&view.text, &digest] {
            assert_eq!(
                text.lines().any(|line| line.starts_with("rust:")),
                class == CommandClass::Compiler,
                "{command}: {text}"
            );
            if class == CommandClass::Compiler {
                assert!(!text.contains("cargo test: 0 failed"), "{command}: {text}");
                assert!(
                    text.contains("error[E0308]") && text.contains("src/lib.rs:"),
                    "{command}: {text}"
                );
            }
            checked += 1;
        }
    }
    assert!(checked >= 200, "{checked} views");
}

#[test]
fn three_command_classes_control_output_framing() {
    use haider_tools::{CommandClass, classify_command};
    for wrapper in [
        "nice -n 5",
        "rustup run stable",
        "nohup",
        "caffeinate -i",
        "timeout 30",
        "env -i PATH=/usr/bin",
    ] {
        for subcommand in ["test", "t", "bench", "nextest run"] {
            let command = format!("{wrapper} cargo {subcommand}");
            assert_eq!(classify_command(&command), CommandClass::Test, "{command}");
        }
        assert_eq!(
            classify_command(&format!("{wrapper} cargo check")),
            CommandClass::Compiler
        );
    }
    for command in [
        "cargo check",
        "cargo fmt",
        "rustc src/lib.rs",
        "./script; cargo check",
        "printf 'running 1 test'; cargo check",
        "cargo check; ./script",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Compiler,
            "{command}"
        );
        for header in [
            "running 1 test",
            "running 2 tests",
            "test result: ok. 1 passed; 0 failed; 0 ignored;",
            "   Doc-tests example",
            "    Starting 2 tests across 1 binary",
        ] {
            let raw = format!(
                "{header}\n{}{}",
                "    Checking dependency v0.1.0\n".repeat(300),
                diagnostics()
            );
            let view = reduce_command_output(
                "process_exec",
                command,
                &raw,
                true,
                REDUCED_TOOL_OUTPUT_MAX_BYTES,
            );
            assert_eq!(
                view.adapter,
                OutputAdapter::RustCompiler,
                "{command}: {header}"
            );
            assert!(view.text.starts_with("rust: 40 errors"), "{}", view.text);
        }
    }
    for command in ["./script", "printf hello", "./script rustc", ""] {
        assert_eq!(classify_command(command), CommandClass::Unknown);
        let raw = format!("running 2 tests\n{}", diagnostics());
        assert_eq!(
            reduce_command_output(
                "process_exec",
                command,
                &raw,
                true,
                REDUCED_TOOL_OUTPUT_MAX_BYTES
            )
            .adapter,
            OutputAdapter::RustCompiler
        );
    }
    assert_eq!(
        classify_command("cargo check; nice cargo test; ./script"),
        CommandClass::Test
    );
    assert_eq!(
        classify_command("env -u cargo echo test"),
        CommandClass::Unknown
    );
}
