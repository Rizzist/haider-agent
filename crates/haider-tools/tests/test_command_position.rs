#![allow(clippy::expect_used)]
#[path = "support/shell_grammar.rs"]
mod shell_grammar;
#[path = "support/wave_output_route.rs"]
mod wave_output_route;
use haider_tools::{
    CommandClass, OutputAdapter, classify_command, reduce_command_output,
    task_completion_digest_for_command,
};
use sha2::Digest as _;

#[test]
fn modeled_wrappers_consume_flags_and_values_before_programs() {
    for wrapper in [
        "env -i -u cargo CARGO_TERM_COLOR=never",
        "env --unset=cargo --chdir test",
        "env -S 'nice -n 5'",
        "command -p",
        "exec -cl -a cargo",
        "nice -n cargo",
        "nice --adjustment=test",
        "nohup",
        "time -p",
        "time -f cargo -o test",
        "caffeinate -dimsu -t cargo -w test",
        "timeout -v -s cargo -k test 30s",
        "gtimeout --signal=cargo --kill-after=test --foreground 1m",
        "rustup run cargo",
        "sudo -nEu cargo -g test -C cargo -D test -h cargo -p test",
        "sudo --user=cargo --group test --chdir cargo --",
        "doas -n -u cargo",
        "stdbuf -i cargo -otest --error=cargo",
        "ionice -t -c cargo -n test",
        "chrt -r -T cargo -P test -D cargo 1",
        "chrt --fifo 1",
        "taskset cargo",
        "taskset -c cargo",
        "taskset --cpu-list=test",
        "unbuffer -p",
        "flock -s -n -w cargo -E test ./cargo",
        "flock --timeout=cargo ./test",
        "env -i command -p nice -n 5 rustup run stable nohup caffeinate -i",
        "/usr/bin/nice -n 5",
        "env -- cargo=test",
        ">out nice -n 5",
    ] {
        for (program, expected) in [
            ("cargo test", CommandClass::Test),
            ("cargo bench", CommandClass::Test),
            ("cargo nextest run", CommandClass::Test),
            ("cargo check", CommandClass::Compiler),
            ("rustc src/lib.rs", CommandClass::Compiler),
            ("grep cargo test", CommandClass::Unknown),
        ] {
            let command = format!("{wrapper} {program}");
            assert_eq!(
                classify_command(&command),
                shell_grammar::expected(&command, expected),
                "{command}"
            );
        }
    }
}

#[test]
fn unknown_options_and_program_arguments_never_expose_cargo() {
    for wrapper in [
        "env",
        "command",
        "exec",
        "nice",
        "nohup",
        "time",
        "caffeinate",
        "timeout",
        "gtimeout",
        "sudo",
        "doas",
        "stdbuf",
        "ionice",
        "chrt",
        "taskset",
        "unbuffer",
        "flock",
    ] {
        for option in ["--unknown", "-Q", "-Qn", "--help", "--version"] {
            let command = format!("{wrapper} {option} cargo test");
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "{command}"
            );
        }
    }
    for command in [
        "xargs -I echo cargo test",
        "find ./cargo -exec cargo test \\;",
        "script -q sh cargo test",
        "parallel cargo test",
        "watch -n 1 cargo test",
        "grep cargo test",
        "rg cargo test",
        "ls cargo test",
        "wc cargo test",
        "head cargo test",
        "file cargo test",
        "git log --grep cargo test",
        "git diff -- cargo test",
        "git show cargo test",
        "sed -n cargo test",
        "sh -c 'cargo test'",
        "bash -lc 'cargo test'",
        "future-wrapper cargo test",
        "'if' cargo test",
        "\"then\" cargo test",
        "'!' cargo test",
        "'A=cargo' cargo test",
        "A\\=cargo cargo test",
        "A'B'=cargo cargo test",
        "env -u cargo test",
        "env -S 'cargo ${SUBCOMMAND}'",
        "SUBCOMMAND=test env --split-string='cargo ${SUBCOMMAND}'",
        "env -S 'cargo \"${SUBCOMMAND}\"'",
        "nice -n cargo test",
        "flock cargo test",
        "taskset cargo test",
        "chrt -r cargo test",
        "rustup which cargo test",
        "rustup run cargo test",
        "sudo -K cargo test",
        "doas -s cargo test",
        "chrt -m cargo test",
        "taskset -p cargo test",
        "flock -c 'cargo test' /tmp/lock",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "{command}"
        );
        assert_eq!(
            classify_command(&format!("{command}; cargo check")),
            shell_grammar::expected(&format!("{command}; cargo check"), CommandClass::Compiler),
            "{command}"
        );
        assert_eq!(
            classify_command(&format!("{command} | cargo test")),
            shell_grammar::expected(&format!("{command} | cargo test"), CommandClass::Test),
            "{command}"
        );
    }
    let native: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r14/program-word-boundaries.unix.json"
    ))
    .expect("native shell word controls");
    let rows = native["rows"].as_array().expect("controls");
    assert_eq!(rows.len(), 24);
    for row in rows {
        let command = row["command"].as_str().expect("command");
        let lookups = row["lookups"].as_array().expect("native shell lookups");
        assert_eq!(lookups.len(), 2);
        let expected = if lookups.iter().all(|lookup| lookup["rc"] == 0) {
            CommandClass::Test
        } else {
            assert!(lookups.iter().all(|lookup| lookup["rc"] == 1));
            CommandClass::Unknown
        };
        let compiler = command.replacen("cargo", "rustc", 1);
        let compiler_class = if expected == CommandClass::Test {
            CommandClass::Compiler
        } else {
            CommandClass::Unknown
        };
        for compiler in [compiler.clone(), format!("env -i nice -n 5 {compiler}")] {
            assert_eq!(
                classify_command(&compiler),
                shell_grammar::expected(&compiler, compiler_class),
                "{compiler:?}"
            );
        }
        for command in [
            command.to_owned(),
            format!("CARGO_TERM_COLOR=never {command}"),
            format!("env -i nice -n 5 {command}"),
        ] {
            assert_eq!(
                classify_command(&command),
                shell_grammar::expected(&command, expected),
                "native program word {}: {command:?}",
                row["separator_codepoint"]
            );
            assert_eq!(
                classify_command(&format!("{command}; cargo check")),
                shell_grammar::expected(
                    &format!("{command}; cargo check"),
                    if expected == CommandClass::Test {
                        CommandClass::Test
                    } else {
                        CommandClass::Compiler
                    }
                ),
                "{command:?}"
            );
            assert_eq!(
                classify_command(&format!("{command} | cargo test")),
                shell_grammar::expected(&format!("{command} | cargo test"), CommandClass::Test),
                "{command:?}"
            );
        }
        if expected == CommandClass::Unknown {
            let argument = command.strip_prefix("cargo").expect("Cargo name prefix");
            assert_eq!(
                classify_command(&format!("cargo {argument}")),
                shell_grammar::expected(&format!("cargo {argument}"), CommandClass::Compiler),
                "subcommand argument {argument:?}"
            );
            let mixed = format!("{command}; cargo check --features bad");
            let raw = include_str!("fixtures/subset_r14/own-native/literal-grep-framing.raw");
            let view = reduce_command_output("process_exec", &mixed, raw, true, 65536);
            assert_eq!(view.adapter, OutputAdapter::RustCompiler, "{mixed:?}");
            let digest = task_completion_digest_for_command(&mixed, raw.as_bytes(), true)
                .expect("compiler digest")
                .0;
            for text in [&view.text, &digest] {
                if shell_grammar::allowed(&mixed) {
                    assert!(text.contains("rust: 1 error"), "{mixed:?}: {text}");
                }
                assert!(!text.starts_with("cargo test:"), "{mixed:?}: {text}");
            }
        }
        assert_eq!(
            classify_command(&format!("grep {command}")),
            CommandClass::Unknown,
            "argument {command:?}"
        );
    }
    let env: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r14/env-word-splitting.json"))
            .expect("native env split controls");
    let rows = env["rows"].as_array().expect("env controls");
    assert_eq!(rows.len(), 24);
    for row in rows {
        let value = row["command"].as_str().expect("split value");
        let command = format!("env -S '{value}'");
        let expected = if row["stdout"] == "<cargo>\n<test>\n" {
            CommandClass::Test
        } else {
            assert_eq!(row["stdout"], format!("<{value}>\n"));
            CommandClass::Unknown
        };
        assert_eq!(
            classify_command(&command),
            shell_grammar::expected(&command, expected),
            "native env split {}: {command:?}",
            row["codepoint"]
        );
    }
    let escapes: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r14/env-escape-splitting.json"
    ))
    .expect("native env escape controls");
    let rows = escapes["rows"].as_array().expect("escape controls");
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row["rc"], 0);
        let value = row["command"].as_str().expect("escaped value");
        for option in ["-S", "--split-string"] {
            let command = format!("env {option} '{value}'");
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "{command}"
            );
            assert_eq!(
                classify_command(&format!("{command}; cargo check")),
                CommandClass::Compiler,
                "{command}"
            );
        }
    }
    for command in [
        "env -S 'cargo test \"unterminated'",
        "env --split-string \"cargo test 'unterminated\"",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "{command}"
        );
    }
    for (command, expected) in [
        (r#"env -S "cargo test '$'""#, CommandClass::Test),
        (r#"env -S "cargo '\${SUBCOMMAND}'""#, CommandClass::Compiler),
    ] {
        assert_eq!(
            classify_command(command),
            shell_grammar::expected(command, expected),
            "literal env split word: {command}"
        );
    }
}

#[test]
fn astra_r14_both_syntax_campaigns_follow_program_positions() {
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r14/syntax-expectations.json"))
            .expect("cases");
    let mut checked = 0;
    for row in rows.as_array().expect("rows") {
        let command = row["command"].as_str().expect("command");
        assert_eq!(
            format!("{:?}", classify_command(command)),
            shell_grammar::expected_name(command, row["expected"].as_str().expect("class")),
            "{command}"
        );
        checked += 1;
    }
    assert_eq!(checked, 103 + 64);
}

#[test]
fn astra_r14_native_views_use_the_wave_route_when_unclassified() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r14");
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r14/native-expectations.json"))
            .expect("inputs");
    let mut checked = 0;
    for row in rows.as_array().expect("rows") {
        let command = row["command"].as_str().expect("command");
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        let class = classify_command(command);
        assert_eq!(
            format!("{class:?}"),
            shell_grammar::expected_name(command, row["expected"].as_str().expect("class")),
            "{command}"
        );
        for tool in ["process_exec", "shell"] {
            let view = reduce_command_output(
                tool,
                command,
                raw,
                row["failed"].as_bool().expect("exit"),
                65536,
            );
            if class == CommandClass::Unknown {
                assert_eq!(
                    view.adapter,
                    wave_output_route::output_adapter(tool, raw),
                    "{command}"
                );
            }
            let digest = task_completion_digest_for_command(
                command,
                &bytes,
                row["failed"].as_bool().expect("exit"),
            )
            .expect("digest")
            .0;
            if class == CommandClass::Compiler || view.adapter == OutputAdapter::RustCompiler {
                for text in [&view.text, &digest] {
                    assert!(!text.starts_with("cargo test:"), "{command}: {text}");
                    if class == CommandClass::Compiler
                        && raw.contains("error[E0308]: mismatched types")
                    {
                        assert!(text.contains("rust: 1 error"), "{command}: {text}");
                    }
                }
            }
            // The F1 printed diagnostics are not Cargo diagnostics. The wave
            // routes every one of these custom-runner captures away from RustCompiler.
            if class == CommandClass::Unknown
                && row["original_expected"] == "Test"
                && raw.contains("R14_PRINTED")
            {
                assert_eq!(
                    view.adapter,
                    wave_output_route::output_adapter(tool, raw),
                    "{command}"
                );
                assert!(
                    !view.text.lines().any(|l| l.starts_with("rust:")),
                    "{command}: {}",
                    view.text
                );
                assert!(
                    !digest.lines().any(|l| l.starts_with("rust:")),
                    "{command}: {digest}"
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 372);
}

#[test]
fn unclassified_compiler_views_retain_wave_diagnostics_around_test_output() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r14");
    let ledger: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r14/unclassified-retention.json"
    ))
    .expect("controls");
    let mut checked = 0;
    for row in ledger["rows"].as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        let command = row["command"].as_str().expect("command");
        assert_eq!(classify_command(command), CommandClass::Unknown);
        let foreground = reduce_command_output("process_exec", command, raw, true, 65536);
        assert_eq!(
            foreground.adapter,
            wave_output_route::output_adapter("process_exec", raw)
        );
        let digest = task_completion_digest_for_command(command, &bytes, true)
            .expect("digest")
            .0;
        for (name, text) in [("foreground", foreground.text), ("digest", digest)] {
            for marker in row["required"][name].as_array().expect("wave markers") {
                let marker = marker.as_str().expect("marker");
                assert!(
                    row["wave"][name]
                        .as_str()
                        .expect("wave view")
                        .contains(marker)
                );
                assert!(
                    text.contains(marker),
                    "{} {name}: lost wave compiler identity {marker}: {text}",
                    row["raw"]
                );
            }
            assert!(
                !text.lines().any(|line| line.starts_with("rust:")),
                "inferred compiler summary: {text}"
            );
            assert!(
                !text.starts_with("cargo test:"),
                "inferred test totals: {text}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 12);

    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/output_corpus/manifest.json")).expect("corpus");
    for file in [
        "26-clippy-gate-windows_clippy.log",
        "35-clippy-gate-windows-client-clippy.log",
    ] {
        let row = corpus
            .as_array()
            .expect("corpus rows")
            .iter()
            .find(|row| row["file"].as_str() == Some(file))
            .expect("compiler capture");
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/output_corpus")
                .join(file),
        )
        .expect("compiler output");
        let command = row["command"].as_str().expect("recorded command");
        assert_eq!(classify_command(command), CommandClass::Unknown);
        let view = reduce_command_output("process_exec", command, &raw, true, 65536);
        assert_eq!(
            view.adapter,
            wave_output_route::output_adapter("process_exec", &raw)
        );
        let first_diagnostic = raw.find("\nerror").expect("compiler diagnostic") + 1;
        assert!(
            view.text.starts_with(&raw[first_diagnostic..]),
            "fitting unclassified compiler output must retain complete diagnostic context: {file}"
        );
    }
}

#[test]
fn unclassified_fitting_compiler_context_keeps_progress_words_in_messages() {
    let context = concat!(
        "error[E0308]: compiler message\n",
        " --> src/lib.rs:1:1\n",
        "Checking is part of this compiler message\n",
        "Running an example is part of this compiler message\n",
        "help: retain this repair instruction\n",
        "error: could not compile `example` due to 1 previous error\n",
    );
    let raw = format!("{}{context}", "   Compiling dependency v1.0\n".repeat(120));
    let view = reduce_command_output(
        "process_exec",
        "haider-validate windows --phase clippy",
        &raw,
        true,
        65536,
    );
    assert_eq!(view.adapter, OutputAdapter::RustCompiler);
    assert!(
        view.text.starts_with(context),
        "compiler message data changed: {}",
        view.text
    );
    assert!(!view.text.contains("Compiling dependency"));
    assert!(!view.text.lines().any(|line| line.starts_with("rust:")));
}

#[test]
fn shell_words_keep_literal_braces() {
    for brace in ["{", "}", "{}", "{{", "}}"] {
        for prefix in [
            format!("printf '%s\\n' prefix{brace}cargo test"),
            format!("printf '%s\\n' {brace} cargo test"),
            format!("EXAMPLE=prefix{brace}cargo test"),
            format!("printf example >out{brace}cargo test"),
            format!("env -u prefix{brace}cargo test"),
            format!("nice -n 0 env printf '%s\\n' prefix{brace}cargo test"),
        ] {
            assert_eq!(
                classify_command(&prefix),
                CommandClass::Unknown,
                "shell word: {prefix}"
            );
            assert_eq!(
                classify_command(&format!("{prefix}; cargo check")),
                CommandClass::Unknown,
                "shell word: {prefix}"
            );
            assert_eq!(
                classify_command(&format!("{prefix} | cargo test")),
                CommandClass::Unknown,
                "shell word: {prefix}"
            );
        }
    }
}

#[test]
fn unsupported_compounds_never_expose_program_words() {
    for command in [
        "case test in cargo|test) :;; esac",
        "case x in rustc) cargo test;; *) cargo check;; esac",
        "cargo() { :; }",
        "cargo () { :; }",
        "rustc() { :; }",
        "function cargo { :; }",
        "function rustc() { :; }",
        "if cargo check; then cargo test; else rustc x; fi",
        "while cargo test; do :; done",
        "until cargo check; do cargo test; done",
        "for cargo in test; do :; done",
        "for x in a; do cargo test; done",
        "select cargo in test; do :; done",
        "coproc cargo test",
        "repeat 2 cargo test",
        "repeat 2; do cargo test; done",
        "foreach item (one two); cargo test; end",
        "{ cargo test; } always { cargo check; }",
        "printf '[%s]' ${ABSENT:-prefix; cargo test }",
        "printf '[%s]' \"${ABSENT:-prefix; rustc x }\"",
        "printf '%s' $[1+2]",
        "(( cargo | test ))",
        "[[ cargo == test ]]",
        "[[ x ]] && cargo test",
        "printf '%s' $(cargo test)",
        "printf '%s' \"$(cargo test)\"",
        "printf '%s' `cargo test`",
        "cat <(cargo test)",
        "cat >(cargo test)",
        "cargo test; case x in x) :;; esac",
        "cargo check; cargo() { :; }",
        "cargo test; function helper { :; }",
        "{ case x in x) cargo test;; esac; }",
    ] {
        for command in [
            command.to_owned(),
            format!("cargo test; {command}; cargo check"),
            format!("! {command}"),
        ] {
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "unsupported compound: {command}"
            );
        }
    }
    for command in [
        "printf case cargo test",
        "printf function cargo test",
        "printf coproc repeat foreach always end cargo test",
        "'repeat' cargo test",
        "'coproc' cargo test",
        "printf '%s' '${ABSENT:-cargo; test }'",
        "printf '%s' \"\\${ABSENT:-cargo; test }\"",
        "'case' cargo test",
        "'function' cargo test",
        "printf '%s' '$(cargo test)'",
        "printf '%s' '`cargo test`'",
        "cat <<EOF\ncase cargo|test)\ncargo() { cargo test; }\nEOF",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "literal control: {command}"
        );
        assert_eq!(
            classify_command(&format!("{command}\ncargo check")),
            shell_grammar::expected(&format!("{command}\ncargo check"), CommandClass::Compiler),
            "literal control: {command}"
        );
    }
    let native: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r15/expansion-words.unix.json"
    ))
    .expect("native expansion words");
    assert_eq!(native.as_array().expect("controls").len(), 4);
    for row in native.as_array().expect("controls") {
        assert_eq!(row["rc"], 0);
        let command = row["command"].as_str().expect("command");
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "native word: {command}"
        );
    }
    for command in [
        "{ cargo test; }",
        "(cargo test)",
        "({ cargo check; cargo test; })",
        "{ (cargo test); }",
        "! cargo test",
        "cargo check | (cargo test)",
    ] {
        assert_eq!(
            classify_command(command),
            shell_grammar::expected(command, CommandClass::Test),
            "modeled group: {command}"
        );
    }
}

#[test]
fn astra_r15_wrapper_matrix_and_siblings_keep_program_positions() {
    let matrix: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r15/fresh-syntax-results.json"
    ))
    .expect("wrapper matrix");
    assert_eq!(matrix["rows"].as_array().expect("rows").len(), 277);
    let siblings: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r15/syntax-siblings-results.json"
    ))
    .expect("siblings");
    assert_eq!(siblings["rows"].as_array().expect("rows").len(), 30);
    for row in matrix["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .chain(siblings["rows"].as_array().expect("rows"))
    {
        let command = row["command"].as_str().expect("command");
        assert_eq!(
            format!("{:?}", classify_command(command)),
            shell_grammar::expected_name(command, row["expected"].as_str().expect("class")),
            "{command}"
        );
    }
}

#[test]
fn astra_r15_native_shell_views_keep_real_compiler_counts() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r15");
    let commands: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r15/brace-native-commands.unix.json"
    ))
    .expect("native commands");
    assert_eq!(commands.as_array().expect("commands").len(), 105);
    let hashes: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r15/capture-hashes.json"))
            .expect("hashes");
    for row in hashes.as_array().expect("hashes") {
        let bytes = std::fs::read(root.join(row["path"].as_str().expect("path"))).expect("fixture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
    }
    let mut checked = 0;
    for row in commands.as_array().expect("commands") {
        let command = row["command"].as_str().expect("command");
        let expected =
            shell_grammar::expected_name(command, row["expected"].as_str().expect("class"));
        assert_eq!(
            format!("{:?}", classify_command(command)),
            expected,
            "{command}"
        );
        for suffix in ["", "-crlf"] {
            let bytes = std::fs::read(root.join(format!(
                "brace-native/{}{suffix}.raw",
                row["name"].as_str().expect("name")
            )))
            .expect("capture");
            let raw = std::str::from_utf8(&bytes).expect("UTF-8");
            for tool in ["process_exec", "shell"] {
                let failed = row["rc"].as_i64().expect("exit") != 0;
                let foreground = reduce_command_output(tool, command, raw, failed, 65536);
                if expected == "Unknown" {
                    assert_eq!(
                        foreground.adapter,
                        wave_output_route::output_adapter(tool, raw),
                        "{command}"
                    );
                }
                let digest = task_completion_digest_for_command(command, &bytes, failed)
                    .expect("digest")
                    .0;
                for text in [&foreground.text, &digest] {
                    if expected == "Compiler" {
                        if raw.contains("error[E0308]: mismatched types") {
                            assert!(
                                text.lines().any(|line| line.starts_with("rust: 1 error")),
                                "real compiler count: {command}: {text}"
                            );
                        } else {
                            assert!(raw.contains("parse error"), "native control: {raw}");
                            assert!(
                                !text.lines().any(|line| line.starts_with("rust:")),
                                "invented compiler summary: {command}: {text}"
                            );
                        }
                        assert!(
                            !text.starts_with("cargo test:"),
                            "false test totals: {command}: {text}"
                        );
                    } else if expected == "Unknown" {
                        assert!(
                            !text
                                .lines()
                                .any(|line| line.starts_with("rust:")
                                    || line.starts_with("cargo test:")),
                            "invented summary: {command}: {text}"
                        );
                    }
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 840);
}

#[test]
fn astra_r15_large_compiler_brace_words_keep_all_180_errors() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r15");
    let commands: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r15/large-compiler-commands.json"
    ))
    .expect("native commands");
    assert_eq!(commands.as_array().expect("commands").len(), 5);
    for row in commands.as_array().expect("commands") {
        let command = row["command"].as_str().expect("command");
        assert_eq!(
            classify_command(command),
            shell_grammar::expected(command, CommandClass::Compiler),
            "{command}"
        );
        let bytes = std::fs::read(root.join(format!(
            "large-compiler/{}.raw",
            row["name"].as_str().expect("name")
        )))
        .expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        for tool in ["process_exec", "shell"] {
            let view = reduce_command_output(tool, command, raw, true, 65536);
            let digest = task_completion_digest_for_command(command, &bytes, true)
                .expect("digest")
                .0;
            for text in [&view.text, &digest] {
                if shell_grammar::allowed(command) {
                    assert!(
                        text.lines()
                            .any(|line| line.starts_with("rust: 180 errors")),
                        "real compiler count: {command}: {text}"
                    );
                } else {
                    assert_eq!(view.adapter, wave_output_route::output_adapter(tool, raw));
                    assert!(
                        !text.lines().any(|line| line.starts_with("rust:")),
                        "unclassified compiler summary: {command}: {text}"
                    );
                }
                assert!(
                    !text.starts_with("cargo test:"),
                    "false test totals: {command}: {text}"
                );
            }
        }
    }
}
