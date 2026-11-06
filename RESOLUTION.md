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

---

# Wave 973 integration, Sol round 16

Merged `origin/wave-973` at `a8b218079422dd0a70c6997a56fc6a4f5d4b051f` into the model list fixes lane.

`crates/haider-daemon/src/android_runtime_tests.rs` conflicted because the lane had repaired the recovered-checkpoint fixture's effect history while the wave had extracted that fixture into `checkpoint_test_support.rs`. The shared helper already includes the same ordered Intent → Authorized → Dispatched → Outcome → CheckpointRecorded history, and asserts that the checkpoint is indexed. The resolution uses that shared helper and removes the duplicate local definition. It retains the lane's recovered Android RPC assertions for allowed paths, outside/reserved paths, worker generation, undo, redo, and rollback, along with the wave's general support for creation/write/deletion fixtures and durable postimages.

The shared helper's explicit fake-model session also initializes `model_catalog_key: None`, matching the lane's session-creation contract and preserving its configured-model control.

The imported activity-settings retry test used the former `(provider, model)` settings API. It now uses `LastModelPick` and retains all theme, notification, verbosity, dirty-intent and retry assertions. The same test checks legacy, configured and fetched saved picks, including their owner metadata, so an unrelated activity-setting write cannot discard saved model settings.

Parent bootstrap and both current composers use one account lookup that follows an exact session account pin. A pin bypasses default-account selection, so an account reply that changes the default must preserve an unchanged pinned producer while its matching catalog scope remains available. The pinned account's incarnation must still match; changing that producing account retires its former model. Four production-library cases cover parent and child composers during account-before-provider delivery, both unchanged and changed pinned producers, with both terminal sizes rendered. The round 16 evidence contains the immutable old-code comparison and the continuity mutation definition.

`test-baseline.txt` was derived from the merged source and the new regression tests using `cargo run --locked --offline -p xtask -- test-count --update`. The resulting count is **6,774**. Neither parent's number was chosen. The round 16 `integrated-baseline-update.log` records the actual command and exit 0.

The imported Android application changes are part of the wave. The model list repair adds no Android application UI change. Its standalone Rust feature, the shared fixture, and the full workspace gates are checked on the merged candidate.

A fresh wave read before the final gates advanced to `b3aeb633b9f24c51d07cb901bb532ad907b71782`. Its two conflicts are resolved semantically. The sidecar tests now join the writer before their final observations, and use the wave's complete seed-projection barrier while warming a live writer. The lane's committed-coverage helper and regression controls remain. The stalled-outbox fixture retains the lane's shared parking barrier, verifies that its first event fits the byte budget, waits for confirmed Busy admission, and then sends a deliberately oversized pressure event. This satisfies the wave's requirement to establish busy replay before applying pressure. Both sets of race-stress entries remain.

The second integration also imports the wave's recency fixture, which checks query work with metadata tripwires rather than a 500 ms scheduling bound, and its parent-exit liveness fixture. Their original behavior assertions remain. Final test-count derivation and isolated recency execution are recorded separately in the round 16 evidence.

After resolving the second merge and adding the two delayed-provider child controls, the actual xtask update derived an intermediate **6,812** tests. `expanded-baseline-update.log` records that command, its merged working-source hashes, and exit 0. The four exact-pin producer controls then brought the actual `xtask test-count --update` result to **6,816**. `pinned-baseline-update.log` records the working-source hashes, command and exit 0. The final committed count is checked again by the final gates.

Continuation on 2026-10-20 merged fresh wave `56e4a29a3bfa58f422f705302b28b0a15648531b`. Only `test-baseline.txt` conflicted. The imported macOS packaging changes remain intact. The existing verified xtask executable (unchanged xtask sources) actually re-derived **6,816** under the build-slot wrapper; neither parent baseline was selected. The continuation receipt is `17-sol-r16-cap2/gates/integrated-baseline.json`.

The continuation's complete matrix found that the source-test reachability guard could not see the partial-write module declared inside `accounts_tests.rs`, although its 15 tests had executed in the daemon library. The module is now declared directly in the existing `cfg(test)` section of `accounts.rs`. Its explicit fixture imports use account-module-only visibility. The guard, test bodies and baseline count remain intact; the failed receipt is retained and the repaired candidate is checked separately.

---

# Wave 973 merge resolution

The round 9 merge integrates `a8b218079422dd0a70c6997a56fc6a4f5d4b051f` into the terminal UI lane based on `a97534c62a6005545df9796db68a475a14fc9ffd`.

In `session::chip_apply`, the envelope remains authoritative for the event timestamp and activity provenance, including replay, background and parked branch routes. The lane's question creation and matching answer/close updates remain before transcript reduction, so the previous open menu can still be matched. Neither side's behavior is discarded.

The keyboard input tests now construct real child envelopes instead of passing bare timestamps to the changed API. The baseline was re-derived as **6,950 tests** with `cargo run --locked -p xtask -- test-count --update` on the resolved tree. It is checked again on the committed merged candidate.

Round 9 also repairs visible child question input ownership, retires old keyboard input after accepted external editor writes, carries remote connection attempt identity through request/reply mapping and keyboard input handling, and conditions paste-specific decoder tests on the paste feature. The pre-existing overlay text observation F4 is deferred to lane 974 as instructed.

The continuation also integrates fresh wave `b3aeb633b9f24c51d07cb901bb532ad907b71782` after its file-lock and CLI lifecycle updates. The only new conflict is the shared stress-case catalog: retain all thirty appended wave rows and this lane's `tui-frame-publication` row, preserving the six-column format and unique case IDs. Place the frame-publication row with the existing TUI cases so future wave additions at the end do not conflict with this lane's appended row. The TUI repair code remains unchanged. The test baseline was re-derived as **6986 tests** from this integrated source before committing.

The next continuation integrates wave `56e4a29a3bfa58f422f705302b28b0a15648531b`. Its only additions since the prior merged wave are macOS installer identity checks and their Python tests. The sole merge conflict is the shared baseline; xtask re-derived it as **6986 tests** on the integrated tree. All Rust sources, Cargo manifests, Cargo.lock, vendor sources and Rust test drivers remain byte-identical to `6da30807`; source equivalence and evidence reuse are recorded with the continuation receipts.

Round-nine usage-wait integration merges `6fa2a72d4199b798834cee2d72c5fd2767a6373b`. Retain both resolution histories, both appended RPC tests (headless usage-wait vocabulary and shell setup codecs), and recompute the combined test baseline with xtask. Route publication uses the existing additive route fact and guarded selection epoch; no persisted format changes.

The round-nine combined baseline was re-derived by `cargo run --locked --offline -p xtask -- test-count --update` as **7215**. Both appended RPC tests remain independently attributed. Live refresh now commits the actual resolved route through the existing selection/epoch guard before returning the adapter and shares that admitted epoch with subsequent ordinary rotations.

---

## Catalog fixes round 17 integration

Merged wave `6fa2a72d4199b798834cee2d72c5fd2767a6373b` after implementing C5. Both lanes' resolution records remain above. The RPC public exports retain the catalog coordinate helpers and the incoming `ShellSetupErrorWire`. The merged baseline is derived by xtask before the merge commit; final gates run on that merge commit.

The actual merged `xtask test-count --update` derived **7198** source test markers. The round 17 `merged-preparation` receipt records the command and exit status.

The merged all-target clippy gate found two imported input-dwell fixtures missing the catalog fields introduced by this lane. Both now use the existing `metadata_provider` helper, which records their declared Static rows in `static_models`, leaves `configured_models` empty and has no fetched `catalog_scope`. All input assertions remain intact; source marker count stays 7,198.

Round 17 also carries the recorded coordinate into account-switch cache preflight. A raw creation alias otherwise reaches the exact pricing registry and unnecessarily requires an unknown-cost approval. A native wire-request regression covers the recorded alias, an exact-model control and an unlisted-literal control; it also checks that preflight preserves the public model spelling.


## R11 continuation integration preparation

Prepared integration of limit-wait `2cec74d7af05d8b534aa001f8ba29dbcdcdf0781` and wave `b4db15478f938467ac3e1de6292cb96886d0be2f`. This record describes the resolution; integrated compilation and verification are recorded separately.

The appended account, provider and route tests from both parents remain. The wave's availability-test rename and broader credential-health policy remain. The CLI availability-exit test body moves unchanged to a separate test module, following CONVENTIONS.md. The baseline must be derived from the integrated source with xtask before the merge commit.

Account publication retains the quota lane's last committed descriptors while using the wave's catalog summaries. Resolved accounts use the wave's durable incarnation and retain quota account context. Automatic fallback retains catalog membership validation and the lane's model-aware account resolution. Both account test modules are declared directly.

Provider refresh retains the quota choice and active ceiling, while ordinary refresh uses the wave's canonical model coordinate and catalog owner. Startup restores all durable metadata through the wave helper while retaining admitted quota-resume handling.

Quota adoption also carries the resolved model coordinate and catalog owner in two optional fields on the existing quota record. Reduction installs or clears both fields with the adopted pair, so restart cannot restore a former catalog producer. Legacy records default them to absent, and absent values do not add serialized fields. Durable native/headless/legacy reopen cases cover both setting and clearing values while preserving the active4096/next16384 budgets. The additive serialization control and the named forget-quota-catalog-coordinate source comparison are required in the integrated verification.

The same integration follow-up uses the admitted model coordinate for quota-choice comparison, model-window classification, saved-account preflight and the model returned to Core. The public spelling remains durable metadata. The new alias/canonical test covers an unchanged choice, an outside-family window, an inside-family window, the returned request model, the preflight model, and the preserved public pair/budget. Original R7 test expressions are conserved with additive fixture defaults only; actual integrated execution and17named source comparisons remain required.
