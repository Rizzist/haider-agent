#![allow(dead_code, clippy::expect_used)]
use haider_tools::{
    OutputAdapter, provider_request_text_projection_bytes, reduce_command_output,
    task_completion_digest_for_command,
};
#[path = "wave_output_route.rs"]
mod wave_output_route;

pub fn capture(command: &str, raw: &str, failed: bool) -> usize {
    let mut views = 0;
    for raw in [
        raw.replace("\r\n", "\n"),
        raw.replace("\r\n", "\n").replace('\n', "\r\n"),
    ] {
        for tool in ["process_exec", "shell"] {
            let view = reduce_command_output(tool, command, &raw, failed, 65536);
            assert_eq!(
                view.adapter,
                wave_output_route::output_adapter(tool, &raw),
                "{command}"
            );
            let reference = reduce_command_output(tool, "", &raw, failed, 65536);
            assert_eq!(
                view.text, reference.text,
                "command text changed presentation: {command}"
            );
            let digest = task_completion_digest_for_command(command, raw.as_bytes(), failed)
                .expect("digest")
                .0;
            assert_eq!(
                digest,
                task_completion_digest_for_command("", raw.as_bytes(), failed)
                    .expect("reference digest")
                    .0
            );
            for (text, cap) in [(&view.text, 65536), (&digest, 4096)] {
                assert!(
                    provider_request_text_projection_bytes(text) <= cap,
                    "output cap: {command}"
                );
                assert!(
                    !text.lines().any(|line| line.starts_with("rust:")),
                    "invented compiler summary: {command}: {text}"
                );
                if view.adapter != OutputAdapter::Test {
                    assert!(
                        !text.starts_with("cargo test:"),
                        "false passing-test total: {command}: {text}"
                    );
                }
                views += 1;
            }
        }
    }
    views
}

pub fn command(command: &str) {
    for raw in [
        "ordinary output\n",
        "running 1 test\ntest owner ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n",
        "error[E0308]: actual\n --> actual.rs:1:1\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n",
        "running 1 test\nerror[E0308]: example\n --> printed.rs:2:3\n",
        "diff --git a/a b/a\n+added\n",
        "npm warn dependency\n",
        "Caused by: failure\n",
        "{\"node_id\":1,\"title\":\"example\",\"url\":\"local\"}\n",
    ] {
        for failed in [false, true] {
            capture(command, raw, failed);
        }
    }
}
