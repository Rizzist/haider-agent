#![allow(clippy::expect_used)]

use super::*;
use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
use haider_protocol::ids::ItemId;
use haider_protocol::session::{RunOutputPairPinnedV1, RunOutputRouteSnapshotV1};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_selection_legacy_witness_is_read_once_across_readers_and_restart() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = SessionId::new("legacy-selection-cache");
    let run = RunId::new("legacy-selection-run");
    hub.create_internal_session(haider_core::SessionCreateCommand {
        resolved_model: None,
        command_id: "legacy-create".into(),
        request_digest: "legacy-create".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: "/tmp".into(),
        provider: "fake".into(),
        model_catalog_key: None,
        model: "legacy-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: "test".into(),
        event_id: EventId::new("legacy-created"),
        device_id: DeviceId::new("selection-test"),
    })
    .await
    .expect("create");
    let mut states = [
        event(
            &session,
            &run,
            1,
            serde_json::to_value(EventPayload::RunState(RunState::Queued)).expect("queued"),
        ),
        event(
            &session,
            &run,
            2,
            serde_json::to_value(EventPayload::RunState(RunState::Thinking)).expect("thinking"),
        ),
    ];
    store
        .append(&mut states)
        .await
        .expect("legacy unpinned start");
    let head = store.latest_seq(&session).await.expect("head");
    let mut full = ProviderSelectionFold::default();
    hub.advance_provider_selection(&session, &mut full, head)
        .await
        .expect("full replay");
    let expected = serde_json::to_value(
        hub.reduce_run_output_pair(&session, Some(&run), &mut full)
            .await
            .expect("legacy full result"),
    )
    .expect("expected");
    let before = hub
        .inner
        .selection_readers
        .history_reads
        .load(Ordering::Relaxed);
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut readers = Vec::new();
    for _ in 0..16 {
        let (hub, session, run, barrier) =
            (hub.clone(), session.clone(), run.clone(), barrier.clone());
        readers.push(tokio::spawn(async move {
            barrier.wait().await;
            hub.run_output_pair(&session, &run).await
        }));
    }
    for reader in readers {
        assert_eq!(
            serde_json::to_value(reader.await.expect("reader joins").expect("reader"))
                .expect("value"),
            expected
        );
    }
    for _ in 0..120 {
        assert_eq!(
            serde_json::to_value(
                hub.run_output_pair(&session, &run)
                    .await
                    .expect("warm legacy selection")
            )
            .expect("value"),
            expected
        );
    }
    assert_eq!(
        hub.inner
            .selection_readers
            .history_reads
            .load(Ordering::Relaxed)
            - before,
        1,
        "cold historical boundary must be reconstructed only once"
    );
    let mut invalid = hub
        .provider_selection_fold(&session)
        .await
        .expect("retained fold");
    assert_eq!(invalid.historical.snapshots.len(), 1);
    invalid.generation = Some(u64::MAX);
    store
        .put_projection_checkpoint(SessionProjectionCheckpoint {
            session_id: session.clone(),
            projection: "provider-selection-v1".into(),
            timeline_key: "session".into(),
            through_seq: head,
            boundary_event_id: invalid.boundary.clone().expect("boundary"),
            payload: rmp_serde::to_vec_named(&invalid).expect("invalid fold"),
        })
        .await
        .expect("invalidate seal");
    assert_eq!(
        serde_json::to_value(
            hub.run_output_pair(&session, &run)
                .await
                .expect("rebuilt legacy selection")
        )
        .expect("value"),
        expected
    );
    assert_eq!(
        hub.inner
            .selection_readers
            .history_reads
            .load(Ordering::Relaxed)
            - before,
        2,
        "invalid historical witnesses rebuild exactly once"
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reopened hub");
    for _ in 0..120 {
        assert_eq!(
            serde_json::to_value(
                hub.run_output_pair(&session, &run)
                    .await
                    .expect("reopened selection")
            )
            .expect("value"),
            expected
        );
    }
    assert_eq!(
        hub.inner
            .selection_readers
            .history_reads
            .load(Ordering::Relaxed),
        0,
        "restart must retain historical selection witnesses"
    );
    hub.shutdown().await.expect("shutdown reopened");
    store.close().await.expect("close reopened");
}

fn event(
    session: &SessionId,
    run: &RunId,
    ordinal: usize,
    payload: serde_json::Value,
) -> RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("selection-{ordinal}")),
        seq: 0,
        session_id: session.clone(),
        branch_id: None,
        run_id: Some(run.clone()),
        agent_id: None,
        device_id: DeviceId::new("selection-test"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: false,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: payload.into(),
    }
}

/// Different page cuts and restarts must preserve exactly the selection facts
/// and historical result of a full replay. Large unrelated request bodies are
/// a negative control: they must never reappear in a later suffix read.
#[tokio::test]
async fn provider_selection_generated_journals_match_full_replay_and_read_only_suffix() {
    for seed in 0..4 {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let session = SessionId::new(format!("selection-generated-{seed}"));
        let mut ordinal = 0;
        let mut head = 0;
        let mut rebind_generation = 0_u64;
        for turn in 0..120 {
            let run = RunId::new(format!("run-{turn}"));
            let mut route = RunOutputRouteSnapshotV1 {
                rebind_id: Some(format!("route-{turn}")),
                base_url: Some(format!("http://127.0.0.1/{seed}")),
                account: Some(format!("account-{}", (turn + seed) % 3)),
                resolved_alias: None,
                resolved_seen: false,
                selection_epoch: Some(turn as u64 + 1),
                reset_epoch: Some(seed as u64),
            };
            let pin = RunOutputPairPinnedV1 {
                resolved_model: None,
                model_catalog_key: None,
                provider: "fake".into(),
                model: format!("model-{}", turn % 5),
                max_tokens: 4096,
                source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                    requested: 4096,
                },
                provider_route: None,
                route_snapshot: Some(route.clone()),
            };
            let mut facts = vec![
                serde_json::to_value(EventPayload::RunState(RunState::Queued)).expect("queued"),
                serde_json::to_value(pin.to_event(&run).expect("pin")).expect("pin value"),
                serde_json::to_value(EventPayload::RunState(RunState::Thinking)).expect("running"),
                serde_json::json!({"type":"model_selected", "provider":"fake", "model":"next-turn", "selection_epoch":turn + 1000}),
                serde_json::json!({"type":"item", "event":"completed", "item_id":"irrelevant", "item":{"item":"extension", "kind":"provider_view_attempt_v1", "data":{"body":"x".repeat(turn * 128)}}}),
            ];
            if (turn + seed) % 2 == 0 {
                let configured = serde_json::json!({"type":"headless_run_configured", "provider":"fake", "model":pin.model,
                    "max_output_tokens":4096, "replay_of":if turn > 0 { Some(format!("run-{}",turn-1)) } else { None },
                    "continuation_of":if turn > 1 { Some(format!("run-{}",turn-2)) } else { None }});
                assert!(
                    haider_protocol::headless::HeadlessRunEventPayload::from_payload_value(
                        &configured
                    )
                    .is_some()
                );
                facts.insert(1, configured);
            }
            if (turn + seed) % 3 == 0 {
                facts.push(
                    serde_json::to_value(EventPayload::RunState(RunState::Waiting {
                        reason: haider_protocol::state::WaitReason::RateLimit,
                    }))
                    .expect("quota wait"),
                );
                rebind_generation = head + facts.len() as u64 + 1;
                route.rebind_id = Some(format!("rebound-{turn}"));
                route.account = Some("switched".into());
                route.selection_epoch = Some(turn as u64 + 2000);
                route.reset_epoch = route.selection_epoch;
                facts.push(serde_json::json!({"type":"session_provider_rebound", "provider":"fake", "rebind_id":route.rebind_id, "base_url":route.base_url, "account":route.account, "selection_epoch":route.selection_epoch, "route_snapshot": route}));
            }
            if (turn + seed) % 5 == 0 {
                facts.push(serde_json::json!({"type":"model_selected", "provider":"fake", "model":"automatic", "automatic_rebind_seq":rebind_generation, "automatic_resolved_alias":format!("observed-{turn}")}));
                facts.push(serde_json::json!({"type":"item", "event":"completed", "item_id":"switch", "item":{"item":"extension", "kind":"provider_pair_switch_v1", "data":{"to_provider":"fake", "to_model":"automatic", "source_rebind_seq":rebind_generation, "resolved_alias":format!("observed-{turn}")}}}));
            }
            route.resolved_alias = Some(format!("observed-{turn}"));
            route.resolved_seen = true;
            let mut observation = serde_json::to_value(route).expect("route observation");
            observation["provider"] = "fake".into();
            observation["model"] = if (turn + seed) % 5 == 0 {
                "automatic".into()
            } else {
                pin.model.clone().into()
            };
            facts.push(
                serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                    item_id: ItemId::new(format!("route-observation-{turn}")),
                    item: TurnItem::Extension {
                        kind: RunOutputRouteSnapshotV1::RESOLVED_KIND.into(),
                        data: observation,
                    },
                }))
                .expect("route item"),
            );
            facts.push(serde_json::to_value(EventPayload::RunState(RunState::Done)).expect("done"));
            let mut envelopes = facts
                .into_iter()
                .map(|payload| {
                    ordinal += 1;
                    event(&session, &run, ordinal, payload)
                })
                .collect::<Vec<_>>();
            store
                .append(&mut envelopes)
                .await
                .expect("append generated turn");
            let mut incremental = hub
                .provider_selection_fold(&session)
                .await
                .expect("incremental");
            assert_eq!(
                incremental.suffix_rows,
                envelopes.len(),
                "turn {turn} replayed history"
            );
            assert_eq!(incremental.head_seq - head, envelopes.len() as u64);
            head = incremental.head_seq;
            let mut full = ProviderSelectionFold::default();
            hub.advance_provider_selection(&session, &mut full, head)
                .await
                .expect("full replay");
            // Compare semantic facts independently of map iteration order and
            // checkpoint metadata. Also compare the actual requested result.
            full.version = incremental.version;
            full.boundary = incremental.boundary.clone();
            full.generation = incremental.generation;
            assert_eq!(
                serde_json::to_value(&incremental).expect("incremental value"),
                serde_json::to_value(&full).expect("full value")
            );
            let actual = hub
                .reduce_run_output_pair(&session, Some(&run), &mut incremental)
                .await
                .expect("incremental result");
            assert_eq!(
                actual.as_ref().expect("pinned output pair").model,
                if (turn + seed) % 5 == 0 {
                    "automatic".to_owned()
                } else {
                    format!("model-{}", turn % 5)
                },
                "automatic switches apply, ordinary next-turn selections do not"
            );
            let expected = hub
                .reduce_run_output_pair(&session, Some(&run), &mut full)
                .await
                .expect("full result");
            assert_eq!(
                serde_json::to_value(actual).expect("actual"),
                serde_json::to_value(expected).expect("expected")
            );
            let warm = hub
                .provider_selection_fold(&session)
                .await
                .expect("same durable cursor");
            assert_eq!(warm.suffix_rows, 0, "same head must read no journal rows");
        }
        let mut invalid = hub
            .provider_selection_fold(&session)
            .await
            .expect("fold before invalidation");
        invalid.generation = Some(u64::MAX);
        store
            .put_projection_checkpoint(SessionProjectionCheckpoint {
                session_id: session.clone(),
                projection: "provider-selection-v1".into(),
                timeline_key: "session".into(),
                through_seq: head,
                boundary_event_id: invalid.boundary.clone().expect("boundary"),
                payload: rmp_serde::to_vec_named(&invalid).expect("invalid generation"),
            })
            .await
            .expect("write invalid cache");
        let rebuilt = hub
            .provider_selection_fold(&session)
            .await
            .expect("rebuild invalid seal");
        assert_eq!(
            rebuilt.suffix_rows as u64, head,
            "invalid cache rebuilds once"
        );
        assert_eq!(
            hub.provider_selection_fold(&session)
                .await
                .expect("after rebuild")
                .suffix_rows,
            0
        );
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
        let reopened = SqliteStoreHandle::open(root.path()).await.expect("reopen");
        let hub =
            SessionHub::new(reopened.clone(), SessionHubConfig::default()).expect("reopened hub");
        let recovered = hub
            .provider_selection_fold(&session)
            .await
            .expect("durable fold");
        assert_eq!(recovered.head_seq, head);
        assert_eq!(
            recovered.suffix_rows, 0,
            "restart must retain the durable cursor"
        );
        hub.shutdown().await.expect("shutdown reopened");
        reopened.close().await.expect("close reopened");
    }
}

#[tokio::test]
async fn provider_selection_reads_legacy_receipts_only_when_needed() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = SessionId::new("legacy-lookup");
    let run = RunId::new("legacy-lookup-run");
    hub.create_internal_session(haider_core::SessionCreateCommand {
        resolved_model: None,
        command_id: "legacy-create".into(),
        request_digest: "legacy-create".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: "/tmp".into(),
        provider: "fake".into(),
        model_catalog_key: None,
        model: "legacy-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: "test".into(),
        event_id: EventId::new("legacy-created"),
        device_id: DeviceId::new("selection-test"),
    })
    .await
    .expect("create");
    let mut states = [
        event(
            &session,
            &run,
            100,
            serde_json::to_value(EventPayload::RunState(RunState::Queued)).expect("queued"),
        ),
        event(
            &session,
            &run,
            101,
            serde_json::to_value(EventPayload::RunState(RunState::Thinking)).expect("thinking"),
        ),
    ];
    store.append(&mut states).await.expect("start");
    let first = hub
        .run_output_pair(&session, &run)
        .await
        .expect("read")
        .expect("pair");
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        0,
        "ordinary turn traffic must not query legacy selection receipts"
    );
    let mut owned = [event(
        &session,
        &run,
        102,
        serde_json::json!({
            "type":"model_selected", "provider":"fake", "model":"owned-next-turn", "selection_epoch":10
        }),
    )];
    store.append(&mut owned).await.expect("owned selection");
    hub.run_output_pair(&session, &run)
        .await
        .expect("owned read");
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        0,
        "run-owned selections do not need legacy receipts"
    );
    let mut ordinary: Vec<_> = (103..=402).map(|ordinal| {
        let mut selected = event(&session, &run, ordinal, serde_json::json!({
            "type":"model_selected", "provider":"fake", "model":"ordinary-next-turn", "selection_epoch":ordinal
        }));
        selected.run_id = None;
        selected
    }).collect();
    store
        .append(&mut ordinary)
        .await
        .expect("unowned selections");
    let unchanged = hub
        .run_output_pair(&session, &run)
        .await
        .expect("read unowned")
        .expect("pair");
    assert_eq!(
        unchanged.model, first.model,
        "ordinary choices must not change this run"
    );
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        1,
        "all unowned selections across pages share one receipt read"
    );
    append_legacy_automatic_selection(&store, &session, &run, 0).await;
    let adopted = hub
        .run_output_pair(&session, &run)
        .await
        .expect("legacy automatic")
        .expect("pair");
    assert_eq!(
        adopted.model, "automatic-0",
        "legacy receipt must still prove the run owner"
    );
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        2
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reopened hub");
    let restored = hub
        .run_output_pair(&session, &run)
        .await
        .expect("restored")
        .expect("pair");
    assert_eq!(restored.model, "automatic-0");
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        0,
        "a sealed checkpoint needs no legacy lookup after restart"
    );
    append_legacy_automatic_selection(&store, &session, &run, 1).await;
    let latest = hub
        .run_output_pair(&session, &run)
        .await
        .expect("fresh suffix")
        .expect("pair");
    assert_eq!(
        latest.model, "automatic-1",
        "an empty earlier lookup cannot hide a new receipt"
    );
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        1
    );
    let mut cold = ProviderSelectionFold::default();
    let head = store.latest_seq(&session).await.expect("head");
    hub.advance_provider_selection(&session, &mut cold, head)
        .await
        .expect("full replay");
    let replayed = hub
        .reduce_run_output_pair(&session, Some(&run), &mut cold)
        .await
        .expect("reduce")
        .expect("pair");
    assert_eq!(
        serde_json::to_value(latest).expect("latest value"),
        serde_json::to_value(replayed).expect("full value")
    );
    assert_eq!(
        hub.inner
            .selection_readers
            .automatic_reads
            .load(Ordering::Relaxed),
        2,
        "a full replay also shares its legacy lookup"
    );
    let mut reader = RunOutputPairReader::new(session.clone(), run.clone());
    let checkpoint_io = hub.selection_checkpoint_io_counts();
    let cached = hub
        .run_output_pair_with_reader(&mut reader)
        .await
        .expect("owned reader")
        .expect("cached pair");
    assert_eq!(cached.model, "automatic-1");
    assert_eq!(
        hub.selection_checkpoint_io_counts(),
        (checkpoint_io.0 + 1, checkpoint_io.1),
        "a cold reader must reuse an already current durable checkpoint"
    );
    assert!(
        serde_json::to_value(reader.fold.as_ref().expect("cached fold"))
            .expect("serialized fold")
            .get("checkpoint_seq")
            .is_none(),
        "runtime checkpoint position must not change the stored format"
    );
    let fold = reader.fold.as_mut().expect("cached fold");
    fold.generation = Some(u64::MAX);
    fold.changes.clear();
    let rebuilt = hub
        .run_output_pair_with_reader(&mut reader)
        .await
        .expect("invalid cache rebuild")
        .expect("rebuilt pair");
    assert_eq!(
        rebuilt.model, "automatic-1",
        "owned reader must rebuild an invalid cached prefix"
    );
    let mut unknown = RunOutputPairReader::new(session.clone(), RunId::new("unknown-run"));
    assert!(
        hub.run_output_pair_with_reader(&mut unknown)
            .await
            .expect("unknown run")
            .is_none()
    );
    println!(
        "LEGACY-LOOKUP ordinary=0 owned=0 unowned=1 automatic=preserved restart=preserved suffix=fresh full=equal"
    );
    hub.shutdown().await.expect("shutdown final");
    store.close().await.expect("close final");
}

async fn append_legacy_automatic_selection(
    store: &SqliteStoreHandle,
    session: &SessionId,
    run: &RunId,
    ordinal: u64,
) {
    store
        .select_session_model(haider_store::SessionSelectModelCommand {
            quota_wait: None,
            command_id: format!("legacy-auto-{ordinal}"),
            request_digest: format!("legacy-auto-{ordinal}"),
            request_json: serde_json::json!({"automatic":true,"run_id":run}).to_string(),
            session_id: session.clone(),
            worker_generation: store.worker_generation(),
            provider: "fake".into(),
            model: format!("automatic-{ordinal}"),
            model_catalog_key: None,
            expected_pair: None,
            automatic_run: None,
            account_alias: None,
            output_budget: Some(
                haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                    requested: 4096,
                }
                .apply(4096, 4096),
            ),
            event_id: EventId::new(format!("legacy-auto-{ordinal}")),
            device_id: DeviceId::new("legacy-lookup"),
        })
        .await
        .expect("legacy automatic receipt");
    // Older automatic receipts omit the served account. A later run-owned
    // observation supplies that witness without borrowing a next-turn epoch.
    let mut observation = [event(
        session,
        run,
        1000 + ordinal as usize,
        serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
            item_id: ItemId::new(format!("legacy-observation-{ordinal}")),
            item: TurnItem::Extension {
                kind: RunOutputRouteSnapshotV1::RESOLVED_KIND.into(),
                data: serde_json::json!({
                    "provider":"fake", "model":format!("automatic-{ordinal}"),
                    "rebind_id":null, "base_url":null, "account":null,
                    "resolved_alias":"observed-legacy", "resolved_seen":true,
                    "selection_epoch":0, "reset_epoch":0
                }),
            },
        }))
        .expect("observation"),
    )];
    store
        .append(&mut observation)
        .await
        .expect("run-owned observation");
}

#[tokio::test]
async fn provider_selection_warm_reads_fold_one_complete_journal_page() {
    let cases = [
        ("empty", 0, (1, 0)),
        ("ordinary", 3, (1, 0)),
        ("response-started", 1, (1, 0)),
        ("agent-metrics", 1, (1, 0)),
        ("turn-traffic", 3, (1, 0)),
        ("other-run", 2, (1, 0)),
        ("unowned", 1, (1, 0)),
        ("irrelevant", 3, (1, 0)),
        ("state-byte-cut", 3, (2, 1)),
        ("page-255", 255, (1, 0)),
        ("page-256", 256, (1, 0)),
        ("page-257", 257, (2, 2)),
        ("byte-cut", 3, (2, 1)),
        ("unknown-kind", 2, (2, 1)),
        ("ordinary-selection", 1, (2, 1)),
        ("another-pin", 1, (2, 1)),
        ("index-edit", 1, (2, 1)),
        ("prefix-edit", 0, (2, 1)),
        ("rewind", 0, (2, 1)),
        ("hole", 0, (0, 0)),
        ("malformed-route", 1, (0, 0)),
    ];
    for (label, count, expected_io) in cases {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let session = SessionId::new(format!("warm-selection-{label}"));
        let run = RunId::new("original-run");
        let other_run = RunId::new("other-run");
        let pin = RunOutputPairPinnedV1 {
            resolved_model: None,
            model_catalog_key: None,
            provider: "fake".into(),
            model: "original-model".into(),
            max_tokens: 4096,
            source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                requested: 4096,
            },
            provider_route: None,
            route_snapshot: Some(RunOutputRouteSnapshotV1 {
                rebind_id: Some("original-route".into()),
                base_url: Some("http://127.0.0.1".into()),
                account: None,
                resolved_alias: None,
                resolved_seen: false,
                selection_epoch: Some(1),
                reset_epoch: None,
            }),
        };
        let mut initial = vec![
            event(
                &session,
                &run,
                1,
                serde_json::to_value(EventPayload::RunState(RunState::Queued)).expect("queued"),
            ),
            event(
                &session,
                &run,
                2,
                serde_json::to_value(pin.to_event(&run).expect("pin")).expect("pin value"),
            ),
            event(
                &session,
                &run,
                3,
                serde_json::to_value(EventPayload::RunState(RunState::Thinking)).expect("thinking"),
            ),
        ];
        store.append(&mut initial).await.expect("initial journal");
        let mut reader = RunOutputPairReader::new(session.clone(), run.clone());
        assert_eq!(
            hub.run_output_pair_with_reader(&mut reader)
                .await
                .expect("cold read")
                .expect("cold pair")
                .model,
            "original-model"
        );
        let mut suffix = Vec::new();
        for index in 0..count {
            let terminal = index + 1 == count;
            let mut payload = match label {
                "response-started" | "turn-traffic" if index == 0 => {
                    haider_protocol::retraction::response_started_payload(
                        serde_json::to_value(haider_protocol::provider::StreamEvent::TextDelta {
                            text: "fixture response".into(),
                        })
                        .expect("response delta"),
                    )
                }
                "agent-metrics" | "turn-traffic" if label == "agent-metrics" || index == 1 => {
                    haider_protocol::agent::AgentMetricsSnapshot {
                        agent: None,
                        session_id: session.clone(),
                        head_seq: 3,
                        started_at_ms: 1,
                        terminal_at_ms: None,
                        live: true,
                        tool_attempts: 1,
                        usage: None,
                        activity: None,
                    }
                    .to_payload_value()
                    .expect("metrics payload")
                }

                "ordinary" if index == 1 => {
                    serde_json::to_value(EventPayload::RunState(RunState::Waiting {
                        reason: haider_protocol::state::WaitReason::UsageLimit {
                            until_ms: Some(1234),
                            window: "fixture".into(),
                            provider: "fake".into(),
                            account: "fixture-account".into(),
                            source: haider_protocol::state::LimitResetSource::Header,
                            credit_offer: false,
                        },
                    }))
                    .expect("usage wait")
                }
                "irrelevant" | "byte-cut" if !terminal => {
                    serde_json::json!({"type":"item", "event":"completed", "item_id":format!("ordinary-{index}"), "item":{"item":"extension", "kind":"ordinary_fixture_v1", "data":{"body":"x".repeat(if label=="byte-cut" {768*1024} else {1024})}}})
                }
                "unknown-kind" if !terminal => {
                    serde_json::json!({"type":"future_fixture_v1", "ignored":true})
                }
                "ordinary-selection" | "index-edit" => {
                    serde_json::json!({"type":"model_selected", "provider":"fake", "model":"next-turn", "selection_epoch":99})
                }
                "another-pin" => serde_json::to_value(pin.to_event(&other_run).expect("other pin"))
                    .expect("other pin value"),
                "malformed-route" => {
                    serde_json::json!({"type":"item", "event":"completed", "item_id":"malformed-route", "item":{"item":"extension", "kind":RunOutputRouteSnapshotV1::RESOLVED_KIND, "data":7}})
                }
                "other-run" if index == 0 => {
                    serde_json::to_value(EventPayload::RunState(RunState::Queued))
                        .expect("other queued")
                }
                _ => serde_json::to_value(EventPayload::RunState(if terminal {
                    RunState::Done
                } else {
                    RunState::Thinking
                }))
                .expect("state"),
            };
            if label == "state-byte-cut" && !terminal {
                payload["fixture_padding"] = "x".repeat(768 * 1024).into();
            }
            let mut row = event(
                &session,
                if matches!(label, "other-run" | "another-pin") {
                    &other_run
                } else {
                    &run
                },
                index + 10,
                payload,
            );
            if label == "unowned" {
                row.run_id = None;
            }
            if label == "other-run" {
                row.branch_id = Some(BranchId::new("other-branch"));
            }
            suffix.push(row);
        }
        let suffix_bytes = suffix
            .iter()
            .map(haider_protocol::envelope::envelope_weight_bytes)
            .fold(0_usize, usize::saturating_add);
        if label.starts_with("page-") {
            assert!(
                suffix_bytes < 1024 * 1024,
                "row-limit fixture must fit the byte budget"
            );
        } else if matches!(label, "state-byte-cut" | "byte-cut") {
            assert!(
                suffix_bytes > 1024 * 1024,
                "byte-limit fixture must exceed the byte budget"
            );
        }
        if !suffix.is_empty() {
            store.append(&mut suffix).await.expect("suffix");
        }
        if matches!(label, "index-edit" | "prefix-edit" | "rewind" | "hole") {
            let connection = rusqlite::Connection::open(root.path().join("store.sqlite"))
                .expect("fixture journal");
            if matches!(label, "rewind" | "hole") {
                connection
                    .pragma_update(None, "foreign_keys", false)
                    .expect("disable derived-row foreign keys for corruption fixture");
            }
            match label {
                "index-edit" => {
                    connection.execute("UPDATE events SET payload_kind='excluded_fixture' WHERE session_id=?1 AND seq=?2", rusqlite::params![session.as_str(), i64::try_from(suffix[0].seq).expect("fixture sequence")]).expect("index edit");
                }
                "prefix-edit" => {
                    let mut replacement = initial[1].clone();
                    let mut changed_pin = pin.clone();
                    changed_pin.model = "edited-model".into();
                    replacement.payload =
                        serde_json::to_value(changed_pin.to_event(&run).expect("edited pin"))
                            .expect("edited value")
                            .into();
                    let mut encoded = Vec::new();
                    haider_protocol::envelope::write_envelope_messagepack(
                        &mut encoded,
                        &replacement,
                    )
                    .expect("encode fixture");
                    connection
                        .execute(
                            "UPDATE events SET envelope_json=?1 WHERE session_id=?2 AND seq=?3",
                            rusqlite::params![
                                encoded,
                                session.as_str(),
                                i64::try_from(replacement.seq).expect("fixture sequence")
                            ],
                        )
                        .expect("prefix edit");
                }
                "rewind" => {
                    connection
                        .execute(
                            "DELETE FROM events WHERE session_id=?1 AND seq=3",
                            [session.as_str()],
                        )
                        .expect("rewind");
                }
                "hole" => {
                    connection
                        .execute(
                            "DELETE FROM events WHERE session_id=?1 AND seq=2",
                            [session.as_str()],
                        )
                        .expect("hole");
                }
                _ => unreachable!(),
            }
        }
        let before = hub.selection_journal_io_counts();
        let actual = hub.run_output_pair_with_reader(&mut reader).await;
        let after = hub.selection_journal_io_counts();
        let io = (after.0 - before.0, after.1 - before.1);
        let head = store.latest_seq(&session).await.expect("head");
        let mut full = ProviderSelectionFold::default();
        let replay = hub
            .advance_provider_selection(&session, &mut full, head)
            .await;
        if matches!(label, "hole" | "malformed-route") {
            assert_eq!(
                actual
                    .err()
                    .expect("warm read must refuse corrupt journal")
                    .code,
                ErrorCode::StoreCorrupt,
                "{label}"
            );
            assert_eq!(
                replay
                    .expect_err("full replay must refuse corrupt journal")
                    .code,
                ErrorCode::StoreCorrupt,
                "{label}"
            );
            assert!(
                reader.fold.is_none(),
                "a failed read must discard its cached state"
            );
        } else {
            replay.expect("full replay");
            let expected = hub
                .reduce_run_output_pair(&session, Some(&run), &mut full)
                .await
                .expect("full pair");
            let actual = actual.expect("warm read");
            assert_eq!(
                serde_json::to_value(&actual).expect("actual pair"),
                serde_json::to_value(expected).expect("expected pair"),
                "warm selection pair must equal full replay: {label}"
            );
            let cached = reader.fold.as_ref().expect("cached fold");
            full.version = cached.version;
            full.boundary = cached.boundary.clone();
            full.generation = cached.generation;
            assert_eq!(
                serde_json::to_value(cached).expect("cached state"),
                serde_json::to_value(full).expect("full state"),
                "warm selection state must equal full replay: {label}"
            );
            assert_eq!(
                io, expected_io,
                "ordinary selection reads must use one journal transaction: {label}"
            );
            if label == "prefix-edit" {
                assert_eq!(actual.expect("edited pair").model, "edited-model");
            }
        }
        println!("WARM-JOURNAL {label} boundary={} suffix={}", io.0, io.1);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}
