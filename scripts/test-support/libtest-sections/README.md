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

The check requires the complete candidate summary to equal the wave summary:
counts, ordered failure names and every per-owner report byte, including
locations and messages. It checks foreground, digest and public output caps,
and preserves wave report lines when a capture fits every view. Negative
controls reject changed counts, invented owners, moved reports, cap overflow
and lost report text. This deliberately retains the wave's attribution
limitations; improved owner assignment belongs to 974.

Failures save raw captures and both observations. The result records counts
and mode coverage. Optional final arguments bound the failure count, allowing
separate build-slot batches.

The corresponding durable Astra capture assertions are in
`crates/haider-tools/tests/test_output_libtest_section_tests.rs`.
