# wave-973 integration into 973-limit-wait

Parents: `8e73f3bc8badcf3ba502cc5e0f8c8db4303df30b` and `a8b218079422dd0a70c6997a56fc6a4f5d4b051f`.

| Conflicting hunk | Resolution and preserved intent |
| --- | --- |
| core runtime_tests.rs, appended test bodies | Close the final usage-wait test, retain all wait/continuation tests, then retain the upstream orphan-server-result activity test. The final shared brace closes that test. Preserve additive activity fields on earlier ToolCall fixtures. |
| daemon connection_tests.rs, legacy fleet fixture | Retain limit_wait: None and upstream populated identity metrics, current activity and activity history, so the legacy capability filter is tested with all new fields. |
| session_hub/rpc.rs, FleetChildTruth construction | Populate limit_wait, metrics and activity from the same journal reduction. Keep both additive FleetChildTruth/FleetFlatNode fields and both wire projections. |
| tui fleet.rs, chip projection | Reuse upstream's computed state (also used to suppress terminal activity), retain limit_wait: None for chip-only snapshots, and keep typed activity/current history. |
| event-schema-changelog.md, new 973 sections | Retain the usage-window parking contract and the complete upstream activity/downgrade/CLI contract sections. |
| test-baseline.txt | Re-derive from the final merged source with xtask test-count --update. Counts and command receipt are in round-seven evidence. |

Round-seven account wait/publication fixes and credit-hint corrections are documented in the evidence result. No new approval flow or persisted format is introduced.

Compiler-discovered semantic follow-up: `actor_limit_wait.rs` now drains upstream `ServerCall` records and passes each complete record to `commit_server_tool_row`. This preserves typed activity provenance while the failed completion status prevents an interrupted call from being counted as successful activity. The initial compile error and repaired check remain in the round-seven gate ledger.

The native server-tool wait fixture also supplies `activity: None`, matching the upstream additive provider event shape without inventing activity for the interrupted test call.

Verification follow-up: declare `account_wait_consistency_tests` directly from `accounts.rs` under `cfg(test)` and share its account test helpers with `pub(super)`. This preserves the test bodies and ledger count while satisfying the existing reachability check; the check itself is unchanged.

Round-eight integration: repair parent `8d3548847ad31562e3f9eb38c425206ba58033c2` and fresh `origin/wave-973` `56e4a29a3bfa58f422f705302b28b0a15648531b`. The only conflicting file was `test-baseline.txt`; the merged source contains 6843 static test markers under xtask's existing counting rule. The final exact-candidate xtask test-count gate confirms this count. All other files merged automatically; usage recovery, account confirmation and upstream intent are retained. No persisted format is changed.

Round-eight compiler follow-up: the upstream auto-spawn readiness helper now returns `ObservedRun` and returns stdout to the launcher's shared EOF capture. Update the lane's retained quota-linger test to that API and remove its obsolete observer-thread join. Its quota park, launcher-exit, daemon survival and final completion assertions remain intact. The other two helper callers already use the new API.

# Wave 973 merge resolution

The round 9 merge integrates `a8b218079422dd0a70c6997a56fc6a4f5d4b051f` into the terminal UI lane based on `a97534c62a6005545df9796db68a475a14fc9ffd`.

In `session::chip_apply`, the envelope remains authoritative for the event timestamp and activity provenance, including replay, background and parked branch routes. The lane's question creation and matching answer/close updates remain before transcript reduction, so the previous open menu can still be matched. Neither side's behavior is discarded.

The keyboard input tests now construct real child envelopes instead of passing bare timestamps to the changed API. The baseline was re-derived as **6,950 tests** with `cargo run --locked -p xtask -- test-count --update` on the resolved tree. It is checked again on the committed merged candidate.

Round 9 also repairs visible child question input ownership, retires old keyboard input after accepted external editor writes, carries remote connection attempt identity through request/reply mapping and keyboard input handling, and conditions paste-specific decoder tests on the paste feature. The pre-existing overlay text observation F4 is deferred to lane 974 as instructed.

The continuation also integrates fresh wave `b3aeb633b9f24c51d07cb901bb532ad907b71782` after its file-lock and CLI lifecycle updates. The only new conflict is the shared stress-case catalog: retain all thirty appended wave rows and this lane's `tui-frame-publication` row, preserving the six-column format and unique case IDs. Place the frame-publication row with the existing TUI cases so future wave additions at the end do not conflict with this lane's appended row. The TUI repair code remains unchanged. The test baseline was re-derived as **6986 tests** from this integrated source before committing.

The next continuation integrates wave `56e4a29a3bfa58f422f705302b28b0a15648531b`. Its only additions since the prior merged wave are macOS installer identity checks and their Python tests. The sole merge conflict is the shared baseline; xtask re-derived it as **6986 tests** on the integrated tree. All Rust sources, Cargo manifests, Cargo.lock, vendor sources and Rust test drivers remain byte-identical to `6da30807`; source equivalence and evidence reuse are recorded with the continuation receipts.

Round-nine usage-wait integration merges `6fa2a72d4199b798834cee2d72c5fd2767a6373b`. Retain both resolution histories, both appended RPC tests (headless usage-wait vocabulary and shell setup codecs), and recompute the combined test baseline with xtask. Route publication uses the existing additive route fact and guarded selection epoch; no persisted format changes.

The round-nine combined baseline was re-derived by `cargo run --locked --offline -p xtask -- test-count --update` as **7215**. Both appended RPC tests remain independently attributed. Live refresh now commits the actual resolved route through the existing selection/epoch guard before returning the adapter and shares that admitted epoch with subsequent ordinary rotations.
