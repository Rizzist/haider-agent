These raw files are byte-preserved Cargo test captures for the printed test output ownership regressions. The adjacent attributes preserve LF and CRLF independently.

The 20 `extension-` modes (40 files) come unchanged from Astra r2, candidate 6e87ef96bce1d7cff2bf26ae665559e0ac576c01, in state/evidence/973-output-reducers/16-astra-r2/logs. The source and capture driver are retained in that evidence directory; SHA-256 copies are in round 15 evidence.

The `sibling-` modes are real Cargo runs of the same one-test crate, extended for doctest trailers, alternate process exits, repeated stderr headers, indented Error text, embedded should-panic text, and plain compiler error/warning examples. Round 15 evidence retains the crate source, commands, exits and hashes. Cargo exits 101 intentionally in every mode. Each crate has one real failure, actual, with 0 passed / 1 failed / 0 ignored.

Negative controls from Astra are early-error-sibling, early-error-quoted, ordinary, ordinary-large, early-error-incomplete, panic-body-quoted and panic-body-banner-only, in both line endings. The tests verify the summary and the test_run, foreground and background views, including the real location and repair text, and no compiler count from printed text.

Four additional real Cargo modes print a complete matching-name failure list and tally before a repeated header, including a compiler example after that false footer. All eight LF/CRLF files (`footer-`) failed the first r15 candidate a999cf84, which reported two failures for one actual test. The frozen raw captures, crate source and unchanged Astra probe are retained in round 15 evidence.

The `grid-*` captures add 32 real Cargo modes (64 LF/CRLF files): early error, named panic, panic message, and large compiler examples; each combines a footer before/after a printed banner, same/different Cargo target kinds, and default/quiet Cargo output. Source, commands, hashes and all four public views are in the round-15 evidence.
