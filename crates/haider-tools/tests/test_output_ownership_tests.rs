#![allow(clippy::expect_used)]
#[path = "support/subset_wave.rs"]
mod subset_wave;

fn check_expected(raw: &str, _label: &str, _unknown_counts: bool, _possible: Option<usize>) {
    subset_wave::assert_presentation_bounds(raw);
}

// Each file is an unedited real Cargo capture from Astra's synthetic crate.
// Keep LF and CRLF independently so line-ending changes cannot hide a defect.
macro_rules! capture {
    ($name:ident, $mode:literal, $unknown:literal) => {
        capture!($name, $mode, $unknown, None);
    };
    ($name:ident, $mode:literal, $unknown:literal, $possible:expr) => {
        #[test]
        fn $name() {
            let _fixture_comparisons = subset_wave::FixtureGuard::new();
            check_expected(
                include_str!(concat!("fixtures/test_output_ownership/", $mode, ".raw")),
                $mode,
                $unknown,
                $possible,
            );
            check_expected(
                include_str!(concat!(
                    "fixtures/test_output_ownership/",
                    $mode,
                    ".crlf.raw"
                )),
                concat!($mode, " CRLF"),
                $unknown,
                $possible,
            );
        }
    };
}
capture!(printed_abort_stdout, "complete", false, Some(1));
capture!(printed_abort_doctests, "complete-doc", false, Some(1));
capture!(printed_abort_stderr, "complete-stderr", false, Some(1));
capture!(printed_abort_large, "complete-large", false, Some(1));
capture!(printed_abort_banner, "complete-banner-only", false, Some(0));
capture!(
    printed_abort_banner_large,
    "complete-banner-only-large",
    false,
    Some(0)
);
capture!(printed_abort_container, "container", false, Some(1));
capture!(printed_compiler_plain, "compiler-large", false);
capture!(printed_compiler_quoted, "compiler-quoted-large", false);
capture!(ordinary_output_control, "control", false);
capture!(incomplete_trailer_control, "incomplete", false, Some(1));
capture!(quoted_trailer_control, "quoted", false, Some(1));
capture!(unmatched_quote_control, "unclosed-quote", true);
capture!(unmatched_quote_large_control, "unclosed-quote-large", true);

#[test]
fn printed_trailers_without_a_later_named_panic_keep_the_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = include_str!("fixtures/test_output_ownership/complete.raw");
    for newline in ["\n", "\r\n"] {
        for message in [
            "Error: repair returned by the test",
            "test did not panic as expected",
        ] {
            let raw = raw
                .lines()
                .map(|line| {
                    if line.starts_with("thread 'actual'")
                        && line.contains("panicked at src/lib.rs:26:5:")
                    {
                        format!("{message} at src/lib.rs:26:5:")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            check_expected(&raw.replace('\n', newline), message, false, Some(1));
        }
    }
}

#[test]
fn printed_abort_and_nested_detail_headers_keep_the_pending_owner() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = include_str!("fixtures/test_output_ownership/complete.raw");
    for newline in ["\n", "\r\n"] {
        for name in ["actual", "invented"] {
            for summary in [
                "",
                "\nfailures:\n    invented\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
            ] {
                let nested = format!(
                    "test invented ... FAILED\n\nfailures:\n\n---- {name} stdout ----\nprinted nested test output\n{summary}"
                );
                let raw = raw.replace("test invented ... FAILED\n", &nested);
                check_expected(
                    &raw.replace('\n', newline),
                    name,
                    false,
                    Some(if name == "actual" { 2 } else { 1 }),
                );
            }
        }
    }
}

#[test]
fn interrupted_binary_can_be_followed_by_final_list_only_failures() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    for newline in ["\n", "\r\n"] {
        let raw = concat!(
            "     Running tests/first.rs\nrunning 1 test\ntest first ... FAILED\n",
            "failures:\n\n---- first stdout ----\nthread 'first' panicked at src/first.rs:7:5:\nrepair first\n",
            "error: test failed, to rerun pass `--test first`\n\nCaused by:\n",
            "  process didn't exit successfully: `target/debug/deps/first` (signal: 9, SIGKILL: kill)\n",
            "     Running tests/second.rs\nrunning 1 test\nfailures:\n    second\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;\n",
        ).replace('\n', newline);
        subset_wave::assert_presentation_bounds(&raw);
    }
}
