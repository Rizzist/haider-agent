These raw files are byte-preserved Cargo test captures for the printed test output ownership regressions. The adjacent attributes preserve LF and CRLF independently.

The 20 `extension-` modes (40 files) come unchanged from Astra r2, candidate 6e87ef96bce1d7cff2bf26ae665559e0ac576c01, in state/evidence/973-output-reducers/16-astra-r2/logs. The source and capture driver are retained in that evidence directory; SHA-256 copies are in round 15 evidence.

The `sibling-` modes are real Cargo runs of the same one-test crate, extended for doctest trailers, alternate process exits, repeated stderr headers, indented Error text, embedded should-panic text, and plain compiler error/warning examples. Round 15 evidence retains the crate source, commands, exits and hashes. Cargo exits 101 intentionally in every mode. Each crate has one real failure, actual, with 0 passed / 1 failed / 0 ignored.

Negative controls from Astra are early-error-sibling, early-error-quoted, ordinary, ordinary-large, early-error-incomplete, panic-body-quoted and panic-body-banner-only, in both line endings. The tests verify the summary and the test_run, foreground and background views, including the real location and repair text, and no compiler count from printed text.
