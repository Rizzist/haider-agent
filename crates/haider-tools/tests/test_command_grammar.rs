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
fn astra_r16_captures_are_byte_preserved() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r16");
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r16/capture-hashes.json"))
            .expect("hashes");
    assert_eq!(rows.as_array().expect("rows").len(), 420);
    for row in rows.as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["path"].as_str().expect("path"))).expect("fixture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
    }
}

#[test]
fn astra_r16_native_commands_follow_the_allowed_grammar_in_every_view() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r16");
    let mut commands = 0;
    let mut views = 0;
    for (json, directory, count) in [
        (
            include_str!("fixtures/subset_r16/fresh-shell-commands.unix.json"),
            "fresh-shell",
            183,
        ),
        (
            include_str!("fixtures/subset_r16/fresh-shell-extra-commands.unix.json"),
            "fresh-shell-extra",
            21,
        ),
        (
            include_str!("fixtures/subset_r16/large-syntax-commands.unix.json"),
            "large-syntax",
            5,
        ),
    ] {
        let rows: serde_json::Value = serde_json::from_str(json).expect("commands");
        assert_eq!(rows.as_array().expect("rows").len(), count);
        for row in rows.as_array().expect("rows") {
            let command = row["command"].as_str().expect("command");
            let class = classify_command(command);
            let allowed = shell_grammar::allowed(command);
            if !allowed {
                assert_eq!(class, CommandClass::Unknown, "{command}");
            } else {
                assert_eq!(
                    format!("{class:?}"),
                    row["expected"].as_str().expect("expected"),
                    "{command}"
                );
            }
            let original = std::fs::read(root.join(format!(
                "{directory}/{}.unix.raw",
                row["name"].as_str().expect("name")
            )))
            .expect("capture");
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(&original)),
                row["sha256"].as_str().expect("hash")
            );
            let raw = std::str::from_utf8(&original).expect("UTF-8");
            for raw in [
                raw.to_owned(),
                raw.replace("\r\n", "\n").replace('\n', "\r\n"),
            ] {
                for tool in ["process_exec", "shell"] {
                    let failed = row["rc"].as_i64().expect("exit") != 0;
                    let view = reduce_command_output(tool, command, &raw, failed, 65536);
                    if class == CommandClass::Unknown {
                        assert_eq!(
                            view.adapter,
                            wave_output_route::output_adapter(tool, &raw),
                            "{command}"
                        );
                    }
                    let digest =
                        task_completion_digest_for_command(command, raw.as_bytes(), failed)
                            .expect("digest")
                            .0;
                    for text in [&view.text, &digest] {
                        if row["real_error"] == true || directory == "large-syntax" {
                            assert!(
                                !text.starts_with("cargo test:"),
                                "false passing-test total: {command}: {text}"
                            );
                        }
                        if row["printed_errors"].as_u64().is_some_and(|n| n > 0) {
                            assert!(
                                !text.lines().any(|line| line.starts_with("rust:")),
                                "invented compiler summary: {command}: {text}"
                            );
                        }
                        if class == CommandClass::Compiler && directory == "large-syntax" {
                            assert!(
                                text.starts_with("rust: 180 errors"),
                                "lost count: {command}: {text}"
                            );
                        }
                        if class == CommandClass::Compiler && row["real_error"] == true {
                            assert!(
                                text.starts_with("rust: 1 error"),
                                "lost count: {command}: {text}"
                            );
                        }
                        views += 1;
                    }
                }
            }
            commands += 1;
        }
    }
    assert_eq!((commands, views), (209, 1672));
    println!("r16: {commands} commands, {views} views, 0 false totals, 0 invented summaries");
}

#[test]
fn astra_r16_shell_matrix_is_readjudicated_under_the_allowed_grammar() {
    let matrix: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r16/shell-matrix-results.unix.json"
    ))
    .expect("matrix");
    let rows = matrix["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 114);
    for row in rows {
        let command = row["command"].as_str().expect("command");
        let actual = classify_command(command);
        if shell_grammar::allowed(command) {
            assert!(
                row["acceptable"]
                    .as_array()
                    .expect("classes")
                    .iter()
                    .any(|v| v == &format!("{actual:?}")),
                "{command}: {actual:?}"
            );
        } else {
            assert_eq!(actual, CommandClass::Unknown, "{command}");
            let raw = "error[E0308]: real error\n --> src/lib.rs:1:1\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n";
            assert_eq!(
                reduce_command_output("shell", command, raw, true, 65536).adapter,
                OutputAdapter::RustCompiler
            );
        }
    }
}
