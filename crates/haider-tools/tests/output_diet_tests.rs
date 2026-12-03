#![allow(clippy::expect_used)]

#[path = "support/compact_view.rs"]
mod compact_view;

use base64::Engine as _;
use haider_protocol::context::ContextSavingsMeasurement;
use haider_tools::reduce_command_output;
use haider_tools::{
    OutputAdapter, PROCESS_INLINE_RETENTION_BYTES, ProcessOutputChunk,
    REDUCED_TOOL_OUTPUT_MAX_BYTES, elide_text_head_tail, estimated_text_tokens,
    provider_request_text_projection_bytes, redact_process_output, reduce_tool_output,
};

#[test]
fn rust_reducer_keeps_distinct_sites_with_identical_headlines() {
    let mut output = "   Checking dependency v0.1.0\n".repeat(120);
    output.push_str("error[E0308]: mismatched types\n  --> src/main.rs:3:17\n   |\n3  | let a: i32 = \"one\";\n   |        ---   ^^^^^ expected `i32`, found `&str`\n\n");
    output.push_str("error[E0308]: mismatched types\n  --> src/main.rs:9:17\n   |\n9  | let b: i32 = \"two\";\n   |        ---   ^^^^^ expected `i32`, found `&str`\nhelp: convert the value before assigning it\n");
    output.push_str("error: could not compile `fixture` due to 2 previous errors\n");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::RustCompiler);
    assert_eq!(
        reduced
            .text
            .matches("error[E0308]: mismatched types")
            .count(),
        2
    );
    for line in [
        "  --> src/main.rs:3:17",
        "  --> src/main.rs:9:17",
        "3  | let a: i32 = \"one\";",
        "9  | let b: i32 = \"two\";",
        "help: convert the value before assigning it",
    ] {
        assert!(
            reduced.text.lines().any(|shown| shown == line),
            "missing {line}"
        );
    }
    assert!(!reduced.text.contains("Checking dependency"));
}

#[test]
fn warning_only_shell_output_keeps_the_wave_route_and_groups_matching_causes() {
    let mut output = "   Checking dependency v0.1.0\n".repeat(120);
    let repeated = "warning: unused variable: `value`\n  --> src/lib.rs:2:9\n   |\n2  | let value = 1;\n   |     ^^^^^ help: if this is intentional, prefix it with an underscore\n";
    output.push_str(repeated);
    output.push_str(repeated);
    output.push_str("warning: unused variable: `value`\n  --> src/lib.rs:8:9\n   |\n8  | let value = 2;\n   |     ^^^^^ help: if this is intentional, prefix it with an underscore\n");
    output.push_str("warning: `fixture` generated 3 warnings\n");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &output,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Generic);
    assert!(
        reduced
            .text
            .contains("1 identical duplicate blocks removed")
    );
    assert_eq!(
        reduced
            .text
            .matches("warning: unused variable: `value`")
            .count(),
        1
    );
    assert!(reduced.text.contains("same cause: 3 diagnostics"));
    assert!(reduced.text.contains("src/lib.rs:2:9"));
    assert!(reduced.text.contains("src/lib.rs:8:9"));
    let decoded = compact_view::text(&reduced.text);
    assert!(decoded.contains("2  | let value = 1;"));
    assert!(decoded.contains("8  | let value = 2;"));
}

#[test]
fn rust_diagnostic_snippet_is_redacted_before_reduction() {
    let mut raw = "   Compiling dependency v0.1.0\n".repeat(120);
    raw.push_str("error[E0308]: mismatched types\n  --> src/main.rs:3:17\n   |\n3  | let token = \"sk-abcdefghijklmnopQRSTUV\";\n   |                 ^^^^^^^^^^^^^^^^^^^^^^^^^^^ expected `u32`, found `&str`\nerror: could not compile `fixture` due to 1 previous error\n");
    let chunks = raw
        .as_bytes()
        .chunks(haider_tools::PROCESS_OUTPUT_CHUNK_BYTES)
        .map(|chunk| ProcessOutputChunk {
            stream: haider_protocol::item::OutputStream::Stdout,
            chunk_b64: base64::engine::general_purpose::STANDARD.encode(chunk),
        })
        .collect::<Vec<_>>();
    let safe = redact_process_output(&chunks).expect("secret-redacted Rust capture");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &safe,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(!safe.contains("sk-abcdefghijklmnopQRSTUV"));
    assert!(!reduced.text.contains("sk-abcdefghijklmnopQRSTUV"));
    assert!(safe.contains("[REDACTED:"));
    assert!(reduced.text.contains("[REDACTED:"));
    assert!(reduced.text.contains("src/main.rs:3:17"));
}

fn marker(text: &str) -> serde_json::Value {
    let line = text
        .lines()
        .find(|line| line.contains("\"haider_elision_v1\""))
        .expect("machine-readable elision marker");
    serde_json::from_str(line).expect("marker JSON")
}

/// MUTATION CHECK: drop a reducer-selected semantic field or reintroduce ANSI,
/// progress, pass-line, avatar, boilerplate, or unbounded frame noise.
/// Expected failure: one of the kept-field or removed-field pins changes.
#[test]
fn output_type_adapters_keep_semantics_and_drop_deterministic_noise() {
    let rust = concat!(
        "\u{1b}[31merror[E0308]: mismatched types\u{1b}[0m\n",
        " --> src/lib.rs:7:9\n",
        "  |\n7 | value\n  | ^^^^^ expected u8\n",
        "note: run with RUST_BACKTRACE=1\n",
        "For more information about this error, try rustc --explain E0308.\n",
        "error: could not compile `fixture` (lib) due to 1 previous error\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        rust,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::RustCompiler);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(rust));
    assert_eq!(
        reduced.saved_tokens_estimate,
        reduced.before_tokens.saturating_sub(reduced.after_tokens)
    );
    assert_eq!(reduced.text, rust);
    assert!(reduced.savings.is_none());
    assert!(reduced.text.contains("error[E0308]"));
    assert!(reduced.text.contains("src/lib.rs:7:9"));
    assert!(reduced.text.contains("^^^^^"));
    assert!(
        reduced.text.contains("For more information"),
        "sub-retention-window diagnostics stay byte-complete after ANSI stripping"
    );

    let plain_rust = concat!(
        "error: expected one of `;` or `}`\n",
        " --> src/plain.rs:4:7\n",
        "  |\n4 | broken\n  |       ^ expected delimiter\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        plain_rust,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("error: expected one of"));
    assert!(reduced.text.contains("src/plain.rs:4:7"));
    assert!(reduced.text.contains("^ expected delimiter"));

    let tests = format!(
        "{}test broken ... FAILED\nfailures:\nthread 'broken' panicked at src/lib.rs:9: assertion failed\ntest result: FAILED. 300 passed; 1 failed\n",
        (0..300)
            .map(|index| format!("test passing_{index} ... ok\n"))
            .collect::<String>()
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &tests,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Test);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(&tests));
    assert!(reduced.after_tokens < reduced.before_tokens);
    assert!(reduced.text.contains("src/lib.rs:9"));
    assert!(reduced.text.contains("test result: FAILED"));
    assert!(!reduced.text.contains("test passing_0 ... ok"));
    assert!(reduced.text.contains(
        "failures:\nthread 'broken' panicked at src/lib.rs:9: assertion failed\ntest result: FAILED. 300 passed; 1 failed\n"
    ));

    let mut long_failure =
        String::from("failures:\nthread 'early' panicked at src/lib.rs:1: boom\n");
    for index in 0..40 {
        long_failure.push_str(&format!("cleanup line {index}\n"));
    }
    long_failure.push_str("test result: FAILED. 0 passed; 1 failed\n");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo test",
        &long_failure,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("panicked at src/lib.rs:1: boom"));
    assert!(reduced.text.contains("cleanup line 39"));
    assert!(reduced.text.contains("test result: FAILED"));

    let github = format!(
        r#"[{{"id":42,"number":7,"title":"Keep me","state":"OPEN","author":{{"login":"octo","avatar_url":"{}"}},"url":"https://example/7","createdAt":"{}","node_id":"drop"}}]"#,
        "drop".repeat(600),
        "drop".repeat(600)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &github,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::GithubJson);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(&github));
    assert!(reduced.after_tokens < reduced.before_tokens);
    assert!(
        reduced
            .text
            .contains("42\t7\tKeep me\tOPEN\tocto\thttps://example/7")
    );
    assert!(!reduced.text.contains("avatar"));
    assert!(!reduced.text.contains("createdAt"));

    let git = concat!(
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n",
        "@@ -1,4 +1,4 @@\n context-a\n context-b\n-old\n+new\n context-c\n context-d\n",
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        git,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Git);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(git));
    assert!(reduced.after_tokens <= reduced.before_tokens);
    assert!(reduced.text.contains("@@ -1,4 +1,4 @@"));
    assert!(reduced.text.contains("-old\n+new"));
    let log = format!(
        "commit abcdef\nAuthor: Example <example.invalid>\n{}\n    keep the subject\n",
        "Date: yesterday\n".repeat(200)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &log,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert!(reduced.text.contains("Author: Example"));
    assert!(reduced.text.contains("keep the subject"));
    assert!(!reduced.text.contains("Date:"));

    let packages = format!(
        "{}npm WARN src/index.js:4 deprecated call\nERROR build failed at build.gradle:8\n",
        "Downloading crate-a\nDownloading crate-b\n".repeat(100)
    );
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &packages,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::PackageManager);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(&packages));
    assert!(reduced.after_tokens < reduced.before_tokens);
    assert!(reduced.text.contains("src/index.js:4"));
    assert!(reduced.text.contains("build.gradle:8"));
    assert!(!reduced.text.contains("Downloading"));

    let mut stack = String::from("RuntimeError: boom\nCaused by: root\n");
    for index in 0..80 {
        stack.push_str(&format!("  at frame{index} (src/app.js:{index}:1)\n"));
    }
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &stack,
        true,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::StackTrace);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(&stack));
    assert!(reduced.after_tokens < reduced.before_tokens);
    assert!(reduced.text.contains("Caused by: root"));
    assert!(reduced.text.contains("src/app.js:3:1"));
    assert!(!reduced.text.contains("src/app.js:10:1"));
    assert!(reduced.text.contains("src/app.js:79:1"));

    let listing = (0..120)
        .map(|index| format!("src/file-{index:02}.rs"))
        .chain((0..40).map(|index| format!("node_modules/pkg-{index}/index.js")))
        .collect::<Vec<_>>()
        .join("\n");
    let reduced = reduce_command_output(
        "process_exec",
        "cargo check",
        &listing,
        false,
        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
    );
    assert_eq!(reduced.adapter, OutputAdapter::Directory);
    assert_eq!(reduced.before_tokens, estimated_text_tokens(&listing));
    assert!(reduced.after_tokens < reduced.before_tokens);
    assert!(reduced.text.contains(".rs: 120"));
    assert!(reduced.text.contains("node_modules/: 40 paths collapsed"));
    assert!(!reduced.text.contains("pkg-39"));
}

#[test]
fn fixture_token_estimates_cover_listing_grep_cargo_and_three_kib_read() {
    let listing = (0..100)
        .map(|index| format!("target/debug/deps/library-{index:03}.rlib"))
        .collect::<Vec<_>>()
        .join("\n");
    let grep = "src/lib.rs:9:needle\n".repeat(80);
    let cargo = concat!(
        "error[E0425]: cannot find value `missing` in this scope\n",
        " --> src/main.rs:3:5\n3 | missing();\n  | ^^^^^^^ not found\n",
        "For more information about this error, try rustc --explain E0425.\n",
        "error: could not compile `fixture` due to 1 previous error\n",
    );
    let file = "plain source line without adapter noise\n".repeat(80);
    let fixtures = [
        ("listing", listing, false),
        ("grep", grep, false),
        ("cargo", cargo.to_owned(), true),
        ("3kb-file", file, false),
    ];
    let mut total_before = 0usize;
    let mut total_after = 0usize;
    for (name, fixture, failed) in fixtures {
        let reduced = reduce_command_output(
            "process_exec",
            if name == "cargo" { "cargo check" } else { "" },
            &fixture,
            failed,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert_eq!(
            reduced.before_tokens,
            estimated_text_tokens(&fixture),
            "{name}"
        );
        assert_eq!(
            reduced.after_tokens,
            estimated_text_tokens(&reduced.text),
            "{name}"
        );
        assert_eq!(
            reduced.saved_tokens_estimate,
            reduced.before_tokens.saturating_sub(reduced.after_tokens),
            "{name}"
        );
        assert_eq!(
            reduced.measurement,
            ContextSavingsMeasurement::ProviderRequestBytesDivFourV1
        );
        if name == "cargo" {
            assert!(!reduced.text.lines().any(|line| line.starts_with("rust:")));
            assert!(reduced.text.ends_with(&fixture));
        } else {
            assert!(reduced.after_tokens <= reduced.before_tokens, "{name}");
        }
        eprintln!(
            "output-diet fixture={name} before_tokens_estimate={} after_tokens_estimate={} saved_tokens_estimate={}",
            reduced.before_tokens, reduced.after_tokens, reduced.saved_tokens_estimate
        );
        let expected = match name {
            "listing" => (900, 70),
            "grep" => (421, 421),
            "cargo" => (62, 62),
            "3kb-file" => (821, 72),
            _ => unreachable!("fixture names are closed"),
        };
        assert_eq!((reduced.before_tokens, reduced.after_tokens), expected);
        total_before = total_before.saturating_add(reduced.before_tokens);
        total_after = total_after.saturating_add(reduced.after_tokens);
    }
    let total_saved = total_before.saturating_sub(total_after);
    let saved_per_million_input_tokens = total_saved.saturating_mul(1_000_000) / total_before;
    assert_eq!(
        (total_before, total_after, total_saved),
        (2_204, 625, 1_579)
    );
    assert_eq!(saved_per_million_input_tokens, 716424);
    eprintln!(
        "output-diet cumulative measurement=provider_request_bytes_div_four_v1 before_tokens_estimate={total_before} after_tokens_estimate={total_after} saved_tokens_estimate={total_saved} saved_per_1m_input_tokens_estimate={saved_per_million_input_tokens}"
    );

    let unique = (0..2_000)
        .map(|index| format!("unique successful output line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let reduced = reduce_tool_output("process_exec", &unique, false);
    assert!(reduced.text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(reduced.text.contains("\"haider_elision_v1\""));
}

/// 972-ax-digest: the background-task completion digest is the reduced
/// inline view from the shared consumer, byte-capped to the notice budget
/// with the shared head/tail elision — deterministic, honest about the cap,
/// and empty input produces no digest at all.
#[test]
fn task_completion_digest_is_the_capped_inline_reduction() {
    use haider_protocol::task::TASK_TAIL_BYTES;
    use haider_tools::task_completion_digest;

    assert_eq!(task_completion_digest(b"", false), None);

    // Sub-cap reduced view: the digest IS the inline reduction, byte-exact.
    let output = "alpha\nbeta\n";
    let (digest, complete) =
        task_completion_digest(output.as_bytes(), false).expect("digest for non-empty output");
    assert_eq!(
        digest,
        reduce_tool_output("process_exec", output, false).text
    );
    assert_eq!(digest, output);
    assert!(complete, "the whole output is displayed");

    // A reduced view over the notice budget keeps a deterministic head/tail
    // window with the shared cap marker; two invocations agree bytewise.
    let large = (0..400)
        .map(|index| format!("unique-line-{index:04} with some distinct payload"))
        .collect::<Vec<_>>()
        .join("\n");
    let (first, first_complete) =
        task_completion_digest(large.as_bytes(), false).expect("digest for large output");
    let (second, _) =
        task_completion_digest(large.as_bytes(), false).expect("digest for large output");
    assert_eq!(first, second, "reapplication is byte-identical");
    assert!(!first_complete);
    assert!(first.len() <= TASK_TAIL_BYTES);
    assert_eq!(
        marker(&first)["haider_elision_v1"]["scope"],
        "process_output_byte_cap"
    );
    assert!(first.starts_with("unique-line-0000"), "head retained");
    assert!(first.ends_with("distinct payload"), "tail retained");
}

/// AX-1 F3 REGRESSION: a passing test log in a summary format the Test
/// reducer does not recognize (for example Python `unittest -v`) selects
/// nothing, which used to elide the whole output (retained head/tail of zero)
/// and force a paging round-trip even for sub-KiB results. The inline
/// retention floor keeps small output whole and larger output as a bounded,
/// deterministic head/tail window.
#[test]
fn empty_semantic_selection_keeps_a_bounded_inline_window() {
    let passing = |cases: usize| {
        format!(
            "{}Ran {cases} tests in 0.004s\n\nOK\n",
            (0..cases)
                .map(|index| format!("test_case_{index:03} (suite.OrderingTests) ... ok\n"))
                .collect::<String>()
        )
    };

    let small = passing(12);
    assert!(small.len() <= PROCESS_INLINE_RETENTION_BYTES);
    let reduced = reduce_tool_output("process_exec", &small, false);
    assert_eq!(reduced.adapter, OutputAdapter::Test);
    assert_eq!(
        reduced.text, small,
        "sub-window passing output stays whole inline"
    );
    assert!(reduced.savings.is_none());

    let large = passing(400);
    assert!(large.len() > PROCESS_INLINE_RETENTION_BYTES);
    let first = reduce_tool_output("process_exec", &large, false);
    let second = reduce_tool_output("process_exec", &large, false);
    assert_eq!(first.text, second.text, "window must be deterministic");
    assert_eq!(first.text, large, "fitting test output stays whole");
    assert!(first.savings.is_none());

    let first = haider_tools::reduce_tool_output_with_budget("process_exec", &large, false, 4096);
    let second = haider_tools::reduce_tool_output_with_budget("process_exec", &large, false, 4096);
    assert_eq!(first.text, second.text, "bounded output is deterministic");
    assert!(haider_tools::provider_request_text_projection_bytes(&first.text) <= 4096);
    let body = first
        .text
        .split_once("```text\n")
        .expect("verbatim test output")
        .1
        .split_once("\n```")
        .expect("complete fence")
        .0;
    assert!(body.starts_with("test_case_000"));
    let omitted: usize = first
        .text
        .lines()
        .find(|line| line.contains("more Cargo output lines omitted"))
        .expect("omitted lines")
        .split_whitespace()
        .next()
        .expect("count")
        .parse()
        .expect("number");
    assert_eq!(body.lines().count() + omitted, large.lines().count());
    assert!(
        body.lines()
            .all(|line| large.lines().any(|raw| raw == line))
    );
    assert!(first.text.contains("task_output"));
}

#[test]
fn short_repeated_output_stays_byte_complete() {
    let output = "full fidelity row\n".repeat(16);
    assert!(output.len() <= PROCESS_INLINE_RETENTION_BYTES);
    let reduced = reduce_tool_output("process_exec", &output, false);
    assert_eq!(reduced.text, output);
    assert!(reduced.savings.is_none());
}

#[test]
fn head_tail_elision_is_deterministic_utf8_safe_and_tail_weighted() {
    let input = format!(
        "command: cargo test\r\n{}\r\nFINAL FAILURE: assertion at src/lib.rs:999\r\n",
        "é boilerplate\r\n".repeat(2_000)
    );
    let first = elide_text_head_tail(&input, 4_096, "fixture").expect("oversized fixture");
    let second = elide_text_head_tail(&input, 4_096, "fixture").expect("same oversized fixture");
    assert_eq!(first, second, "same input must replay byte-identically");
    assert!(first.text.len() <= 4_096);
    assert_eq!(
        first.savings.output_bytes,
        u64::try_from(provider_request_text_projection_bytes(&first.text)).expect("fixture length")
    );
    assert_eq!(
        first.savings.estimated_tokens_after,
        u64::try_from(estimated_text_tokens(&first.text)).expect("fixture estimate")
    );
    assert!(first.text.starts_with("command: cargo test\r\n"));
    assert!(
        first
            .text
            .ends_with("FINAL FAILURE: assertion at src/lib.rs:999\r\n")
    );
    let payload = marker(&first.text);
    let elision = &payload["haider_elision_v1"];
    assert_eq!(elision["scope"], "fixture");
    assert_eq!(elision["omitted_bytes_exact"], true);
    assert!(
        elision["retained_tail_bytes"].as_u64().expect("tail")
            > elision["retained_head_bytes"].as_u64().expect("head")
    );
    assert!(elision.get("tokens_before_estimate").is_none());
    assert!(elision.get("token_estimation_method").is_none());
}

#[test]
fn orchestration_sized_plain_output_survives_and_larger_streams_disclose_exact_bytes() {
    let text = (0..500)
        .map(|i| format!("handoff row {i}: ordinary orchestration evidence\n"))
        .collect::<String>();
    assert!(text.len() > 8 * 1024);
    assert!(text.len() < REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert_eq!(reduce_tool_output("process_exec", &text, false).text, text);
    let text = (0..5000)
        .map(|i| format!("handoff row {i}: ordinary orchestration evidence\n"))
        .collect::<String>();
    let reduced = reduce_tool_output("process_exec", &text, false);
    assert!(reduced.text.len() <= REDUCED_TOOL_OUTPUT_MAX_BYTES);
    assert!(reduced.text.starts_with("handoff row 0:"));
    assert!(
        reduced
            .text
            .ends_with("handoff row 4999: ordinary orchestration evidence\n")
    );
    let marker: serde_json::Value = reduced
        .text
        .lines()
        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .expect("elision marker");
    let marker = &marker["haider_elision_v1"];
    assert_eq!(marker["omitted_bytes_exact"], true);
    assert_eq!(
        marker["omitted_bytes"].as_u64().expect("omitted")
            + marker["retained_head_bytes"].as_u64().expect("head")
            + marker["retained_tail_bytes"].as_u64().expect("tail"),
        text.len() as u64
    );
}

#[test]
fn default_capture_paging_uses_half_the_request_tranche() {
    let budget = haider_protocol::request_budget::RequestBudgetV1::default();
    let capture = haider_tools::ProcessBounds::default().max_output_bytes;
    let pages = capture.div_ceil(haider_tools::ORCHESTRATION_PREVIEW_MAX_BYTES);
    assert_eq!(pages * 2, budget.tranche);
    assert_eq!(pages * 4, budget.hard_cap);
}
