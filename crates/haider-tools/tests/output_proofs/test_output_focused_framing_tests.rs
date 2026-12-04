#![allow(clippy::expect_used, clippy::unwrap_used)]
use crate::subset_wave;

mod focused_mutation_checks {
    use super::subset_wave;

    fn large_control(kind: &str) {
        for newline in ["\n", "\r\n"] {
            let value = if kind.contains("non_string") {
                "  left: Some('\"')\n right: None\n"
            } else {
                "  left: r###\"opening\n---- printed stdout ----\nfailures:\n    printed\nclosing\"###\n right: r###\"expected\"###\n"
            };
            let raw = format!("running 1 test\ntest actual ... FAILED\nfailures:\n---- actual stdout ----\n{value}{}thread 'actual' panicked at actual.rs:7:5:\nREPAIR_LARGE_CONTROL\nfailures:\n    actual\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n", "padding without another boundary\n".repeat(4000)).replace('\n', newline);
            subset_wave::assert_presentation_bounds(&raw);
        }
    }

    #[test]
    fn focused_raw_assertion_quotes_keep_locations_and_delimiters_owned() {
        focused_raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(false);
        large_control("focused_raw_assertion_quotes_keep_locations_and_delimiters_owned");
    }
    #[test]
    #[ignore = "heavy: focused padded framing combinations"]
    fn focused_raw_assertion_quotes_keep_locations_and_delimiters_owned_heavy() {
        focused_raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(true);
    }
    fn focused_raw_assertion_quotes_keep_locations_and_delimiters_owned_proof(exhaustive: bool) {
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
                {
                    let prefix = "r###";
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
                    {
                        let separator = "\n    ";
                        {
                            let large = true;
                            let value = format!(
                                "  left:{separator}{opening}{prefix}\"opening\n{interior_quote}{printed}{tail}\"{hashes}{closing}\n right:{separator}{opening}{prefix}\"expected\"{hashes}{closing}\n"
                            );
                            let padding = if large {
                                "padding output without another owner or location\n"
                                    .repeat(if exhaustive { 3000 } else { 2 })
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
    fn focused_non_string_assertion_values_preserve_failure_ownership_and_context() {
        focused_non_string_assertion_values_preserve_failure_ownership_and_context_proof(false);
        large_control("focused_non_string_assertion_values_preserve_failure_ownership_and_context");
    }
    #[test]
    #[ignore = "heavy: focused padded framing combinations"]
    fn focused_non_string_assertion_values_preserve_failure_ownership_and_context_heavy() {
        focused_non_string_assertion_values_preserve_failure_ownership_and_context_proof(true);
    }
    fn focused_non_string_assertion_values_preserve_failure_ownership_and_context_proof(
        exhaustive: bool,
    ) {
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
                {
                    let separator = "\n    ";
                    {
                        let large = true;
                        let padding = if large {
                            "padding output without another owner or location\n"
                                .repeat(if exhaustive { 3000 } else { 2 })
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
            {
                let separator = "\n    ";
                let raw = format!("     Running tests/empty.rs\nrunning 2 tests\ntest actual ... FAILED\ntest {quoted_name} ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n{}  left:{separator}\n right:{separator}\n\n---- {quoted_name} stdout ----\nthread 'main' panicked at src/quoted.rs:9:3:\nrepair quoted name\n\nfailures:\n    actual\n    {quoted_name}\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored;\n", "padding output without another owner or location\n".repeat(if exhaustive { 3000 } else { 2 })).replace('\n', newline);
                subset_wave::assert_presentation_bounds(&raw);
            }
        }
    }

    #[test]
    fn focused_quoted_delimiters_never_change_libtest_owners_or_totals() {
        focused_quoted_delimiters_never_change_libtest_owners_or_totals_proof(false);
        large_control("focused_quoted_delimiters_never_change_libtest_owners_or_totals");
    }
    #[test]
    #[ignore = "heavy: focused padded framing combinations"]
    fn focused_quoted_delimiters_never_change_libtest_owners_or_totals_heavy() {
        focused_quoted_delimiters_never_change_libtest_owners_or_totals_proof(true);
    }
    fn focused_quoted_delimiters_never_change_libtest_owners_or_totals_proof(exhaustive: bool) {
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
                    {
                        let large = true;
                        let status = |n: usize| format!("test {} ... FAILED\n", native_owners[n]);
                        let detail = |n: usize| {
                            let panic = format!(
                                "thread '{}' panicked at src/native_{n}.rs:7:5:\nrepair native {n}\n",
                                native_owners[n]
                            );
                            format!(
                                "---- {} stdout ----\n{}\n",
                                native_owners[n],
                                panic.repeat(if n == 0 && large {
                                    if exhaustive { 2000 } else { 2 }
                                } else {
                                    1
                                })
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
                let first = "thread 'a' panicked at src/first.rs:7:5:\nrepair first\n".repeat(
                    if exhaustive {
                        if exhaustive { 2000 } else { 2 }
                    } else {
                        2
                    },
                );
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
                    {
                        let large = true;
                        let extra = format!(
                            "thread '{owner}'{pid} panicked at src/actual.rs:7:5:\nrepair actual\n"
                        )
                        .repeat(if large {
                            if exhaustive { 2000 } else { 2 }
                        } else {
                            0
                        });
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
                {
                    let large = true;
                    for quoted in [false, true] {
                        let message = if quoted {
                            format!("  left: \"opening\n{printed}\nclosing\"\n right: \"expected\"")
                        } else {
                            printed.to_owned()
                        };
                        let panic =
                            "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n";
                        let raw = format!(
                        "     Running tests/outer.rs\nrunning 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\n{}{message}\nafter printed message\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--test outer`\n",
                        panic.repeat(if large { if exhaustive { 2000 } else { 2 } } else { 1 })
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
                {
                    let label_separator = "\n    ";
                    if !quoted && label_separator != " " {
                        continue;
                    }
                    for newline in ["\n", "\r\n"] {
                        {
                            let large = true;
                            {
                                let statuses = true;
                                let printed = if quoted {
                                    format!(
                                        "  left:{label_separator}\"opening\\\"\n{delimiter}\nclosing\"\n right:{label_separator}\"expected\""
                                    )
                                } else {
                                    delimiter.to_owned()
                                };
                                let extra = if large {
                                    "thread 'actual' panicked at src/actual.rs:7:5:\nrepair actual\n"
                                    .repeat(if exhaustive { if exhaustive { 2000 } else { 2 } } else { 2 })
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
}
