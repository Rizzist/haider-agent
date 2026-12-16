#![allow(clippy::expect_used)]
use crate::subset_wave;
struct Capture {
    row: serde_json::Value,
    raw: String,
}
static CAPTURES: std::sync::LazyLock<Vec<Capture>> = std::sync::LazyLock::new(|| {
    let manifest: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/subset_wave_captures/manifest.json"
    ))
    .expect("manifest");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    manifest["captures"]
        .as_array()
        .expect("captures")
        .iter()
        .map(|row| {
            let data =
                std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(&data)),
                row["sha256"].as_str().expect("hash")
            );
            Capture {
                row: row.clone(),
                raw: String::from_utf8(data).expect("UTF-8 capture"),
            }
        })
        .collect()
});
// Keep the smallest and largest LF/CRLF capture from each source family.
// The exhaustive proof visits every byte-preserved capture in the manifest.
fn captures(exhaustive: bool) -> Vec<&'static Capture> {
    if exhaustive {
        return CAPTURES.iter().collect();
    }
    let mut families = std::collections::BTreeMap::<_, (usize, usize)>::new();
    for (index, capture) in CAPTURES.iter().enumerate() {
        let key = (
            std::path::Path::new(capture.row["source"].as_str().expect("source"))
                .parent()
                .expect("source family"),
            capture.raw.contains("\r\n"),
        );
        let (small, large) = families.entry(key).or_insert((index, index));
        if capture.raw.len() < CAPTURES[*small].raw.len() {
            *small = index;
        }
        if capture.raw.len() > CAPTURES[*large].raw.len() {
            *large = index;
        }
    }
    let selected: std::collections::BTreeSet<_> = families
        .values()
        .flat_map(|&(small, large)| [small, large])
        .collect();
    selected.into_iter().map(|index| &CAPTURES[index]).collect()
}

#[test]
fn every_lane_and_astra_capture_has_wave_identical_attribution() {
    attribution_proof(false);
}
#[test]
#[ignore = "heavy: attribution over every committed capture"]
fn every_lane_and_astra_capture_has_wave_identical_attribution_heavy() {
    attribution_proof(true);
}
fn attribution_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();
    let rows = captures(exhaustive);
    for capture in &rows {
        subset_wave::assert_wave(&capture.raw);
    }
    assert!(!rows.is_empty());
    if exhaustive {
        assert!(rows.len() >= 1000);
    }
    println!("wave attribution: {} captures, 0 differences", rows.len());
}
use sha2::Digest as _;

#[test]
fn astra_r12_test_output_retains_wave_compiler_text() {
    astra_r12_test_output_retains_wave_compiler_text_proof(false);
}
#[test]
#[ignore = "heavy: every native corpus capture through every view"]
fn astra_r12_test_output_retains_wave_compiler_text_heavy() {
    astra_r12_test_output_retains_wave_compiler_text_proof(true);
}
fn astra_r12_test_output_retains_wave_compiler_text_proof(exhaustive: bool) {
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/subset_r12/retention.json"))
            .expect("retention ledger");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r12");
    let all = rows.as_array().expect("rows");
    let mut selected: Vec<_> = all
        .iter()
        .filter(|row| {
            row["raw"]
                .as_str()
                .expect("path")
                .starts_with("header-class/")
                && (exhaustive || row["raw"].as_str().expect("path").contains("-small-"))
        })
        .cloned()
        .collect();
    let other = all
        .iter()
        .filter(|row| {
            !row["raw"]
                .as_str()
                .expect("path")
                .starts_with("header-class/")
        })
        .cloned()
        .collect();
    selected.extend(subset_wave::sample_rows(other, &root, exhaustive));
    let expected: usize = selected
        .iter()
        .map(|row| {
            ["foreground", "digest", "test-run"]
                .iter()
                .filter(|view| row["required"][**view].is_array())
                .count()
        })
        .sum();
    let mut checked = 0;
    for row in selected {
        let command = row["command"].as_str().expect("command");
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("raw");
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        let summary = subset_wave::assert_wave(raw);
        let foreground = haider_tools::reduce_command_output(
            row["tool"].as_str().expect("tool"),
            command,
            raw,
            true,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert_eq!(
            foreground.adapter,
            if row["tool"].as_str() == Some("test_run") {
                haider_tools::OutputAdapter::Test
            } else {
                subset_wave::wave_output_route::output_adapter(
                    row["tool"].as_str().expect("tool"),
                    raw,
                )
            },
            "{}: wave output route",
            row["raw"]
        );
        let views = [
            ("foreground", foreground.text),
            (
                "digest",
                haider_tools::task_completion_digest_for_command(command, &bytes, true)
                    .expect("digest")
                    .0,
            ),
            (
                "test-run",
                haider_tools::render_test_run_output(
                    &summary,
                    raw,
                    &haider_tools::TestRunRenderContext {
                        call_id: "r12",
                        exit_code: Some(9),
                        output_bytes: bytes.len() as u64,
                        source_unavailable_bytes_at_least: 0,
                        capture_retained: true,
                        limit_reached: None,
                    },
                ),
            ),
        ];
        for (name, view) in views {
            let Some(required) = row["required"][name].as_array() else {
                continue;
            };
            if name == "test-run"
                || (name == "foreground" && row["tool"].as_str() == Some("test_run"))
            {
                assert!(
                    !view.lines().any(|line| line.starts_with("rust:")),
                    "{} {name}: {view}",
                    row["raw"]
                );
            } else {
                subset_wave::assert_shell_grouping(
                    raw,
                    &view,
                    &summary,
                    row["raw"].as_str().expect("path"),
                );
            }
            // A fitting typed test capture or wave test route stays verbatim.
            // The marker ledger also checks capped compiler-only views.
            if (name == "test-run"
                || haider_tools::reduce_tool_output(row["tool"].as_str().expect("tool"), raw, true)
                    .adapter
                    == haider_tools::OutputAdapter::Test)
                && summary.counts.is_none()
                && summary.failures.is_empty()
                && haider_tools::provider_request_text_projection_bytes(raw) + 512
                    <= if name == "foreground" {
                        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
                    } else if name == "test-run" {
                        haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES
                    } else {
                        0
                    }
            {
                for line in raw.lines().filter(|line| !line.is_empty()) {
                    assert!(
                        view.contains(line),
                        "{} {name}: fitting test output lost {line}: {view}",
                        row["raw"]
                    );
                }
            }
            for marker in required {
                let marker = marker.as_str().expect("marker");
                assert!(
                    view.contains(marker),
                    "{} {name}: lost wave text {marker}: {view}",
                    row["raw"]
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, expected);
    assert!(checked > 0);
    if exhaustive {
        assert_eq!(checked, 700);
    }
}

#[test]
fn every_shell_view_keeps_wave_attribution_and_bounded_grouping() {
    command_view_proof(false);
}
#[test]
#[ignore = "heavy: every committed capture through every presentation"]
fn every_shell_view_keeps_wave_attribution_and_bounded_grouping_heavy() {
    command_view_proof(true);
}
fn command_view_proof(exhaustive: bool) {
    let rows = captures(exhaustive);
    let mut checked = 0;
    for capture in &rows {
        checked += subset_wave::assert_test_command_regions(
            capture.row["command"].as_str().expect("command"),
            &capture.raw,
            capture.row["source"].as_str().expect("source"),
        );
    }
    assert_eq!(checked, rows.len() * 3, "unchecked manifest views");
    if exhaustive {
        assert!(checked >= 6801);
    }
    println!("test output: {checked}/{} views checked", rows.len() * 3);
}

#[test]
fn printed_summary_in_a_truncated_report_does_not_start_compiler_output() {
    for delimiter in [
        "test result: ok. 1 passed; 0 failed; 0 ignored;",
        "test result: incomplete",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n     Running printed\nrunning 1 test",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n   Doc-tests printed",
        "failures:",
    ] {
        for diagnostic in [
            "error[E0999]: printed",
            "error: printed",
            "warning: printed",
            "error: aborting due to 7 previous errors",
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = format!("running 1 test\ntest actual ... FAILED\nfailures:\n---- actual stdout ----\n{}\n{delimiter}\n{diagnostic}\n  --> printed.rs:99:1\n", "ordinary progress\n".repeat(600)).replace('\n', newline);
                for view in [
                    haider_tools::reduce_command_output(
                        "process_exec",
                        "cargo test",
                        &raw,
                        true,
                        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
                    )
                    .text,
                    haider_tools::task_completion_digest_for_command(
                        "cargo test",
                        raw.as_bytes(),
                        true,
                    )
                    .expect("digest")
                    .0,
                    subset_wave::public_view(&raw, &haider_tools::summarize_test_output(&raw)),
                ] {
                    assert!(
                        !view.lines().any(|l| l.starts_with("rust:")),
                        "printed compiler summary: {view}"
                    );
                }
            }
        }
    }

    // Truncated passing and rustdoc-setup output still belongs to a test
    // command even before the wave has an aggregate summary to attribute.
    for start in [
        "running 1 test\ntest passing ... ok",
        "   Doc-tests fixture",
    ] {
        let raw = format!(
            "{start}\n{}error[E0999]: printed or rustdoc setup error\n --> printed.rs:99:1\n",
            "ordinary progress\n".repeat(600)
        );
        for text in [
            haider_tools::reduce_command_output(
                "process_exec",
                "cargo test",
                &raw,
                false,
                haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
            )
            .text,
            haider_tools::task_completion_digest_for_command("cargo test", raw.as_bytes(), false)
                .expect("digest")
                .0,
            subset_wave::public_view(&raw, &haider_tools::summarize_test_output(&raw)),
        ] {
            assert!(
                !text.lines().any(|line| line.starts_with("rust:")),
                "truncated test view parsed compiler output: {text}"
            );
            assert!(text.contains("error[E0999]: printed or rustdoc setup error"));
            assert!(text.contains("--> printed.rs:99:1"));
        }
    }
}

#[test]
fn mixed_test_commands_retain_verbatim_cargo_lines_in_every_view() {
    for newline in ["\n", "\r\n"] {
        for position in 0..3 {
            let test = "running 1 test\ntest actual ... FAILED\nfailures:\n---- actual stdout ----\nthread 'actual' panicked at actual.rs:1:1:\nrepair actual\nfailures:\n    actual\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n";
            let compiler = "error: test failed, to rerun pass `--lib`\n       CARGO_CONTINUATION\n --> cargo.rs:7:8\n";
            let noisy_compiler = format!("{}{compiler}", "ordinary Cargo chatter\n".repeat(600));
            let parts = match position {
                0 => [noisy_compiler.as_str(), test, ""],
                1 => [test, noisy_compiler.as_str(), test],
                _ => [test, noisy_compiler.as_str(), ""],
            };
            let raw = format!("{}{}", parts.concat(), "ordinary progress\n".repeat(200))
                .replace('\n', newline);
            let summary = haider_tools::summarize_test_output(&raw);
            for text in [
                haider_tools::reduce_command_output(
                    "process_exec",
                    "cargo test",
                    &raw,
                    true,
                    haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
                )
                .text,
                haider_tools::task_completion_digest_for_command(
                    "cargo test",
                    raw.as_bytes(),
                    true,
                )
                .expect("digest")
                .0,
                subset_wave::public_view(&raw, &summary),
            ] {
                for line in compiler.lines() {
                    assert!(
                        text.contains(line),
                        "lost verbatim Cargo line {line}: {text}"
                    );
                }
                assert!(
                    !text.lines().any(|line| line.starts_with("rust:")),
                    "parsed compiler count in test view: {text}"
                );
            }
        }
    }
}

#[test]
fn multiline_compiler_control_messages_keep_spans_without_false_totals() {
    for message in [
        "test failed, to rerun pass `--lib`",
        "doctest failed, to rerun pass `--doc`",
        "2 targets failed:",
        "could not compile `fixture` due to 7 previous errors",
        "aborting due to 7 previous errors",
    ] {
        for continuation in [
            "       SECOND_LINE\n",
            "       SECOND_LINE\n       THIRD_LINE\n",
            "\n       SECOND_LINE\n",
            "       Doc-tests printed\n       SECOND_LINE\n",
            "       Running printed\n       SECOND_LINE\n",
            "       Compiling printed\n       SECOND_LINE\n",
            "       error: could not compile `printed` due to 7 previous errors\n       SECOND_LINE\n",
            "       error[E0999]: printed code\n       SECOND_LINE\n",
            "       warning: printed warning\n       SECOND_LINE\n",
            "       error: 2 targets failed:\n       SECOND_LINE\n",
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = format!("{}\nerror: {message}\n{continuation} --> multiline.rs:7:8\n  |\n7 | compile_error!(...)\n  | ^^^^^^^^^^^^^^^^^^^\n\nerror: could not compile `fixture` due to 1 previous error\n", "   Compiling fixture\n".repeat(250)).replace('\n', newline);
                for text in [
                    haider_tools::reduce_command_output(
                        "process_exec",
                        "cargo check",
                        &raw,
                        true,
                        haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
                    )
                    .text,
                    haider_tools::task_completion_digest_for_command(
                        "cargo check",
                        raw.as_bytes(),
                        true,
                    )
                    .expect("digest")
                    .0,
                ] {
                    assert!(
                        text.contains("--> multiline.rs:7:8"),
                        "lost multiline span: {text}"
                    );
                    assert!(text.contains("SECOND_LINE"), "lost continuation: {text}");
                    assert!(
                        !text.lines().any(|line| line.starts_with("rust:")),
                        "invented compiler summary: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn verbatim_cargo_omissions_count_every_source_line_and_offer_paging() {
    for failed in [false, true] {
        let mut raw = if failed {
            String::from(
                "running 1 test\ntest actual ... FAILED\nfailures:\n---- actual stdout ----\nthread 'actual' panicked at actual.rs:1:1:\nrepair actual\nfailures:\n    actual\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            )
        } else {
            String::from(
                "running 1 test\ntest actual ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n",
            )
        };
        for n in 0..2000 {
            raw.push_str(&format!(
                "CARGO_ROW_{n:04}: {}\n",
                "ordinary Cargo output ".repeat(8)
            ));
        }
        let summary = haider_tools::summarize_test_output(&raw);
        let public = haider_tools::render_test_run_output(
            &summary,
            &raw,
            &haider_tools::TestRunRenderContext {
                call_id: "verbatim-cargo",
                exit_code: Some(if failed { 101 } else { 0 }),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        );
        for (text, cap) in [
            (
                haider_tools::reduce_command_output(
                    "process_exec",
                    "cargo test",
                    &raw,
                    failed,
                    haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
                )
                .text,
                65_536,
            ),
            (
                haider_tools::task_completion_digest_for_command(
                    "cargo test",
                    raw.as_bytes(),
                    failed,
                )
                .expect("digest")
                .0,
                4096,
            ),
            (public, 12_288),
            (
                haider_tools::reduce_command_output(
                    "process_exec",
                    "cargo test",
                    &raw,
                    failed,
                    512,
                )
                .text,
                512,
            ),
        ] {
            if let Some((_, context)) = text.split_once("Cargo output (verbatim):\n```text\n") {
                let (body, _) = context
                    .split_once("\n```")
                    .expect("closed verbatim context");
                assert!(
                    haider_tools::provider_request_text_projection_bytes(body) <= 8192,
                    "verbatim Cargo context exceeded 8 KiB"
                );
            }
            let shown = text
                .lines()
                .filter(|line| line.starts_with("CARGO_ROW_"))
                .count();
            let omitted: usize = text
                .lines()
                .filter_map(|line| {
                    line.split_once(" more Cargo output lines omitted;")
                        .or_else(|| line.split_once(" Cargo lines omitted;"))
                })
                .map(|(count, _)| count.parse::<usize>().expect("omitted count"))
                .sum();
            assert_eq!(
                shown + omitted,
                2000,
                "inexact verbatim Cargo accounting: {text}"
            );
            assert!(omitted > 0 && text.contains("task_output"));
            assert!(haider_tools::provider_request_text_projection_bytes(&text) <= cap);
        }
    }
}

#[test]
fn unfinished_test_output_retains_printed_text_without_compiler_summaries() {
    for start in [
        "running 0 tests",
        "running 1 test",
        "running 12 tests",
        "   Doc-tests fixture",
        "     Running unittests src/lib.rs (target/debug/deps/fixture)",
        "     Running tests/integration.rs (target/debug/deps/fixture)",
        "Starting 12 tests across 2 binaries",
    ] {
        for diagnostic in [
            "error[E0999]: PRINTED_EXAMPLE\n --> printed.rs:99:1",
            "error: PRINTED_EXAMPLE\n --> printed.rs:99:1",
            "warning: PRINTED_EXAMPLE\n --> printed.rs:99:1",
            "error: aborting due to 7 previous errors",
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = format!("{start}\n{diagnostic}\n").replace('\n', newline);
                // There is deliberately no completed status or summary.
                assert!(subset_wave::assert_wave(&raw).counts.is_none());
                assert_eq!(subset_wave::assert_compiler_regions(&raw, "unfinished"), 3);
                for failed in [false, true] {
                    for view in [
                        haider_tools::reduce_command_output(
                            "process_exec",
                            "cargo test",
                            &raw,
                            failed,
                            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
                        )
                        .text,
                        haider_tools::task_completion_digest_for_command(
                            "cargo test",
                            raw.as_bytes(),
                            failed,
                        )
                        .expect("digest")
                        .0,
                        haider_tools::render_test_run_output(
                            &haider_tools::summarize_test_output(&raw),
                            &raw,
                            &haider_tools::TestRunRenderContext {
                                call_id: "unfinished",
                                exit_code: Some(if failed { 9 } else { 0 }),
                                output_bytes: raw.len() as u64,
                                source_unavailable_bytes_at_least: 0,
                                capture_retained: true,
                                limit_reached: None,
                            },
                        ),
                    ] {
                        assert!(
                            !view.lines().any(|line| line.starts_with("rust:")),
                            "{view}"
                        );
                        for line in diagnostic.lines() {
                            assert!(view.contains(line), "lost printed test text {line}: {view}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn astra_escaped_public_test_output_fits_the_total_cap_with_exact_omissions() {
    let manifest: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/subset_wave_captures/manifest.json"
    ))
    .expect("manifest");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut checked = 0;
    for row in manifest["captures"].as_array().expect("captures") {
        if !row["source"]
            .as_str()
            .expect("source")
            .starts_with("38-astra-r11/constructed-caps/")
        {
            continue;
        }
        let raw = std::fs::read_to_string(root.join(row["raw"].as_str().expect("path")))
            .expect("capture");
        subset_wave::assert_wave(&raw);
        let rendered = subset_wave::public_view(&raw, &haider_tools::summarize_test_output(&raw));
        assert!(
            haider_tools::provider_request_text_projection_bytes(&rendered) <= 12_288,
            "public cap exceeded for {}: {}",
            row["source"],
            haider_tools::provider_request_text_projection_bytes(&rendered)
        );
        assert!(rendered.contains("task_output"), "paging hint: {rendered}");
        assert!(rendered.contains("output tail:\n"));
        let selected = haider_tools::render_test_run_output_with_segments(
            &haider_tools::summarize_test_output(&raw),
            &raw,
            &haider_tools::TestRunRenderContext {
                call_id: "subset-public",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
            12288,
        );
        assert_eq!(rendered, selected.text);
        crate::source_counts::assert_source_segments(&raw, &rendered, &selected.source);
        checked += 1;
    }
    assert_eq!(checked, 36);
    println!("escaped public cap: {checked}/36; exact omitted bytes and paging");
}

#[test]
fn escaped_small_and_failed_test_output_keep_the_public_cap_and_repair_text() {
    for code in [1u8, 2, 7, 11, 31, 8, 12, 9, b'"', b'\\'] {
        for count in [80, 1800, 5000] {
            for failed in [false, true] {
                let raw = if failed {
                    format!(
                        "running 1 test\ntest owner ... FAILED\nfailures:\n---- owner stdout ----\nthread 'owner' panicked at owner.rs:7:8:\nREPAIR_TEXT\n{}\nfailures:\n    owner\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
                        char::from(code).to_string().repeat(count)
                    )
                } else {
                    format!(
                        "running 1 test\ntest owner ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n{}",
                        char::from(code).to_string().repeat(count)
                    )
                };
                let summary = haider_tools::summarize_test_output(&raw);
                let view = subset_wave::public_view(&raw, &summary);
                assert!(
                    haider_tools::provider_request_text_projection_bytes(&view) <= 12_288,
                    "public cap: {view}"
                );
                if failed {
                    for text in ["owner", "owner.rs:7:8", "REPAIR_TEXT"] {
                        assert!(view.contains(text), "lost repair text {text}: {view}");
                    }
                }
                if !view.contains("full output (complete):") {
                    assert!(view.contains("task_output"));
                }
            }
        }
    }
}

#[test]
fn small_test_output_with_absent_reports_checks_the_complete_view_cap() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();
    for raw in [
        include_str!("../fixtures/subset_wave_captures/sol-r28-inline/absent-reports-lf.raw"),
        include_str!("../fixtures/subset_wave_captures/sol-r28-inline/absent-reports-crlf.raw"),
    ] {
        assert!(raw.len() <= haider_tools::PROCESS_INLINE_RETENTION_BYTES);
        let summary = subset_wave::assert_wave(raw);
        assert_eq!(summary.failures.len(), 48);
        let view = subset_wave::public_view(raw, &summary);
        assert!(
            haider_tools::provider_request_text_projection_bytes(&view) <= 12_288,
            "complete public view exceeded cap: {}",
            haider_tools::provider_request_text_projection_bytes(&view)
        );
        for failure in &summary.failures {
            assert!(
                view.contains(&format!("--- {} ---", failure.name)),
                "lost owner {}",
                failure.name
            );
            if !failure.detail.is_empty() {
                assert!(view.contains(&failure.detail));
            }
        }
        assert!(!view.contains("full output (complete):"));
        assert!(view.contains("task_output"));
    }
}
