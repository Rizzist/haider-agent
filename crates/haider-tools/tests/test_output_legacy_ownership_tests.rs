#![allow(clippy::expect_used)]
#[path = "support/subset_wave.rs"]
mod subset_wave;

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
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn legacy_returning_inventory_stays_owned() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn legacy_container_value_stays_owned() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn legacy_footer_corroboration_keeps_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

fn legacy_partial_view(mode: &str, terminal: bool) {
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
        subset_wave::assert_presentation_bounds(&raw);
    }
}
#[test]
fn legacy_unmatched_exit_keeps_partial_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    legacy_partial_view("footer-error", false);
}
#[test]
fn legacy_terminal_tally_keeps_known_totals() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    legacy_partial_view("footer-error", true);
}
#[test]
fn legacy_partial_header_keeps_test_output() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    legacy_partial_view("extension-early-error", false);
}

#[test]
fn legacy_unmatched_panic_keeps_its_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                            subset_wave::assert_presentation_bounds(&raw);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn pending_owner_headers_without_cargo_endings() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                        subset_wave::assert_presentation_bounds(&raw);
                    }
                }
            }
        }
    }
}

#[test]
fn returning_footers_with_matching_or_missing_opening_counts() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
                            subset_wave::assert_presentation_bounds(&raw);
                            if !quoted {
                                subset_wave::assert_presentation_bounds(&raw);
                                continue;
                            }
                        }
                    }
                }
            }
        }
    }
}
