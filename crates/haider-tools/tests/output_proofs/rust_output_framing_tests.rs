#![allow(clippy::expect_used)]
use crate::subset_wave;

#[test]
fn interrupted_binary_details_keep_later_failures_separate() {
    interrupted_binary_details_keep_later_failures_separate_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn interrupted_binary_details_keep_later_failures_separate_heavy() {
    interrupted_binary_details_keep_later_failures_separate_proof(true);
}

fn interrupted_binary_details_keep_later_failures_separate_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for newline in ["\n", "\r\n"] {
        for next_name in ["first", "second"] {
            for statuses in [false, true] {
                for closed_first in [false, true] {
                    for next_binary in [
                        "     Running tests/second.rs (target/debug/deps/second)",
                        "Running tests/second.rs (target/debug/deps/second)",
                        "   Doc-tests second",
                    ] {
                        for (failure_kind, exit) in [
                            ("test", "exit status: 101"),
                            ("test", "signal: 9, SIGKILL: kill"),
                            ("test", "signal: 11, SIGSEGV: invalid memory reference"),
                            ("doctest", "exit status: 101"),
                            ("doctest", "signal: 9, SIGKILL: kill"),
                            ("doctest", "signal: 11, SIGSEGV: invalid memory reference"),
                        ] {
                            let first_binary = if failure_kind == "doctest" {
                                "   Doc-tests first"
                            } else {
                                "     Running tests/first.rs (target/debug/deps/first)"
                            };
                            let rerun = if failure_kind == "doctest" {
                                "--doc"
                            } else {
                                "--test first"
                            };
                            let mut raw = format!(
                                "{first_binary}\nrunning 1 test\ntest first ... FAILED\nfailures:\n\n---- first stdout ----\n{}\n",
                                "thread 'first' panicked at src/first.rs:7:5:\nrepair first\n"
                                    .repeat(if exhaustive { 2000 } else { 2 })
                            );
                            if closed_first {
                                raw.push_str("failures:\n    first\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n");
                            } else {
                                raw.push_str(&format!(
                                    "error: {failure_kind} failed, to rerun pass `{rerun}`\n\nCaused by:\n  process didn't exit successfully: `target/debug/deps/first` ({exit})\n"
                                ));
                            }
                            raw.push_str(&format!("{next_binary}\nrunning 1 test\n"));
                            if statuses {
                                raw.push_str(&format!("test {next_name} ... FAILED\n"));
                            }
                            raw.push_str(&format!(
                                "failures:\n\n---- {next_name} stdout ----\nthread '{next_name}' panicked at src/second.rs:9:3:\nrepair second\n\nfailures:\n    {next_name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--test second`\n"
                            ));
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
fn quoted_or_incomplete_abort_trailers_remain_owned_output() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let trailer = "error: test failed, to rerun pass `--test actual`\n\nCaused by:\n  process didn't exit successfully: `target/debug/deps/actual` (signal: 9, SIGKILL: kill)\n";
    for newline in ["\n", "\r\n"] {
        for next_binary in ["     Running tests/printed.rs", "   Doc-tests printed"] {
            for quoted in [false, true] {
                let variants = if quoted {
                    vec![
                        trailer.to_owned(),
                        trailer.replace("error: test failed", "error: doctest failed"),
                    ]
                } else {
                    vec![
                        trailer.replace(
                            "error: test failed, to rerun pass `--test actual`",
                            "printed error",
                        ),
                        trailer.replace("Caused by:", "printed cause"),
                        trailer.replace("process didn't exit successfully:", "printed exit:"),
                        trailer.replace("Caused by:", "  Caused by:"),
                        trailer.to_owned() + "unrelated stdout after the trailer\n",
                    ]
                };
                for printed in variants {
                    let printed = format!(
                        "{printed}{next_binary}\nrunning 99 tests\ntest invented ... FAILED\n"
                    );
                    let message = if quoted {
                        format!("  left: \"opening\n{printed}closing\"\n right: \"expected\"\n")
                    } else {
                        printed.clone()
                    };
                    let raw = format!(
                        "     Running tests/outer.rs\nrunning 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n{message}thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
                    ).replace('\n', newline);
                    subset_wave::assert_presentation_bounds(&raw);
                }
            }
        }
    }
}

fn list_suite(binary: &str, count: usize, statuses: bool) -> String {
    let mut text = format!("     Running tests/{binary}.rs (target/debug/deps/{binary})\n");
    if statuses {
        text.push_str("running 300 tests\ntest case_000 ... FAILED\n");
    }
    text.push_str("failures:\n");
    for n in 0..count {
        text.push_str(&format!("    case_{n:03}\n"));
    }
    text.push_str(&format!(
        "\ntest result: FAILED. 0 passed; {count} failed; 0 ignored;\nerror: test failed, to rerun pass `--test {binary}`\n"
    ));
    text
}

#[test]
fn final_list_only_failures_have_exact_prefix_and_omission_counts() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for count in [300, 8000] {
        for newline in ["\n", "\r\n"] {
            let raw = list_suite("list_only", count, false).replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn final_list_partial_statuses_deduplicate_only_within_their_binary() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let aliases = [
        "---- leading.rs - doctest (line 7)",
        "  leading.rs - doctest (line 7)",
        "\tleading.rs - doctest (line 7)",
        "trailing ",
        "Running file.rs - doctest (line 7)",
        " Running file.rs - doctest (line 7)",
        "Doc-tests file.rs - doctest (line 7)",
        "test result: FAILED. 0 passed; 99 failed; 0 ignored; - doctest (line 7)",
        "error[E0308]: file.rs - doctest (line 7)",
        "src/x ... test y.rs - doctest (line 7)",
        "src/x ... test y ... test z.rs - doctest (line 7)",
        "y.rs - doctest (line 7)",
        "z.rs - doctest (line 7)",
        "café",
        "cafe\u{301}",
        "Upper::case",
        "upper::case",
    ];
    for newline in ["\n", "\r\n"] {
        for status_prefix in [None, Some(""), Some("parent ... test ")] {
            let mut raw = format!(
                "     Running tests/aliases.rs (target/debug/deps/aliases)\nrunning {} tests\n",
                500 + aliases.len()
            );
            for n in 0..500 {
                raw.push_str(&format!("test filler_{n} ... ok\n"));
            }
            if let Some(prefix) = status_prefix {
                for name in aliases {
                    raw.push_str(&format!("test {prefix}{name} ... FAILED\n"));
                }
            }
            raw.push_str("failures:\n");
            for name in aliases {
                raw.push_str(&format!("    {name}\n"));
            }
            raw.push_str(&format!(
                "\ntest result: FAILED. 500 passed; {} failed; 0 ignored;\n",
                aliases.len()
            ));
            let raw = raw.replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    for raw in [
        include_str!("../fixtures/testsummary/pytest_mixed.txt"),
        include_str!("../fixtures/testsummary/pytest_quiet_mixed.txt"),
        include_str!("../fixtures/testsummary/unittest_mixed.txt"),
        include_str!("../fixtures/testsummary/gradle_junit.txt"),
    ] {
        subset_wave::assert_presentation_bounds(raw);
        subset_wave::assert_presentation_bounds(&format!("{raw}\nfailures:\n    invented\n"));
    }
    for newline in ["\n", "\r\n"] {
        let raw =
            (list_suite("a", 300, true) + &list_suite("b", 300, false)).replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
        let partial = "failures:\n\n    first\n    second\n";
        subset_wave::assert_presentation_bounds(partial);
        let interleaved = "test parent ... test child ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n";
        subset_wave::assert_presentation_bounds(&interleaved.replace('\n', newline));
        let partial_detail = "running 3 tests\ntest first ... FAILED\nfailures:\n\n---- first stdout ----\nthread 'first' panicked at src/lib.rs:3:5:\nrepair first\n\nfailures:\n    first\n    second\n\ntest result: FAILED. 0 passed; 3 failed; 0 ignored;\n";
        subset_wave::assert_presentation_bounds(partial_detail);
        let unfinished = list_suite("first", 1, false) + "failures:\n    case_000\n";
        subset_wave::assert_presentation_bounds(&unfinished);
        let missing_list_report =
            "failures:\n    first\n".to_owned() + &list_suite("second", 1, false);
        subset_wave::assert_presentation_bounds(&missing_list_report);
        let missing_first_report = concat!(
            "     Running tests/first.rs\nrunning 1 test\ntest first ... FAILED\n",
            "     Running tests/second.rs\nrunning 2 tests\ntest second ... FAILED\n",
            "failures:\n\n---- second stdout ----\n",
            "thread 'second' panicked at src/second.rs:7:5:\nrepair second\n\n",
            "failures:\n    second\n    list_only\n\n",
            "test result: FAILED. 0 passed; 2 failed; 0 ignored;\n",
        );
        subset_wave::assert_presentation_bounds(missing_first_report);
    }
}

#[test]
fn non_string_assertion_values_preserve_failure_ownership_and_context() {
    non_string_assertion_values_preserve_failure_ownership_and_context_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn non_string_assertion_values_preserve_failure_ownership_and_context_heavy() {
    non_string_assertion_values_preserve_failure_ownership_and_context_proof(true);
}

fn non_string_assertion_values_preserve_failure_ownership_and_context_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let native_quote = format!("{:?}", '"');
    for value in [
        native_quote.as_str(),
        "'\\\"'",
        "b'\"'",
        "b'\\\"'",
        "['\"', 'x']",
        "('\"', 'x')",
        "Quoted { value: '\"' }",
        "'x'",
        "'猫'",
        "'\\\\'",
        "'\\''",
        "'\\u{22}'",
        "42",
        "true",
        "None",
        "Some('\"')",
        "[1, 2]",
        "Some(\n'\"',\n)",
        "[\n'(',\n'[',\n'{',\n'\"',\n]",
        "Value {\n    left: None,\n    right: 42,\n    nested: [\n        Some('('),\n    ],\n}",
    ] {
        for newline in ["\n", "\r\n"] {
            for &separator in if exhaustive {
                &[" ", "\n", "\n    ", "\n\n"][..]
            } else {
                &["\n    "][..]
            } {
                for &large in if exhaustive {
                    &[false, true][..]
                } else {
                    &[false][..]
                } {
                    let padding = if large {
                        "padding output without another owner or location\n".repeat(3000)
                    } else {
                        String::new()
                    };
                    let stdout = if value.contains('\n') {
                        "ordinary stdout has one unmatched \" quote\n"
                    } else {
                        ""
                    };
                    let raw = format!("     Running tests/characters.rs\nrunning 2 tests\ntest actual ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n  left:{separator}{value}\n{stdout} right:{separator}'x'\n{padding}\n---- sibling stdout ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n").replace('\n', newline);
                    subset_wave::assert_presentation_bounds(&raw);
                }
            }
        }
    }
    let quoted_name = "src/has\"quote.rs - doctest (line 7)";
    for newline in ["\n", "\r\n"] {
        for &separator in if exhaustive {
            &[" ", "\n", "\n    ", "\n\n"][..]
        } else {
            &["\n    "][..]
        } {
            let raw = format!("     Running tests/empty.rs\nrunning 2 tests\ntest actual ... FAILED\ntest {quoted_name} ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n{}  left:{separator}\n right:{separator}\n\n---- {quoted_name} stdout ----\nthread 'main' panicked at src/quoted.rs:9:3:\nrepair quoted name\n\nfailures:\n    actual\n    {quoted_name}\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n", "padding output without another owner or location\n".repeat(3000)).replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
}

#[test]
fn raw_assertion_quotes_keep_locations_and_delimiters_owned() {
    raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn raw_assertion_quotes_keep_locations_and_delimiters_owned_heavy() {
    raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(true);
}

fn raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let printed = "thread 'actual' panicked at src/printed.rs:99:5:\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 99 failed; 0 ignored;\n     Running tests/invented.rs\nrunning 99 tests\ntest invented ... FAILED\nfailures:\n\n---- invented stdout ----\nprinted nested output\n";
    for (opening, closing) in [
        ("", ""),
        ("Some(", ")"),
        ("[", "]"),
        ("Value { field: ", " }"),
        ("Some(\n", "\n)"),
        ("[\n", "\n]"),
        (
            "Value {\n    left: None,\n    right: 42,\n    field: ",
            "\n}",
        ),
        ("Value {\n    nested: [\nSome(\n", "\n),\n],\n}"),
    ] {
        for newline in ["\n", "\r\n"] {
            for prefix in [
                "", "b", "c", "r", "r#", "r###", "br", "br#", "br###", "cr", "cr#", "cr###",
            ] {
                let raw_value = prefix.contains('r');
                let hashes = prefix
                    .trim_start_matches(['b', 'c'])
                    .trim_start_matches('r');
                let interior_quote = if hashes.len() > 1 {
                    "\" lone quote\n\"## insufficient hashes\n"
                } else if !hashes.is_empty() {
                    "\" lone quote\n"
                } else if raw_value {
                    "raw backslash \\\n"
                } else {
                    "\\\" escaped quote\n"
                };
                let tail = if raw_value { "closing\\" } else { "closing" };
                for &separator in if exhaustive {
                    &[" ", "\n", "\n    ", "\n\n"][..]
                } else {
                    &["\n    "][..]
                } {
                    for &large in if exhaustive {
                        &[false, true][..]
                    } else {
                        &[false][..]
                    } {
                        let value = format!(
                            "  left:{separator}{opening}{prefix}\"opening\n{interior_quote}{printed}{tail}\"{hashes}{closing}\n right:{separator}{opening}{prefix}\"expected\"{hashes}{closing}\n"
                        );
                        let padding = if large {
                            "padding output without another owner or location\n".repeat(3000)
                        } else {
                            String::new()
                        };
                        let raw = format!("     Running tests/outer.rs\nrunning 2 tests\ntest actual ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- actual stdout ----\n{value}{padding}thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n\n---- sibling stdout ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n").replace('\n', newline);
                        subset_wave::assert_presentation_bounds(&raw);
                    }
                }
            }
        }
    }
}

#[test]
fn quoted_delimiters_never_change_libtest_owners_or_totals() {
    quoted_delimiters_never_change_libtest_owners_or_totals_proof(false);
}

#[test]
#[ignore = "heavy: exhaustive generated values and padded output"]
fn quoted_delimiters_never_change_libtest_owners_or_totals_heavy() {
    quoted_delimiters_never_change_libtest_owners_or_totals_proof(true);
}

fn quoted_delimiters_never_change_libtest_owners_or_totals_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for native_owners in [
        [
            "src/a ... test shared.rs - doctest (line 7)",
            "src/b ... test shared.rs - doctest (line 7)",
        ],
        [
            "src/a ... test first.rs - doctest (line 7)",
            "src/b ... test second.rs - doctest (line 7)",
        ],
    ] {
        for newline in ["\n", "\r\n"] {
            for separate in [false, true] {
                for &large in if exhaustive {
                    &[false, true][..]
                } else {
                    &[false][..]
                } {
                    let status = |n: usize| format!("test {} ... FAILED\n", native_owners[n]);
                    let detail = |n: usize| {
                        let panic = format!(
                            "thread '{}' panicked at src/native_{n}.rs:7:5:\nrepair native {n}\n",
                            native_owners[n]
                        );
                        format!(
                            "---- {} stdout ----\n{}\n",
                            native_owners[n],
                            panic.repeat(if n == 0 && large { 2000 } else { 1 })
                        )
                    };
                    let raw = if separate {
                    (0..2)
                        .map(|n| {
                            format!(
                                "     Running tests/native_{n}.rs\nrunning 1 test\n{}failures:\n\n{}failures:\n    {}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
                                status(n), detail(n), native_owners[n]
                            )
                        })
                        .collect::<String>()
                } else {
                    format!(
                        "     Running tests/native.rs\nrunning 2 tests\n{}{}failures:\n\n{}{}failures:\n    {}\n    {}\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n",
                        status(0), status(1), detail(0), detail(1), native_owners[0], native_owners[1]
                    )
                }.replace('\n', newline);
                    subset_wave::assert_presentation_bounds(&raw);
                }
            }
        }
    }
    for newline in ["\n", "\r\n"] {
        for reason in [
            "note: test did not panic as expected at src/middle.rs:9:3",
            "Error: Result failure at src/middle.rs:9:3",
        ] {
            let middle = if reason.starts_with("note:") {
                "b - should panic"
            } else {
                "b"
            };
            let first = "thread 'a' panicked at src/first.rs:7:5:\nrepair first\n"
                .repeat(if exhaustive { 2000 } else { 2 });
            let raw = format!(
                "     Running tests/mixed.rs\nrunning 3 tests\ntest a ... FAILED\ntest {middle} ... FAILED\ntest c ... FAILED\nfailures:\n\n---- a stdout ----\n{first}\n---- b stdout ----\n{reason}\n\n---- c stdout ----\nthread 'c' panicked at src/last.rs:11:5:\nrepair last\n\nfailures:\n    a\n    b\n    c\n\ntest result: FAILED. 0 passed; 3 failed; 0 ignored;\n"
            ).replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    for newline in ["\n", "\r\n"] {
        for quoted in [false, true] {
            let printed = "---- parent ... test child stdout ----\nfailures:\n    parent ... test child\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;";
            let value = if quoted {
                format!("  left: \"opening\n{printed}\nclosing\"\n right: \"expected\"")
            } else {
                printed.to_owned()
            };
            let raw = format!(
                "running 1 test\ntest parent ... test child ... FAILED\nfailures:\n\n---- child stdout ----\nthread 'child' panicked at src/child.rs:7:5:\n{value}\n\nfailures:\n    child\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
            ).replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    for owner in [
        "actual",
        "tests::quoted'猫",
        "src/has'quote.rs - doctest (line 7)",
        "src/x' panicked at y.rs - doctest (line 7)",
        "src/x ... test y ... test z.rs - doctest (line 7)",
    ] {
        for pid in ["", " (31415)"] {
            for newline in ["\n", "\r\n"] {
                for &large in if exhaustive {
                    &[false, true][..]
                } else {
                    &[false][..]
                } {
                    let extra = format!(
                        "thread '{owner}'{pid} panicked at src/actual.rs:7:5:\nrepair actual\n"
                    )
                    .repeat(if large { 2000 } else { 0 });
                    let raw = format!(
                    "     Running tests/outer.rs\nrunning 2 tests\ntest {owner} ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- {owner} stdout ----\n\n---- sibling stdout ----\nthread 'sibling' panicked at printed.rs:1:1:\nprinted sibling panic\nthread '{owner}'{pid} panicked at src/actual.rs:7:5:\nrepair actual\n{extra}\n---- sibling stderr ----\nthread 'sibling'{pid} panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    {owner}\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n"
                ).replace('\n', newline);
                    subset_wave::assert_presentation_bounds(&raw);
                }
            }
        }
    }
    for printed in [
        "failures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;",
        "failures:\n    actual\n\ntest result: FAILED. 0 passed; 99 failed; 0 ignored;",
    ] {
        for newline in ["\n", "\r\n"] {
            for &large in if exhaustive {
                &[false, true][..]
            } else {
                &[false][..]
            } {
                for quoted in [false, true] {
                    let message = if quoted {
                        format!("  left: \"opening\n{printed}\nclosing\"\n right: \"expected\"")
                    } else {
                        printed.to_owned()
                    };
                    let panic = "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n";
                    let raw = format!(
                        "     Running tests/outer.rs\nrunning 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n{}{message}\nafter printed message\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--test outer`\n",
                        panic.repeat(if large { 2000 } else { 1 })
                    ).replace('\n', newline);
                    subset_wave::assert_presentation_bounds(&raw);
                }
            }
        }
    }
    let delimiters = [
        "failures:\ntest invented ... FAILED\ntest result: FAILED. 0 passed; 99 failed; 0 ignored;",
        "---- invented stdout ----",
        "---- invented stderr ----",
        "---- invented ----",
        "failures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n\n---- actual stdout ----",
        "failures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\nfailures:\n\n---- actual stdout ----",
        "\n---- sibling stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:",
        "\n---- sibling stderr ----\nthread 'actual' panicked at src/actual.rs:7:5:",
        "\n---- sibling stdout ----\nthread 'sibling' panicked at printed.rs:1:1:\nprinted sibling panic",
        "\n---- sibling stderr ----\nthread 'sibling' panicked at printed.rs:1:1:\nprinted sibling panic",
        "\n---- sibling stdout ----\n     Running tests/invented.rs (target/debug/deps/invented)",
        "\n---- sibling stderr ----\n     Running tests/invented.rs (target/debug/deps/invented)",
        "\n---- sibling ----\n     Running tests/invented.rs (target/debug/deps/invented)",
        "\n---- sibling stdout ----\n   Doc-tests invented",
        "\n---- sibling stderr ----\n   Doc-tests invented",
        "\n---- sibling ----\n   Doc-tests invented",
        "\n---- sibling stdout ----\nrunning 99 tests",
        "\n---- sibling stderr ----\nrunning 99 tests",
        "\n---- sibling ----\nrunning 99 tests",
        "thread 'actual' panicked at printed.rs:99:5:\nquoted owner location",
        "  left:\n    42\n    \"ordinary stdout with no closing quote",
        "test invented ... FAILED",
        "test invented ... ok",
        "test invented ... ignored",
        "test result: FAILED. 0 passed; 99 failed; 0 ignored;",
        "running 99 tests",
        "running 1 test",
        "     Running tests/invented.rs (target/debug/deps/invented)",
        "   Doc-tests invented",
        "error: test failed, to rerun pass `--test invented`",
        "error[E0308]: quoted error\n  --> printed.rs:99:9",
        "failures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;",
        "failures:\n    invented\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--test invented`",
        "     Running tests/invented.rs\nrunning 1 test\ntest invented ... FAILED\nfailures:\n\n---- invented stdout ----\nnested data\nfailures:\n    invented\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;",
        // Even a real sibling's header/list is data within a quoted value.
        "---- sibling stdout ----\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;",
    ];
    for delimiter in delimiters {
        for quoted in [false, true] {
            if !quoted && delimiter.starts_with("---- sibling") {
                continue;
            }
            if !quoted && delimiter.starts_with("thread 'actual'") {
                continue;
            }
            if quoted && delimiter.starts_with("  left:\n    42") {
                continue;
            }
            for label_separator in [" ", "\n", "\n    ", "\n\n    "] {
                if !quoted && label_separator != " " {
                    continue;
                }
                for newline in ["\n", "\r\n"] {
                    for &large in if exhaustive {
                        &[false, true][..]
                    } else {
                        &[false][..]
                    } {
                        for statuses in [false, true] {
                            let printed = if quoted {
                                format!(
                                    "  left:{label_separator}\"opening\\\"\n{delimiter}\nclosing\"\n right:{label_separator}\"expected\""
                                )
                            } else {
                                delimiter.to_owned()
                            };
                            let extra = if large {
                                "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n"
                                    .repeat(if exhaustive { 2000 } else { 2 })
                            } else {
                                String::new()
                            };
                            let raw = format!(
                        "     Running tests/outer.rs (target/debug/deps/outer)\nrunning 2 tests\ntest actual ... FAILED\ntest sibling ... FAILED\nfailures:\n\n---- actual stdout ----\n{printed}\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n{extra}\n---- sibling stderr ----\nthread 'sibling' panicked at src/sibling.rs:9:3:\nrepair sibling\n\nfailures:\n    actual\n    sibling\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\nerror: test failed, to rerun pass `--test outer`\n"
                    ).replace("test actual ... FAILED\ntest sibling ... FAILED\n", if statuses { "test actual ... FAILED\ntest sibling ... FAILED\n" } else { "" }).replace('\n', newline);
                            subset_wave::assert_presentation_bounds(&raw);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn compact_duplicate_names_keep_their_adjacent_binary_and_location() {
    compact_duplicate_names_keep_their_adjacent_binary_and_location_proof(false);
}
#[test]
#[ignore = "heavy: exhaustive nested transcripts and padded output"]
fn compact_duplicate_names_keep_their_adjacent_binary_and_location_heavy() {
    compact_duplicate_names_keep_their_adjacent_binary_and_location_proof(true);
}
fn compact_duplicate_names_keep_their_adjacent_binary_and_location_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let suite = |binary: &str, location: usize, name: &str| {
        let body =
            format!("thread '{name}' panicked at src/{binary}.rs:{location}:5:\nrepair {binary}\n")
                .repeat(if binary == "a" && exhaustive { 2000 } else { 1 });
        format!(
            "     Running tests/{binary}.rs (target/debug/deps/{binary})\nrunning 1 test\ntest {name} ... FAILED\nfailures:\n\n---- {name} stdout ----\n{body}\nfailures:\n    {name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
        )
    };
    for first_name in ["same", "src/a ... test shared.rs - doctest (line 7)"] {
        let different = if first_name == "same" {
            "different"
        } else {
            "src/b ... test other.rs - doctest (line 7)"
        };
        for second in [first_name, different] {
            for missing_tally in [false, true] {
                for missing_last_footer in [false, true] {
                    for headerless in [false, true] {
                        for newline in ["\n", "\r\n"] {
                            let mut first = suite("a", 7, first_name);
                            if missing_tally {
                                first = first.replace(
                                    "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
                                    "",
                                );
                            }
                            let mut next = suite("b", 9, second);
                            if missing_last_footer {
                                next.truncate(next.rfind("\nfailures:\n").expect("final footer"));
                            }
                            if headerless {
                                next = next.replacen(
                                    "     Running tests/b.rs (target/debug/deps/b)\n",
                                    "",
                                    1,
                                );
                            }
                            let raw = (first + &next).replace('\n', newline);
                            subset_wave::assert_presentation_bounds(&raw);
                        }
                    }
                }
            }
        }
    }
    let single_report_suite = |binary: &str, names: &[&str]| {
        let mut raw = format!(
            "     Running tests/{binary}.rs (target/debug/deps/{binary})\nrunning {} tests\n",
            names.len()
        );
        for name in names {
            raw.push_str(&format!("test {name} ... FAILED\n"));
        }
        raw.push_str("\nfailures:\n\n");
        for name in names {
            raw.push_str(&format!("---- {name} stdout ----\n"));
            for row in 0..if exhaustive { 2000 } else { 2 } {
                raw.push_str(&format!("ordinary captured line {row} in {binary}\n"));
            }
            raw.push_str(&format!(
                "\nthread '{name}' panicked at src/{binary}.rs:7:5:\nrepair {binary} {name}\n\n"
            ));
        }
        raw.push_str("\nfailures:\n");
        for name in names {
            raw.push_str(&format!("    {name}\n"));
        }
        raw.push_str(&format!(
            "\ntest result: FAILED. 0 passed; {} failed; 0 ignored;\n",
            names.len()
        ));
        raw
    };
    for second_names in [&["different"][..], &["actual", "sibling"][..]] {
        for newline in ["\n", "\r\n"] {
            let raw = (single_report_suite("a", &["actual"])
                + &single_report_suite("b", second_names))
                .replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    let banner = "     Running unittests src/lib.rs (target/debug/deps/shared-0123456789abcdef)";
    let invocation = |name: &str| {
        let suite = single_report_suite("shared", &[name]).replace(
            "     Running tests/shared.rs (target/debug/deps/shared)",
            banner,
        );
        format!(
            "    Finished `test` profile [unoptimized] target(s) in 0.00s\n{suite}error: test failed, to rerun pass `--lib`\n"
        )
    };
    for newline in ["\n", "\r\n"] {
        let raw = (invocation("alpha") + &invocation("beta")).replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn nested_transcripts_return_to_the_outer_failure_footer() {
    nested_transcripts_return_to_the_outer_failure_footer_proof(false);
}
#[test]
#[ignore = "heavy: exhaustive nested transcripts and padded output"]
fn nested_transcripts_return_to_the_outer_failure_footer_heavy() {
    nested_transcripts_return_to_the_outer_failure_footer_proof(true);
}
fn nested_transcripts_return_to_the_outer_failure_footer_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for newline in ["\n", "\r\n"] {
        for quoted in [false, true] {
            for &repeats in if exhaustive { &[1, 2000][..] } else { &[1][..] } {
                for statuses in [false, true] {
                    let nested_names: &[&str] = if quoted {
                        &["actual", "invented"]
                    } else {
                        &["invented"]
                    };
                    for nested_name in nested_names {
                        for banner in ["     Running tests/printed.rs", "   Doc-tests printed"] {
                            for kind in ["failure", "partial", "passing"] {
                                let nested = if kind == "passing" {
                                    format!(
                                        "{banner}\nrunning 99 tests\ntest {nested_name} ... ok\ntest result: ok. 99 passed; 0 failed; 0 ignored;\n"
                                    )
                                } else {
                                    let footer = if kind == "failure" {
                                        format!("failures:\n    {nested_name}\n\n")
                                    } else {
                                        String::new()
                                    };
                                    format!(
                                        "{banner}\nrunning 99 tests\ntest {nested_name} ... FAILED\nfailures:\n\n---- {nested_name} stdout ----\nthread '{nested_name}' panicked at printed.rs:99:5:\nprinted nested data\n\n{footer}test result: FAILED. 0 passed; 99 failed; 0 ignored;\n"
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
                                let mut raw =
                                    "     Running tests/outer.rs\nrunning 301 tests\n".to_owned();
                                for n in 0..300 {
                                    raw.push_str(&format!("test pass_{n:03} ... ok\n"));
                                }
                                if statuses {
                                    raw.push_str("test actual ... FAILED\n");
                                }
                                raw.push_str(&format!("failures:\n\n---- actual stdout ----\n{}{value}after printed transcript\n\nfailures:\n    actual\n\ntest result: FAILED. 300 passed; 1 failed; 0 ignored;\n", "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n".repeat(repeats)));
                                let raw = raw.replace('\n', newline);
                                subset_wave::assert_presentation_bounds(&raw);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn returning_footer_detection_keeps_independent_binary_inventories() {
    returning_footer_detection_keeps_independent_binary_inventories_proof(false);
}
#[test]
#[ignore = "heavy: exhaustive nested transcripts and padded output"]
fn returning_footer_detection_keeps_independent_binary_inventories_heavy() {
    returning_footer_detection_keeps_independent_binary_inventories_proof(true);
}
fn returning_footer_detection_keeps_independent_binary_inventories_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for newline in ["\n", "\r\n"] {
        for second_name in ["shared", "second"] {
            for opening in [
                "headered",
                "count",
                "status",
                "detail",
                "bare-detail",
                "list-only",
            ] {
                let first = "     Running tests/first.rs\nrunning 1 test\ntest shared ... FAILED\nfailures:\n\n---- shared stdout ----\nthread 'shared' panicked at src/first.rs:7:5:\nrepair first\n\nfailures:\n    shared\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n";
                let headered = matches!(opening, "headered" | "list-only");
                let mut second = if headered {
                    "     Running tests/second.rs\n".to_owned()
                } else {
                    String::new()
                };
                if matches!(opening, "headered" | "count") {
                    second.push_str("running 1 test\n");
                }
                if matches!(opening, "headered" | "count" | "status") {
                    second.push_str(&format!("test {second_name} ... FAILED\n"));
                }
                if opening != "list-only" {
                    let detail_opening = if opening == "bare-detail" {
                        ""
                    } else {
                        "failures:\n\n"
                    };
                    second.push_str(&format!("{detail_opening}---- {second_name} stdout ----\nthread '{second_name}' panicked at src/second.rs:9:3:\nrepair second\n\n"));
                }
                second.push_str(&format!("failures:\n    {second_name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"));
                let raw = (first.to_owned() + &second).replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }
    for newline in ["\n", "\r\n"] {
        for first_nested in [false, true] {
            for second_name in ["shared", "second"] {
                let suite = |binary: &str, name: &str, nested: bool| {
                    let printed = if nested {
                        format!(
                            "failures:\n    {name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n     Running tests/printed.rs\nrunning 1 test\ntest invented ... FAILED\nfailures:\n\n---- invented stdout ----\nthread 'invented' panicked at printed.rs:99:5:\nprinted nested data\n\nfailures:\n    invented\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "     Running tests/{binary}.rs\nrunning 1 test\ntest {name} ... FAILED\nfailures:\n\n---- {name} stdout ----\nthread '{name}' panicked at src/{binary}.rs:7:5:\n{printed}after printed data\n\nfailures:\n    {name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"
                    )
                };
                let raw = (suite("first", "shared", first_nested)
                    + &suite("second", second_name, true))
                    .replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
                if second_name == "shared" {
                    continue;
                }
            }
        }
    }
    for newline in ["\n", "\r\n"] {
        for second_name in ["shared", "second"] {
            for captured in [false, true] {
                let mut raw = "     Running tests/first.rs\nrunning 1 test\ntest shared ... FAILED\nfailures:\n\n---- shared stdout ----\nthread 'shared' panicked at src/first.rs:7:5:\nrepair first\n\nfailures:\n    shared\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n     Running tests/second.rs\nrunning 1 test\n".to_owned();
                if captured {
                    raw.push_str(&format!("test {second_name} ... FAILED\nfailures:\n\n---- {second_name} stdout ----\n"));
                }
                raw.push_str(
                    "thread 'shared' panicked at src/second.rs:9:3:\nError: worker join failed\n",
                );
                if !captured {
                    raw.push_str(&format!("test {second_name} ... FAILED\n"));
                }
                raw.push_str(&format!("\nfailures:\n    {second_name}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n"));
                let raw = raw.replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }
    for newline in ["\n", "\r\n"] {
        for (first_name, diagnostic) in [
            ("shared", "thread 'shared' panicked at src/first.rs:7:5:"),
            ("shared", "Error: Result failure at src/first.rs:7:5:"),
            (
                "shared - should panic",
                "note: test did not panic as expected at src/first.rs:7:5:",
            ),
            (
                "src/native.rs - doctest (line 7)",
                "thread 'main' panicked at src/first.rs:7:5:",
            ),
        ] {
            let key = first_name
                .strip_suffix(" - should panic")
                .unwrap_or(first_name);
            for &repeats in if exhaustive { &[1, 2000][..] } else { &[1][..] } {
                let raw = format!("     Running tests/first.rs\nrunning 1 test\ntest {first_name} ... FAILED\nfailures:\n\n---- {key} stdout ----\n{}\nfailures:\n    {key}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n---- {key} stdout ----\nthread '{key}' panicked at src/second.rs:9:3:\nrepair second\n\nfailures:\n    {key}\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n", format!("{diagnostic}\nrepair first\n").repeat(repeats)).replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }
}

#[test]
fn incomplete_printed_suites_cannot_detach_the_owning_panic() {
    incomplete_printed_suites_cannot_detach_the_owning_panic_proof(false);
}
#[test]
#[ignore = "heavy: exhaustive nested transcripts and padded output"]
fn incomplete_printed_suites_cannot_detach_the_owning_panic_heavy() {
    incomplete_printed_suites_cannot_detach_the_owning_panic_proof(true);
}
fn incomplete_printed_suites_cannot_detach_the_owning_panic_proof(exhaustive: bool) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for newline in ["\n", "\r\n"] {
        for quoted in [false, true] {
            for &repeats in if exhaustive { &[1, 2000][..] } else { &[1][..] } {
                for statuses in [false, true] {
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
                            let mut raw =
                                "     Running tests/outer.rs\nrunning 301 tests\n".to_owned();
                            for n in 0..300 {
                                raw.push_str(&format!("test pass_{n:03} ... ok\n"));
                            }
                            if statuses {
                                raw.push_str("test actual ... FAILED\n");
                            }
                            raw.push_str(&format!("failures:\n\n---- actual stdout ----\n{value}{}\nfailures:\n    actual\n\ntest result: FAILED. 300 passed; 1 failed; 0 ignored;\n", "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n".repeat(repeats)));
                            let raw = raw.replace('\n', newline);
                            subset_wave::assert_presentation_bounds(&raw);
                            if repeats > 1 {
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
