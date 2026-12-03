// Link this small batch driver against either reducer; one JSON request per line.
use haider_tools::{
    TestRunRenderContext, reduce_tool_output, render_test_run_output, summarize_test_output,
    task_completion_digest,
};
use std::io::{self, BufRead, Write};
fn main() {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in io::stdin().lock().lines() {
        let raw: String = serde_json::from_str(&line.unwrap()).unwrap();
        let summary = summarize_test_output(&raw);
        let public = render_test_run_output(
            &summary,
            &raw,
            &TestRunRenderContext {
                call_id: "ordinary-libtest",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        );
        let response = serde_json::json!({"summary":summary, "foreground":reduce_tool_output("process_exec", &raw, true).text,
            "digest":task_completion_digest(raw.as_bytes(), true).unwrap().0, "test-run":public});
        writeln!(out, "{response}").unwrap();
        out.flush().unwrap();
    }
}
