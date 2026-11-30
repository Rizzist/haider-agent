#![allow(dead_code, clippy::expect_used)]
use haider_tools::{
    OutputAdapter, provider_request_text_projection_bytes, reduce_command_output,
    task_completion_digest_for_command,
};
#[path = "wave_output_route.rs"]
mod wave_output_route;

#[derive(Default)]
struct References {
    text: std::collections::HashMap<(String, bool, &'static str), String>,
    bytes: usize,
}
fn reference(raw: &str, failed: bool, tool: &'static str) -> String {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<References>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(References::default()));
    let mut cache = CACHE.lock().expect("reference cache");
    let key = (raw.to_owned(), failed, tool);
    if let Some(text) = cache.text.get(&key) {
        return text.clone();
    }
    let text = if tool == "digest" {
        task_completion_digest_for_command("", raw.as_bytes(), failed)
            .expect("reference digest")
            .0
    } else {
        reduce_command_output(tool, "", raw, failed, 65536).text
    };
    let bytes = raw.len() + text.len();
    if bytes <= 16 * 1024 * 1024 {
        if cache.bytes + bytes > 16 * 1024 * 1024 {
            cache.text.clear();
            cache.bytes = 0;
        }
        cache.bytes += bytes;
        cache.text.insert(key, text.clone());
    }
    text
}

pub fn capture(command: &str, raw: &str, failed: bool) -> usize {
    let mut views = 0;
    let lf = raw.replace("\r\n", "\n");
    for raw in [lf.clone(), lf.replace('\n', "\r\n")] {
        // Completion digests do not depend on the tool. Compute the command
        // and neutral reference once, then reuse them for both tool assertions.
        let digest = task_completion_digest_for_command(command, raw.as_bytes(), failed)
            .expect("digest")
            .0;
        let reference_digest = reference(&raw, failed, "digest");
        assert_eq!(digest, reference_digest);
        for tool in ["process_exec", "shell"] {
            let view = reduce_command_output(tool, command, &raw, failed, 65536);
            assert_eq!(
                view.adapter,
                wave_output_route::output_adapter(tool, &raw),
                "{command}"
            );
            let reference = reference(&raw, failed, tool);
            assert_eq!(
                view.text, reference,
                "command text changed presentation: {command}"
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
