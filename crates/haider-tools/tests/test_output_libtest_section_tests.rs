#![allow(clippy::expect_used)]

use haider_tools::{
    TestRunRenderContext, TestRunSummary, reduce_tool_output, render_test_run_output,
    summarize_test_output, task_completion_digest,
};
use serde_json::Value;
use std::{collections::HashMap, path::Path};

fn owner(name: &str) -> &str {
    name.strip_suffix(" - should panic").unwrap_or(name)
}

fn summary_reports(summary: &TestRunSummary) -> HashMap<String, String> {
    let mut reports = HashMap::new();
    for failure in &summary.failures {
        reports.insert(owner(&failure.name).to_owned(), failure.detail.clone());
    }
    if let Some(ambiguity) = &summary.cargo_ambiguity {
        for entry in ambiguity
            .definite_failures
            .iter()
            .chain(&ambiguity.possible_failures)
        {
            reports
                .entry(owner(&entry.failure.name).to_owned())
                .or_default()
                .push_str(&format!(
                    "{}\n{}",
                    entry.failure.detail, entry.repair_candidates
                ));
        }
    }
    reports
}

fn view_reports(text: &str) -> HashMap<String, String> {
    let mut reports: HashMap<String, String> = HashMap::new();
    let mut names = Vec::new();
    let mut current = None;
    let numbered = text.contains("repair candidates for failure owner ");
    for line in text
        .split("\nfull output (")
        .next()
        .expect("prefix")
        .lines()
    {
        let identity = line
            .strip_prefix("definite failure: ")
            .or_else(|| line.strip_prefix("possible failure: "))
            .and_then(|s| s.rsplit_once(" ("))
            .map(|(name, _)| owner(name).to_owned());
        if let Some(name) = &identity {
            names.push(name.clone());
        }
        if let Some(number) = line.strip_prefix("repair candidates for failure owner ") {
            let n: usize = number.trim_end_matches(':').parse().expect("owner number");
            current = names.get(n - 1).cloned();
        } else if !numbered {
            let header = line
                .strip_prefix("---- ")
                .and_then(|s| {
                    s.strip_suffix(" stdout ----")
                        .or_else(|| s.strip_suffix(" stderr ----"))
                })
                .or_else(|| {
                    line.strip_prefix("--- ")
                        .and_then(|s| s.strip_suffix(" ---"))
                })
                .or_else(|| {
                    line.strip_prefix("test ")
                        .and_then(|s| s.strip_suffix(" ... FAILED"))
                });
            if let Some(name) = header {
                current = Some(owner(name).to_owned());
            } else if identity.is_some() {
                current = identity;
            }
        }
        if line.starts_with("printed test output (") || line.starts_with("possible compiler ") {
            current = None;
        }
        if let Some(name) = &current {
            reports
                .entry(name.clone())
                .or_default()
                .push_str(&format!("{line}\n"));
        }
    }
    reports
}

fn check(reports: &HashMap<String, String>, facts: &Value, case: &str) {
    for (name, markers) in facts.as_object().expect("wave owner facts") {
        for marker in markers.as_array().expect("markers") {
            let marker = marker.as_str().expect("report");
            assert!(
                reports.get(name).is_some_and(|body| body.contains(marker)),
                "{case}: {name} lost {marker}; reports={reports:?}"
            );
        }
    }
}

fn captures(root: &Path) -> Vec<Value> {
    let mut rows: Vec<Value> = serde_json::from_str(include_str!(
        "fixtures/test_output_libtest_sections/wave-facts.json"
    ))
    .expect("facts");
    rows.sort_by_cached_key(|row| {
        root.join(row["raw"].as_str().expect("capture"))
            .metadata()
            .expect("capture metadata")
            .len()
    });
    rows
}

#[test]
fn passing_test_output_never_creates_a_failure_owner() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_libtest_sections");
    let rows = captures(&root);
    for row in rows {
        let case = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(root.join(case)).expect("byte-preserved capture");
        let summary = summarize_test_output(&raw);
        let reports = summary_reports(&summary);
        for passing in ["z_pass", "z_result", "z_expected", "zz_ignored"] {
            assert!(
                !reports.contains_key(passing),
                "{case}: passing test {passing} became a failure"
            );
        }
        for name in row["names"].as_array().expect("wave names") {
            assert!(
                reports.contains_key(name.as_str().expect("name")),
                "{case}: missing {name}"
            );
        }
    }
}

#[test]
fn mixed_reports_keep_the_wave_failure_owner_in_every_view() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_libtest_sections");
    let rows = captures(&root);
    for row in rows {
        let case = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(root.join(case)).expect("capture");
        let summary = summarize_test_output(&raw);
        let strict = matches!(
            case,
            "class/class-002.raw"
                | "class/class-002-crlf.raw"
                | "class2/class2-006.raw"
                | "class2/class2-006-crlf.raw"
        );
        let encoded = serde_json::to_value(&summary).expect("summary JSON");
        assert!(
            encoded["cargo_ambiguity"]
                .get("owner_report_priorities")
                .is_none()
        );
        let decoded: TestRunSummary = serde_json::from_value(encoded).expect("summary round trip");
        assert_eq!(summary, decoded, "{case}: serialized summary changed");
        assert_eq!(format!("{summary:?}"), format!("{decoded:?}"));
        let real_reports = serde_json::json!({
            "a": ["R8_A_REPORT", "src/lib.rs:13:27:"],
            "aa_result": ["R8_RESULT_REPORT"],
            "aaa_should": ["test did not panic as expected", "src/lib.rs:15:"],
            "aaaa_last": ["R8_LAST_REPORT", "src/lib.rs:16:38:"]
        });
        let expected_summary = if strict {
            &real_reports
        } else {
            &row["expected"]["summary"]
        };
        check(&summary_reports(&summary), expected_summary, case);
        let context = TestRunRenderContext {
            call_id: "libtest-sections",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        };
        let decoded_public = render_test_run_output(&decoded, &raw, &context);
        let views = [
            reduce_tool_output("process_exec", &raw, true).text,
            task_completion_digest(raw.as_bytes(), true)
                .expect("digest")
                .0,
            render_test_run_output(&summary, &raw, &context),
        ];
        for (view, text) in ["foreground", "digest", "test-run"].into_iter().zip(views) {
            if view == "test-run" {
                assert_eq!(
                    text, decoded_public,
                    "{case}: stored summary rendering changed"
                );
            }
            check(
                &view_reports(&text),
                if strict {
                    &real_reports
                } else {
                    &row["expected"][view]
                },
                &format!("{case} {view}"),
            );
        }
    }
}

#[test]
fn serialized_summaries_rebuild_bounded_public_reports() {
    let template = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_output_libtest_sections/class/class-041.raw"),
    )
    .expect("capture");
    let mut combined = String::new();
    for run in 0..5 {
        let mut raw = template.clone();
        for name in ["a", "aa_result", "aaa_should", "aaaa_last"] {
            for (prefix, suffix) in [
                ("test ", " "),
                ("---- ", " stdout ----"),
                ("thread '", "'"),
                ("    ", "\n"),
            ] {
                raw = raw.replace(
                    &format!("{prefix}{name}{suffix}"),
                    &format!("{prefix}{name}_{run}{suffix}"),
                );
            }
        }
        combined.push_str(&raw);
    }
    for newline in ["\n", "\r\n"] {
        let raw = combined.replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert!(
            summary
                .cargo_ambiguity
                .as_ref()
                .is_some_and(|a| a.definite_failures.len() > 1)
        );
        let decoded: TestRunSummary =
            serde_json::from_value(serde_json::to_value(&summary).expect("JSON")).expect("summary");
        let context = TestRunRenderContext {
            call_id: "stored-output",
            exit_code: Some(101),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        };
        let fresh = render_test_run_output(&summary, &raw, &context);
        assert!(fresh.contains("definite failure:"));
        assert!(
            !fresh.contains("repair candidates for failure owner "),
            "exercise the bounded public view"
        );
        assert_eq!(
            fresh,
            render_test_run_output(&decoded, &raw, &context),
            "{newline:?}: stored summary rendering changed"
        );
    }
}

#[test]
fn long_result_output_keeps_the_public_report_and_failure_name_cap() {
    let mut raw = String::from("running 51 tests\n");
    for n in 0..51 {
        raw.push_str(&format!("test owner_{n:02} ... FAILED\n"));
    }
    raw.push_str("\nfailures:\n");
    for n in 0..51 {
        raw.push_str(&format!("\n---- owner_{n:02} stdout ----\n"));
        if n == 0 {
            raw.push_str(&"ordinary printed output with padding padding\n".repeat(600));
        }
        raw.push_str(&format!("Error: REPAIR_{n:02}\n"));
    }
    raw.push_str("\nfailures:\n");
    for n in 0..51 {
        raw.push_str(&format!("    owner_{n:02}\n"));
    }
    raw.push_str("\ntest result: FAILED. 0 passed; 51 failed; 0 ignored;\nerror: test failed, to rerun pass `--lib`\n");
    let colored = raw
        .replace(" ... FAILED", " ... \u{1b}[31mFAILED\u{1b}[0m")
        .replace(
            "test result: FAILED.",
            "test result: \u{1b}[31mFAILED\u{1b}[0m.",
        );
    for raw in [raw, colored] {
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.failures.len(), 51);
        assert!(summary.cargo_ambiguity.is_none());
        let text = render_test_run_output(
            &summary,
            &raw,
            &TestRunRenderContext {
                call_id: "long-result",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        );
        assert!(text.contains("Error: REPAIR_00"), "{text}");
        assert!(text.contains("test owner_49 ... FAILED"), "{text}");
        assert!(!text.contains("test owner_50 ... FAILED"), "{text}");
        assert!(
            text.contains("1 more failing tests; page the capture"),
            "{text}"
        );
        assert!(text.contains("task_output"));
        assert!(text.len() <= haider_tools::TEST_RUN_FAILURE_DETAIL_MAX_BYTES + 1024);
    }
}

#[test]
fn passing_test_values_do_not_make_failure_reports_ambiguous() {
    for text in [
        "left: \"passing output",
        "left: Some([r##\"passing output",
        "Error: passing Result output",
        "thread 'passing' panicked at src/passing.rs:1:2:\nexpected successful panic",
        "failures:\n\n---- passing stdout ----\nprinted passing header",
        "failures:\n\n---- passing stderr ----\nprinted passing header",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n---- passing stdout ----\nprinted summary",
        "failures:\n    passing\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n---- passing stdout ----\nprinted inventory",
    ] {
        for stream in ["stdout", "stderr"] {
            for newline in ["\n", "\r\n"] {
                for failed in [false, true] {
                    for quiet in [false, true] {
                        let passing_status = if quiet { "." } else { "test passing ... ok" };
                        let failing_status = if failed {
                            if quiet {
                                "failing --- FAILED\n"
                            } else {
                                "test failing ... FAILED\n"
                            }
                        } else {
                            ""
                        };
                        let failure = if failed {
                            "\nfailures:\n\n---- failing stdout ----\nthread 'failing' panicked at src/failing.rs:2:3:\nREAL_FAILURE_REPORT\n\nfailures:\n    failing\n"
                        } else {
                            ""
                        };
                        let raw = format!("running {} tests\n{passing_status}\n{failing_status}\nsuccesses:\n\n---- passing {stream} ----\n{text}\n\nsuccesses:\n    passing\n{failure}\ntest result: {}. 1 passed; {} failed; 0 ignored;\n", 1 + usize::from(failed), if failed { "FAILED" } else { "ok" }, usize::from(failed)).replace('\n', newline);
                        let summary = summarize_test_output(&raw);
                        assert_eq!(
                            summary.counts,
                            Some(haider_tools::TestCounts {
                                passed: 1,
                                failed: u64::from(failed),
                                ignored: 0
                            }),
                            "{raw}"
                        );
                        assert!(summary.cargo_ambiguity.is_none(), "{raw}");
                        assert_eq!(summary.failures.len(), usize::from(failed), "{raw}");
                        if failed {
                            assert_eq!(summary.failures[0].name, "failing");
                            assert!(summary.failures[0].detail.contains("REAL_FAILURE_REPORT"));
                            if quiet {
                                let inventory = format!("failures:{newline}    failing");
                                let partial =
                                    raw.rsplit_once(&inventory).expect("final inventory").0;
                                let partial = summarize_test_output(partial);
                                let reports = summary_reports(&partial);
                                assert!(!reports.contains_key("passing"));
                                assert!(
                                    reports.get("failing").is_some_and(
                                        |report| report.contains("REAL_FAILURE_REPORT")
                                    )
                                );
                            }
                        }
                        for view in [
                            reduce_tool_output("process_exec", &raw, failed).text,
                            task_completion_digest(raw.as_bytes(), failed)
                                .expect("digest")
                                .0,
                            render_test_run_output(
                                &summary,
                                &raw,
                                &TestRunRenderContext {
                                    call_id: "passing-data",
                                    exit_code: Some(if failed { 101 } else { 0 }),
                                    output_bytes: raw.len() as u64,
                                    source_unavailable_bytes_at_least: 0,
                                    capture_retained: true,
                                    limit_reached: None,
                                },
                            ),
                        ] {
                            assert!(
                                !view.contains("totals and Cargo run count are unknown"),
                                "{view}"
                            );
                            assert!(!view.contains("test passing ... FAILED"), "{view}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn truncated_mixed_reports_keep_the_final_empty_owner() {
    let raw = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_output_libtest_sections/class/class-002.raw"),
    )
    .expect("capture");
    let header = "---- aaaa_last stdout ----";
    let end = raw.find(header).expect("final native header") + header.len();
    for newline in ["\n", "\r\n"] {
        let partial = raw[..end].replace('\n', newline);
        let result = std::panic::catch_unwind(|| {
            let summary = summarize_test_output(&partial);
            let foreground = reduce_tool_output("process_exec", &partial, true).text;
            let digest = task_completion_digest(partial.as_bytes(), true)
                .expect("digest")
                .0;
            let public = render_test_run_output(
                &summary,
                &partial,
                &TestRunRenderContext {
                    call_id: "truncated-mixed",
                    exit_code: Some(101),
                    output_bytes: partial.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            );
            (summary, [foreground, digest, public])
        });
        assert!(
            result.is_ok(),
            "an empty final failure report must not panic"
        );
        let (summary, views) = result.expect("checked");
        let expected = serde_json::json!({
            "a": ["R8_A_REPORT"], "aa_result": ["R8_RESULT_REPORT"],
            "aaa_should": ["test did not panic as expected"]
        });
        check(&summary_reports(&summary), &expected, "truncated summary");
        assert!(summary_reports(&summary).contains_key("aaaa_last"));
        for view in views {
            check(&view_reports(&view), &expected, "truncated view");
            assert!(view.contains("aaaa_last"), "{view}");
        }
    }
}
