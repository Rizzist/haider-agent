Ordinary libtest differential

`capture.rs.txt` is a real libtest harness with panic, Result, missing-panic and
expected-substring-mismatch failures at each of five positions, plus three
passing tests that emit output. `differential.py` selects every 2–5-failure
ordering (1,360 orders) and all combinations of quiet, show-output, nocapture
and stdout/stderr (16 modes). It alternates LF and CRLF replays.

Compile the fixture template with `rustc --test --crate-name ordinary_libtest_capture`. Compile `observe.rs` against each
revision's haider-tools and serde_json libraries, using private target folders
and a build-slot ticket. Then run:

    python3 scripts/test-support/libtest-sections/differential.py \
      capture wave-observer candidate-observer evidence-dir

The check compares failure names and each owner's wave-retained report text
and location in the summary, foreground, digest and public test_run view.
Passing tests must never become failures. The full raw-output fallback cannot
satisfy the owner-specific view assertions. Failures save raw captures and both
observations; the result records counts and mode coverage. Optional final
arguments bound the failure count, allowing separate build-slot batches.

The corresponding durable Astra capture assertions are in
`crates/haider-tools/tests/test_output_libtest_section_tests.rs`.
