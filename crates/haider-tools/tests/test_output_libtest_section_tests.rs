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

#[test]
fn passing_test_output_never_creates_a_failure_owner() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_libtest_sections");
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "fixtures/test_output_libtest_sections/wave-facts.json"
    ))
    .expect("facts");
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
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "fixtures/test_output_libtest_sections/wave-facts.json"
    ))
    .expect("facts");
    for row in rows {
        let case = row["raw"].as_str().expect("capture");
        let raw = std::fs::read_to_string(root.join(case)).expect("capture");
        let summary = summarize_test_output(&raw);
        check(
            &summary_reports(&summary),
            &row["expected"]["summary"],
            case,
        );
        let views = [
            reduce_tool_output("process_exec", &raw, true).text,
            task_completion_digest(raw.as_bytes(), true)
                .expect("digest")
                .0,
            render_test_run_output(
                &summary,
                &raw,
                &TestRunRenderContext {
                    call_id: "libtest-sections",
                    exit_code: Some(101),
                    output_bytes: raw.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            ),
        ];
        for (view, text) in ["foreground", "digest", "test-run"].into_iter().zip(views) {
            check(
                &view_reports(&text),
                &row["expected"][view],
                &format!("{case} {view}"),
            );
        }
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
