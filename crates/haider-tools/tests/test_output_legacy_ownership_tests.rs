#![allow(clippy::expect_used)]
#[path = "support/cargo_ambiguity.rs"]
mod ambiguity_expectations;

fn ambiguous_legacy_fixture(mode: &str) -> bool {
    matches!(
        mode,
        "extension-early-error"
            | "extension-early-error-compiler-large"
            | "extension-early-error-container"
            | "footer-error"
            | "footer-panic"
            | "footer-message"
            | "footer-compiler-large"
    )
}

fn legacy_fixture(mode: &str) -> &'static str {
    match mode {
        "extension-early-error" => {
            include_str!("fixtures/test_output_ownership_extensions/extension-early-error.raw")
        }
        "extension-early-error-compiler-large" => include_str!(
            "fixtures/test_output_ownership_extensions/extension-early-error-compiler-large.raw"
        ),
        "extension-early-error-container" => include_str!(
            "fixtures/test_output_ownership_extensions/extension-early-error-container.raw"
        ),
        "footer-error" => {
            include_str!("fixtures/test_output_ownership_extensions/footer-error.raw")
        }
        "footer-panic" => {
            include_str!("fixtures/test_output_ownership_extensions/footer-panic.raw")
        }
        "footer-message" => {
            include_str!("fixtures/test_output_ownership_extensions/footer-message.raw")
        }
        "footer-compiler-large" => {
            include_str!("fixtures/test_output_ownership_extensions/footer-compiler-large.raw")
        }
        _ => panic!("unknown legacy fixture {mode}"),
    }
}

#[test]
fn legacy_abort_output_keeps_real_owner() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    for mode in [
        "extension-early-error",
        "extension-early-error-compiler-large",
    ] {
        let original = legacy_fixture(mode);
        let executable = original
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix("Running ")?
                    .rsplit_once(" (")?
                    .1
                    .strip_suffix(')')
            })
            .expect("compiled binary in Cargo fixture");
        let legacy = original
            .lines()
            .filter(|line| {
                !line.trim_start().starts_with("Compiling ")
                    && !line.trim_start().starts_with("Finished `test` profile")
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(executable, "target/debug/deps/legacy_owner");
        for newline in ["\n", "\r\n"] {
            let raw = legacy.replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert_eq!(
                summary.counts,
                (!ambiguous_legacy_fixture(mode)).then_some(TestCounts {
                    passed: 0,
                    failed: 1,
                    ignored: 0
                }),
                "{mode} {newline:?}: {summary:#?}"
            );
            assert_eq!(summary.failures.len(), 1, "{mode}: {summary:#?}");
            assert_eq!(summary.failures[0].name, "actual");
            assert!(
                summary.failures[0].detail.contains("REAL_REPAIR_MARKER")
                    && summary.failures[0].detail.contains("src/lib.rs:")
            );
            let r = render_test_run_output(
                &summary,
                &raw,
                &TestRunRenderContext {
                    call_id: "legacy-abort",
                    exit_code: Some(101),
                    output_bytes: raw.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            );
            let f = reduce_tool_output("process_exec", &raw, true).text;
            let (d, _) =
                task_completion_digest(raw.as_bytes(), true).expect("task completion digest");
            assert!(r.starts_with(if ambiguous_legacy_fixture(mode) {
                "cargo test: 1 definite failures;"
            } else {
                "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored"
            }));
            for view in [&f, &d] {
                assert!(
                    view.starts_with(if ambiguous_legacy_fixture(mode) {
                        "cargo test: 1 definite failures;"
                    } else {
                        "cargo test: 1 failed, 0 passed, 0 ignored"
                    }),
                    "{mode}: {view}"
                );
            }
            for view in [&r, &f, &d] {
                assert!(view.contains("REAL_REPAIR_MARKER") && view.contains("src/lib.rs:"));
                assert!(!view.lines().any(|l| l.starts_with("rust:")));
            }
        }
    }
}

#[test]
fn legacy_returning_inventory_stays_owned() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    for mode in [
        "extension-early-error",
        "extension-early-error-compiler-large",
    ] {
        let original = legacy_fixture(mode);
        let executable = original
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix("Running ")?
                    .rsplit_once(" (")?
                    .1
                    .strip_suffix(')')
            })
            .expect("compiled binary in Cargo fixture");
        let legacy = original
            .lines()
            .filter(|line| {
                !line.trim_start().starts_with("Compiling ")
                    && !line.trim_start().starts_with("Finished `test` profile")
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(executable, "target/debug/deps/legacy_owner")
            .replace(
                "target/debug/deps/printed",
                "target/debug/deps/legacy_owner",
            );
        for newline in ["\n", "\r\n"] {
            let raw = legacy.replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert_eq!(
                summary.counts,
                (!ambiguous_legacy_fixture(mode)).then_some(TestCounts {
                    passed: 0,
                    failed: 1,
                    ignored: 0
                }),
                "{mode} {newline:?}: {summary:#?}"
            );
            assert_eq!(summary.failures.len(), 1, "{mode}: {summary:#?}");
            assert_eq!(summary.failures[0].name, "actual");
            assert!(
                summary.failures[0].detail.contains("REAL_REPAIR_MARKER")
                    && summary.failures[0].detail.contains("src/lib.rs:")
            );
            let r = render_test_run_output(
                &summary,
                &raw,
                &TestRunRenderContext {
                    call_id: "legacy-abort",
                    exit_code: Some(101),
                    output_bytes: raw.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            );
            let f = reduce_tool_output("process_exec", &raw, true).text;
            let (d, _) =
                task_completion_digest(raw.as_bytes(), true).expect("task completion digest");
            assert!(r.starts_with(if ambiguous_legacy_fixture(mode) {
                "cargo test: 1 definite failures;"
            } else {
                "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored"
            }));
            for view in [&f, &d] {
                assert!(
                    view.starts_with(if ambiguous_legacy_fixture(mode) {
                        "cargo test: 1 definite failures;"
                    } else {
                        "cargo test: 1 failed, 0 passed, 0 ignored"
                    }),
                    "{mode}: {view}"
                );
            }
            for view in [&r, &f, &d] {
                assert!(view.contains("REAL_REPAIR_MARKER") && view.contains("src/lib.rs:"));
                assert!(!view.lines().any(|l| l.starts_with("rust:")));
            }
        }
    }
}

#[test]
fn legacy_container_value_stays_owned() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    {
        let mode = "extension-early-error-container";
        let original = legacy_fixture(mode);
        let executable = original
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix("Running ")?
                    .rsplit_once(" (")?
                    .1
                    .strip_suffix(')')
            })
            .expect("compiled binary in Cargo fixture");
        let legacy = original
            .lines()
            .filter(|line| {
                !line.trim_start().starts_with("Compiling ")
                    && !line.trim_start().starts_with("Finished `test` profile")
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(executable, "target/debug/deps/legacy_owner")
            .replace(
                "target/debug/deps/printed",
                "target/debug/deps/legacy_owner",
            )
            .replace("Running tests/printed.rs", "Running unittests printed.rs");
        for newline in ["\n", "\r\n"] {
            let raw = legacy.replace('\n', newline);
            let summary = summarize_test_output(&raw);
            assert_eq!(
                summary.counts,
                (!ambiguous_legacy_fixture(mode)).then_some(TestCounts {
                    passed: 0,
                    failed: 1,
                    ignored: 0
                }),
                "{mode} {newline:?}: {summary:#?}"
            );
            assert_eq!(summary.failures.len(), 1, "{mode}: {summary:#?}");
            assert_eq!(summary.failures[0].name, "actual");
            assert!(
                summary.failures[0].detail.contains("REAL_REPAIR_MARKER")
                    && summary.failures[0].detail.contains("src/lib.rs:")
            );
            let r = render_test_run_output(
                &summary,
                &raw,
                &TestRunRenderContext {
                    call_id: "legacy-abort",
                    exit_code: Some(101),
                    output_bytes: raw.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            );
            let f = reduce_tool_output("process_exec", &raw, true).text;
            let (d, _) =
                task_completion_digest(raw.as_bytes(), true).expect("task completion digest");
            assert!(r.starts_with(if ambiguous_legacy_fixture(mode) {
                "cargo test: 1 definite failures;"
            } else {
                "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored"
            }));
            for view in [&f, &d] {
                assert!(
                    view.starts_with(if ambiguous_legacy_fixture(mode) {
                        "cargo test: 1 definite failures;"
                    } else {
                        "cargo test: 1 failed, 0 passed, 0 ignored"
                    }),
                    "{mode}: {view}"
                );
            }
            for view in [&r, &f, &d] {
                assert!(view.contains("REAL_REPAIR_MARKER") && view.contains("src/lib.rs:"));
                assert!(!view.lines().any(|l| l.starts_with("rust:")));
            }
        }
    }
}

#[test]
fn legacy_footer_corroboration_keeps_owner() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    for mode in [
        "footer-error",
        "footer-panic",
        "footer-message",
        "footer-compiler-large",
    ] {
        let original = legacy_fixture(mode);
        let executable = original
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix("Running ")?
                    .rsplit_once(" (")?
                    .1
                    .strip_suffix(')')
            })
            .expect("compiled binary in Cargo fixture");
        let legacy = original
            .lines()
            .filter(|line| {
                !line.trim_start().starts_with("Compiling ")
                    && !line.trim_start().starts_with("Finished `test` profile")
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(executable, "target/debug/deps/legacy_owner");
        for newline in ["\n", "\r\n"] {
            let raw = legacy.replace('\n', newline);
            let summary = summarize_test_output(&raw);
            if ambiguous_legacy_fixture(mode) {
                assert_eq!(summary.counts, None);
                assert!(summary.cargo_ambiguity.is_some());
            } else {
                assert_eq!(
                    summary.counts,
                    Some(TestCounts {
                        passed: 0,
                        failed: 1,
                        ignored: 0
                    }),
                    "{mode} {newline:?}: {summary:#?}"
                );
            }
            assert_eq!(summary.failures.len(), 1, "{mode}: {summary:#?}");
            assert_eq!(summary.failures[0].name, "actual");
            assert!(
                summary.failures[0].detail.contains("REAL_REPAIR_MARKER")
                    && summary.failures[0].detail.contains("src/lib.rs:")
            );
            let r = render_test_run_output(
                &summary,
                &raw,
                &TestRunRenderContext {
                    call_id: "legacy-abort",
                    exit_code: Some(101),
                    output_bytes: raw.len() as u64,
                    source_unavailable_bytes_at_least: 0,
                    capture_retained: true,
                    limit_reached: None,
                },
            );
            let f = reduce_tool_output("process_exec", &raw, true).text;
            let (d, _) =
                task_completion_digest(raw.as_bytes(), true).expect("task completion digest");
            if ambiguous_legacy_fixture(mode) {
                assert!(r.contains("totals unknown"));
                assert!(r.contains("task_output"));
            } else {
                assert!(r.starts_with(if ambiguous_legacy_fixture(mode) {
                    "cargo test: 1 definite failures;"
                } else {
                    "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored"
                }));
            }
            for view in [&f, &d] {
                if ambiguous_legacy_fixture(mode) {
                    assert!(view.contains("totals unknown"));
                    assert!(view.contains("task_output"));
                } else {
                    assert!(
                        view.starts_with(if ambiguous_legacy_fixture(mode) {
                            "cargo test: 1 definite failures;"
                        } else {
                            "cargo test: 1 failed, 0 passed, 0 ignored"
                        }),
                        "{mode}: {view}"
                    );
                }
            }
            for view in [&r, &f, &d] {
                assert!(view.contains("REAL_REPAIR_MARKER") && view.contains("src/lib.rs:"));
                assert!(!view.lines().any(|l| l.starts_with("rust:")));
            }
        }
    }
}

fn legacy_partial_view(mode: &str, terminal: bool) {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    let original = legacy_fixture(mode);
    let executable = original
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("Running ")?
                .rsplit_once(" (")?
                .1
                .strip_suffix(')')
        })
        .expect("compiled binary in Cargo fixture");
    let mut legacy = original
        .lines()
        .filter(|line| {
            !line.trim_start().starts_with("Compiling ")
                && !line.trim_start().starts_with("Finished `test` profile")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(executable, "target/debug/deps/legacy_owner");
    let offset = if terminal {
        let start = legacy
            .rfind("test result:")
            .expect("final tally in Cargo fixture");
        start
            + legacy[start..]
                .find('\n')
                .expect("line ending after fixture marker")
    } else {
        let start = legacy
            .rfind("REAL_REPAIR_MARKER")
            .expect("repair marker in Cargo fixture");
        start
            + legacy[start..]
                .find('\n')
                .expect("line ending after fixture marker")
    };
    legacy.truncate(offset);
    for newline in ["\n", "\r\n"] {
        let raw = legacy.replace('\n', newline);
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.format.name(), "cargo_test");
        assert_eq!(
            summary.counts,
            (terminal && !ambiguous_legacy_fixture(mode)).then_some(TestCounts {
                passed: 0,
                failed: 1,
                ignored: 0
            }),
            "{mode} terminal={terminal} {newline:?}: {summary:#?}"
        );
        assert_eq!(summary.failures.len(), 1, "{mode}: {summary:#?}");
        assert_eq!(summary.failures[0].name, "actual");
        let r = render_test_run_output(
            &summary,
            &raw,
            &TestRunRenderContext {
                call_id: "legacy-partial",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        );
        let f = reduce_tool_output("process_exec", &raw, true).text;
        let (d, _) = task_completion_digest(raw.as_bytes(), true).expect("task completion digest");
        for view in [&summary.failures[0].detail, &r, &f, &d] {
            assert!(view.contains("REAL_REPAIR_MARKER") && view.contains("src/lib.rs:"));
            assert!(!view.lines().any(|l| l.starts_with("rust:")));
        }
        if terminal {
            assert!(r.starts_with(if ambiguous_legacy_fixture(mode) {
                "cargo test: 1 definite failures;"
            } else {
                "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored"
            }));
            for view in [&f, &d] {
                assert!(
                    view.starts_with(if ambiguous_legacy_fixture(mode) {
                        "cargo test: 1 definite failures;"
                    } else {
                        "cargo test: 1 failed, 0 passed, 0 ignored"
                    }),
                    "{mode}: {view}"
                );
            }
        } else {
            assert!(r.lines().next().expect("rendered test header").contains(
                if ambiguous_legacy_fixture(mode) {
                    "totals unknown"
                } else {
                    "reports no aggregate counts"
                }
            ));
            for view in [&f, &d] {
                let h = view.lines().next().expect("rendered test header");
                assert!(
                    (if ambiguous_legacy_fixture(mode) {
                        h.contains("1 definite failures")
                    } else {
                        h.contains("parsed 1 failing names")
                    }) && h.contains("totals unknown"),
                    "{mode}: {h}"
                );
            }
        }
    }
}
#[test]
fn legacy_unmatched_exit_keeps_partial_owner() {
    legacy_partial_view("footer-error", false);
}
#[test]
fn legacy_terminal_tally_keeps_known_totals() {
    legacy_partial_view("footer-error", true);
}
#[test]
fn legacy_partial_header_keeps_test_output() {
    legacy_partial_view("extension-early-error", false);
}

#[test]
fn legacy_unmatched_panic_keeps_its_owner() {
    use haider_tools::{
        TestCounts, provider_request_text_projection_bytes, reduce_tool_output,
        summarize_test_output, task_completion_digest,
    };
    for newline in ["\n", "\r\n"] {
        {
            let quoted = false;
            {
                let repeats = 1;
                {
                    let statuses = true;
                    for banner in [
                        "     Running tests/invented.rs",
                        "   Doc-tests invented",
                        "running 99 tests",
                    ] {
                        for channel in [" stdout", " stderr", ""] {
                            let printed = format!(
                                "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n{banner}\nrunning 99 tests\ntest invented ... FAILED\nfailures:\n\n---- invented{channel} ----\nprinted incomplete nested data\n"
                            );
                            let value = if quoted {
                                format!(
                                    "  left: \"opening\n{printed}closing\"\n right: \"expected\"\n"
                                )
                            } else {
                                printed.clone()
                            };
                            let mut raw = "     Running tests/outer.rs\n".to_owned();
                            for n in 0..300 {
                                raw.push_str(&format!("test pass_{n:03} ... ok\n"));
                            }
                            if statuses {
                                raw.push_str("test actual ... FAILED\n");
                            }
                            raw.push_str(&format!("failures:\n\n---- actual stdout ----\n{value}{}\nfailures:\n    actual\n\ntest result: FAILED. 300 passed; 1 failed; 0 ignored;\n", "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n".repeat(repeats)));
                            let raw = raw.replace('\n', newline);
                            let summary = summarize_test_output(&raw);
                            assert_eq!(
                                summary.counts,
                                Some(TestCounts {
                                    passed: 300,
                                    failed: 1,
                                    ignored: 0
                                }),
                                "quoted={quoted} statuses={statuses} repeats={repeats} banner={banner} channel={channel} newline={newline:?}"
                            );
                            assert_eq!(summary.failures.len(), 1);
                            assert_eq!(summary.failures[0].name, "actual");
                            assert!(summary.failures[0].detail.contains(&printed));
                            assert!(summary.failures[0].detail.contains("src/actual.rs:7:5:"));
                            let foreground = reduce_tool_output("process_exec", &raw, true).text;
                            let (digest, _) =
                                task_completion_digest(raw.as_bytes(), true).expect("digest");
                            for (view, cap) in [(&foreground, 65536), (&digest, 4096)] {
                                assert!(
                                    view.contains("cargo test: 1 failed, 300 passed, 0 ignored"),
                                    "{view}"
                                );
                                assert!(view.contains("src/actual.rs:7:5:"), "{view}");
                                assert!(provider_request_text_projection_bytes(view) <= cap);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn pending_owner_headers_without_cargo_endings() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    for newline in ["\n", "\r\n"] {
        for statuses in [false, true] {
            for banner in [false, true] {
                for extra_failures in [false, true] {
                    for cargo_ending in [false, true] {
                        let opening = if banner {
                            "     Running tests/outer.rs (target/debug/deps/outer)\n"
                        } else {
                            ""
                        };
                        let status = if statuses {
                            "test actual ... FAILED\ntest sibling ... FAILED\n"
                        } else {
                            ""
                        };
                        let repeated = if extra_failures { "failures:\n\n" } else { "" };
                        let ending = if cargo_ending {
                            "error: test failed, to rerun pass `--test outer`\n"
                        } else {
                            ""
                        };
                        let printed = format!(
                            "failures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n{repeated}---- actual stdout ----"
                        );
                        let raw = format!("{opening}running 2 tests\n{status}failures:\n\n---- actual stdout ----\n{printed}\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n---- sibling stderr ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n{ending}").replace('\n', newline);
                        let label = format!(
                            "statuses={statuses} banner={banner} extra_failures={extra_failures} cargo_ending={cargo_ending} newline={newline:?}"
                        );
                        let summary = summarize_test_output(&raw);
                        assert_eq!(
                            summary.counts,
                            Some(TestCounts {
                                passed: 0,
                                failed: 2,
                                ignored: 0
                            }),
                            "{label}"
                        );
                        assert_eq!(
                            summary
                                .failures
                                .iter()
                                .map(|f| f.name.as_str())
                                .collect::<Vec<_>>(),
                            ["actual", "sibling"],
                            "{label}"
                        );
                        assert!(
                            summary.failures[0].detail.contains("src/actual.rs:7:5:"),
                            "{label}"
                        );
                        assert!(
                            summary.failures[0].detail.contains("repair actual"),
                            "{label}"
                        );
                        assert!(
                            !summary.failures[1].detail.contains("src/actual.rs"),
                            "{label}"
                        );
                        let test_run = render_test_run_output(
                            &summary,
                            &raw,
                            &TestRunRenderContext {
                                call_id: "pending-owner",
                                exit_code: Some(101),
                                output_bytes: raw.len() as u64,
                                source_unavailable_bytes_at_least: 0,
                                capture_retained: true,
                                limit_reached: None,
                            },
                        );
                        let foreground = reduce_tool_output("process_exec", &raw, true).text;
                        let (digest, _) =
                            task_completion_digest(raw.as_bytes(), true).expect("digest");
                        for (surface, view) in [
                            ("test_run", &test_run),
                            ("foreground", &foreground),
                            ("digest", &digest),
                        ] {
                            let header = view.lines().next().expect("header");
                            if surface == "test_run" {
                                assert_eq!(
                                    header,
                                    "test_run summary (format=cargo_test): 0 passed, 2 failed, 0 ignored",
                                    "{label}"
                                );
                            } else {
                                assert!(
                                    header.starts_with("cargo test: 2 failed, 0 passed, 0 ignored"),
                                    "{label}: {header}"
                                );
                            }
                            assert!(
                                view.contains("src/actual.rs:7:5:")
                                    && view.contains("repair actual"),
                                "{label}\n{view}"
                            );
                            assert!(
                                view.contains("src/sibling.rs:9:3:")
                                    && view.contains("repair sibling"),
                                "{label}\n{view}"
                            );
                            assert!(
                                !view.lines().any(|l| l.starts_with("rust:")),
                                "{label}\n{view}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn returning_footers_with_matching_or_missing_opening_counts() {
    use haider_tools::{
        TestCounts, TestRunRenderContext, reduce_tool_output, render_test_run_output,
        summarize_test_output, task_completion_digest,
    };
    for newline in ["\n", "\r\n"] {
        for opening_count in [false, true] {
            for statuses in [false, true] {
                for quoted in [false, true] {
                    for banner in ["     Running tests/printed.rs", "   Doc-tests printed"] {
                        for kind in ["failure", "partial", "passing"] {
                            let nested = if kind == "passing" {
                                format!(
                                    "{banner}\nrunning 99 tests\ntest invented ... ok\ntest result: ok. 99 passed; 0 failed; 0 ignored;\n"
                                )
                            } else {
                                let footer = if kind == "failure" {
                                    "failures:\n    invented\n\n"
                                } else {
                                    ""
                                };
                                format!(
                                    "{banner}\nrunning 99 tests\ntest invented ... FAILED\nfailures:\n\n---- invented stdout ----\nthread 'invented' panicked at printed.rs:99:5:\nprinted nested data\n\n{footer}test result: FAILED. 0 passed; 99 failed; 0 ignored;\n"
                                )
                            };
                            let printed = format!(
                                "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n{nested}"
                            );
                            let value = if quoted {
                                format!(
                                    "  left: \"opening\n{printed}closing\"\n right: \"expected\"\n"
                                )
                            } else {
                                printed.clone()
                            };
                            let count = if opening_count {
                                "running 1 test\n"
                            } else {
                                ""
                            };
                            let status = if statuses {
                                "test actual ... FAILED\n"
                            } else {
                                ""
                            };
                            let raw = format!("     Running tests/outer.rs\n{count}{status}failures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n{value}after printed transcript\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n").replace('\n', newline);
                            let label = format!(
                                "count={opening_count} statuses={statuses} quoted={quoted} kind={kind} banner={banner} newline={newline:?}"
                            );
                            let summary = summarize_test_output(&raw);
                            if !quoted {
                                ambiguity_expectations::assert_ambiguous(
                                    &raw,
                                    &summary,
                                    1,
                                    usize::from(kind != "passing"),
                                    if kind == "passing" {
                                        &["actual"]
                                    } else {
                                        &["actual", "invented"]
                                    },
                                    &["src/actual.rs:7:5:", "repair actual"],
                                );
                                assert!(
                                    summary.failures[0]
                                        .detail
                                        .contains("after printed transcript")
                                );
                                continue;
                            }

                            assert_eq!(
                                summary.counts,
                                Some(TestCounts {
                                    passed: 0,
                                    failed: 1,
                                    ignored: 0
                                }),
                                "{label}"
                            );
                            assert_eq!(summary.failures.len(), 1, "{label}");
                            assert_eq!(summary.failures[0].name, "actual", "{label}");
                            assert!(
                                summary.failures[0]
                                    .detail
                                    .starts_with("     Running tests/outer.rs\n"),
                                "{label}"
                            );
                            assert!(
                                summary.failures[0]
                                    .detail
                                    .contains("after printed transcript"),
                                "{label}"
                            );
                            let rendered = render_test_run_output(
                                &summary,
                                &raw,
                                &TestRunRenderContext {
                                    call_id: "returning-owner",
                                    exit_code: Some(101),
                                    output_bytes: raw.len() as u64,
                                    source_unavailable_bytes_at_least: 0,
                                    capture_retained: true,
                                    limit_reached: None,
                                },
                            );
                            let foreground = reduce_tool_output("process_exec", &raw, true).text;
                            let (digest, _) =
                                task_completion_digest(raw.as_bytes(), true).expect("digest");
                            for (surface, view) in [
                                ("test_run", &rendered),
                                ("foreground", &foreground),
                                ("digest", &digest),
                            ] {
                                let header = view.lines().next().expect("header");
                                if surface == "test_run" {
                                    assert_eq!(
                                        header,
                                        "test_run summary (format=cargo_test): 0 passed, 1 failed, 0 ignored",
                                        "{label}"
                                    );
                                } else {
                                    assert!(
                                        header.starts_with(
                                            "cargo test: 1 failed, 0 passed, 0 ignored"
                                        ),
                                        "{label}: {header}"
                                    );
                                }
                                assert!(
                                    view.contains("src/actual.rs:7:5:")
                                        && view.contains("repair actual"),
                                    "{label}\n{view}"
                                );
                                assert!(
                                    !view.lines().any(|l| l.starts_with("rust:")),
                                    "{label}\n{view}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
