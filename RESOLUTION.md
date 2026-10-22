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
