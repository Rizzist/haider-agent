//! Sealed-read bound: a reader that captured head `H` fetches and decodes no
//! row a concurrent writer committed after `H`, and a later reader that seals
//! the newer head still folds those facts (nothing is lost by the bound).
//!
//! Each case commits rows 1..=6, then reads under the old seal 2, the state a
//! caller observes when a writer publishes 3..=6 between its head capture and
//! its awaited read.
//!
//! MUTATION CHECK: pass the full page size instead of the sealed limit at any
//! call site below (or bypass `crate::sealed_read`). Expected runtime failure:
//! `beyond_seal` is non-zero or the counted rows differ from the admitted rows.
#![allow(clippy::expect_used)]

use super::*;
use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
use haider_protocol::ids::{DeviceId, EventId};

fn envelope(
    session: &SessionId,
    n: u64,
    run_id: Option<&RunId>,
    payload: serde_json::Value,
) -> RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("{session}-sealed-{n}")),
        seq: 0,
        session_id: session.clone(),
        branch_id: None,
        run_id: run_id.cloned(),
        agent_id: None,
        device_id: DeviceId::new("sealed-read-test"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: n,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: payload.into(),
    }
}

fn unknown(n: u64) -> serde_json::Value {
    serde_json::json!({"type": "sealed_read_unknown", "n": n})
}

fn run_state(state: RunState) -> serde_json::Value {
    serde_json::to_value(EventPayload::RunState(state)).expect("run state payload")
}

async fn store_with(rows: Vec<RawEnvelope>) -> (tempfile::TempDir, SqliteStoreHandle) {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let mut rows = rows;
    if !rows.is_empty() {
        store.append(&mut rows).await.expect("append journal");
    }
    (root, store)
}

fn record(child: &SessionId, child_run: &RunId) -> haider_core::DelegationRecord {
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{AgentId, ItemId, LeaseId};
    let agent_id = AgentId::new("sealed-read-agent");
    haider_core::DelegationRecord {
        agent_id: agent_id.clone(),
        child_session_id: child.clone(),
        child_run_id: child_run.clone(),
        parent_session_id: SessionId::new("sealed-read-parent"),
        parent_run_id: RunId::new("sealed-read-parent-run"),
        parent_branch_id: None,
        call_id: "sealed-read-call".into(),
        tool_item_id: ItemId::new("sealed-read-item"),
        parent_agent_id: None,
        root_session_id: SessionId::new("sealed-read-parent"),
        depth: 1,
        task: "sealed read".into(),
        prompt: "sealed read".into(),
        manifest: AgentManifest {
            agent: agent_id,
            role: AgentRole::Subagent,
            task: "sealed read".into(),
            callsign: None,
            model_profile: "fake-model".into(),
            grant: Grant {
                tools: Vec::new(),
                effect_ceiling: Vec::new(),
            },
            budget_tokens: None,
            placement: Placement::Local,
            lease: LeaseId::new("sealed-read-lease"),
            fencing_epoch: 1,
            attempt: 0,
            parent: None,
            coordinates: None,
            cli_scope: None,
        },
        state: haider_core::DelegationState::Running,
        report: None,
    }
}

#[test]
fn sealed_limit_never_requests_rows_past_the_seal() {
    assert_eq!(crate::sealed_read::limit(1, 2, 256), 1);
    assert_eq!(crate::sealed_read::limit(0, 6, 256), 6);
    assert_eq!(crate::sealed_read::limit(0, 10_000, 256), 256, "page cap");
    assert_eq!(crate::sealed_read::limit(6, 6, 256), 0, "nothing admitted");
    assert_eq!(crate::sealed_read::limit(7, 6, 256), 0, "cursor past seal");
    assert_eq!(crate::sealed_read::limit(0, u64::MAX, 512), 512);
}

/// A discriminator fast path must use the union's actual wire spellings.
/// Peer messages use `peer.message`; malformed or child-scoped messages do
/// not advance the root turn count, and unrelated ledgers are ignored.
#[test]
fn summary_message_discriminators_preserve_user_and_peer_counts() {
    use haider_protocol::peer::{PeerKind, PeerMessage, PeerSender, PeerTrust};
    let id = SessionId::new("summary-message-kinds");
    let mut fold = ObserveFold::new("model");
    fold.apply(envelope(
        &id,
        1,
        None,
        serde_json::json!({"type": "user_message", "text": "user", "attachments": []}),
    ));
    assert_eq!(fold.turns, 1);
    let peer = serde_json::to_value(EventPayload::PeerMessage(PeerMessage {
        msg_id: "summary-peer".into(),
        from: PeerSender {
            id: "sender".into(),
            device_id: "device".into(),
            name: "peer".into(),
            kind: PeerKind::HaiderSession,
            trust: PeerTrust::VerifiedHaider,
            mode: "prompting".into(),
        },
        to: id.to_string(),
        message: "peer message".into(),
        summary: None,
        queued_at: 1,
        expires_at: 0,
    }))
    .expect("peer payload");
    assert_eq!(peer["type"], "peer.message");
    fold.apply(envelope(&id, 2, None, peer.clone()));
    assert_eq!(fold.turns, 2, "canonical peer message counts");
    let mut child = envelope(&id, 3, None, peer);
    child.agent_id = Some(haider_protocol::ids::AgentId::new("child"));
    fold.apply(child);
    fold.apply(envelope(
        &id,
        4,
        None,
        serde_json::json!({"type": "peer.message"}),
    ));
    fold.apply(envelope(
        &id,
        5,
        None,
        serde_json::json!({"type": "provider_view_attempt_v1", "body": "ignored"}),
    ));
    assert_eq!(
        fold.turns, 2,
        "child, malformed and unrelated facts do not count"
    );
}

/// Summary publication consumes only its own typed facts. Opaque additive
/// items retain their metadata without cloning provider-view/metrics bodies.
/// MUTATION CHECK: remove the summary discriminator gate; the decode counter
/// becomes nonzero for these unrelated canonical carriers.
#[test]
fn summary_fold_does_not_decode_unrelated_additive_items() {
    let id = SessionId::new("summary-item-selectors");
    let run = RunId::new("summary-item-selectors-run");
    let mut fold = ObserveFold::new("model");
    let mut seq = 0;
    for kind in [
        haider_protocol::cache::PROVIDER_VIEW_ATTEMPT_EXTENSION_KIND,
        "cache_request_attempt_v1",
        "agent_metrics",
        "unknown_extension",
    ] {
        for event in ["started", "completed"] {
            seq += 1;
            let payload = serde_json::json!({
                "type":"item", "event":event, "item_id":"opaque-item",
                "item":{"item":"extension", "kind":kind,
                    "data":{"body":"x".repeat(1_048_576)}}
            });
            let mut fact = envelope(&id, seq, Some(&run), payload);
            fact.seq = seq;
            fold.apply(fact);
        }
    }
    assert_eq!(
        fold.projection.payload_decodes, 0,
        "unrelated summary items must not decode"
    );
    assert_eq!(
        fold.metrics.item_payload_decodes, 0,
        "unrelated metrics items must not decode"
    );
    assert_eq!(fold.head_seq, seq);
    assert_eq!(fold.projection.updated_at_ms, seq);
    assert_eq!(fold.projection.event_kinds.len(), seq as usize);

    // A known completed extension still supplies the same context snapshot.
    let footprint = haider_protocol::context::ContextFootprint {
        selection_epoch: None,
        input_tokens: 7,
        output_tokens: 2,
        cached_input_tokens: 3,
        used_tokens: 12,
        context_window: Some(100),
        reserved_output_tokens: 4,
        soft_threshold_tokens: Some(85),
        estimated_turns_to_threshold: None,
        truth: haider_protocol::context::ContextFootprintTruth::Exact,
        accounting: None,
    };
    let payload = serde_json::to_value(EventPayload::Item(
        haider_protocol::item::ItemEvent::Completed {
            item_id: haider_protocol::ids::ItemId::new("known-footprint"),
            item: footprint.extension_item().expect("footprint item"),
        },
    ))
    .expect("footprint carrier");
    seq += 1;
    let mut fact = envelope(&id, seq, Some(&run), payload);
    fact.seq = seq;
    fold.apply(fact);
    assert_eq!(
        fold.projection.payload_decodes, 1,
        "known footprint must decode"
    );
    assert_eq!(fold.projection.footprint, Some(footprint));
    assert_eq!(
        fold.metrics.item_payload_decodes, 0,
        "footprints are not usage items"
    );

    let cache = ObserveDigestCache::default();
    cache
        .state
        .lock()
        .expect("cache")
        .insert_ready(id.clone(), fold);
    seq += 1;
    let mut committed = [envelope(
        &id,
        seq,
        Some(&run),
        serde_json::json!({
            "type":"item", "event":"completed", "item_id":"committed-opaque-item",
            "item":{"item":"extension", "kind":"provider_view_attempt_v1",
                "data":{"body":"x".repeat(1_048_576)}}
        }),
    )];
    committed[0].seq = seq;
    let committed_addr = std::ptr::from_ref(&committed[0]).addr();
    cache.observe_committed(&committed);
    let state = cache.state.lock().expect("cache after publication");
    let Some(ObserveCacheEntry::Ready { fold, .. }) = state.sessions.get(&id).map(Box::as_ref)
    else {
        panic!("ready fold must survive publication")
    };
    assert_eq!(fold.head_seq, seq, "the committed event was applied");
    assert_eq!(fold.projection.updated_at_ms, seq);
    assert_eq!(
        fold.last_applied_envelope_addr, committed_addr,
        "cached publication must borrow its committed envelopes"
    );
    assert_eq!(
        fold.projection.payload_decodes, 1,
        "opaque publication stays undecoded"
    );
}

/// Astra r2 probe: a warm fold at 1 with captured seal 2 advances one row.
#[tokio::test]
async fn warm_summary_fold_reads_only_its_sealed_suffix() {
    let id = SessionId::new("sealed-summary");
    let mut rows = (1..=6)
        .map(|n| {
            let payload = if n == 3 {
                serde_json::json!({"type":"task_started","task":"future-task","name":"future-task","command":"synthetic only","pid":0,"started_at_ms":n})
            } else {
                unknown(n)
            };
            envelope(&id, n, None, payload)
        })
        .collect::<Vec<_>>();
    let first = rows.remove(0);
    let (_root, store) = store_with(Vec::new()).await;
    let mut committed = vec![first];
    store.append(&mut committed).await.expect("commit 1");
    let mut later = rows;
    store.append(&mut later).await.expect("commit 2..6");
    let mut fold = ObserveFold::new("model");
    fold.apply(committed[0].clone());
    let cache = ObserveDigestCache::default();
    let _ = crate::sealed_read::take_stats();

    extend_observe_fold(&store, &id, 2, &mut fold, Some(&cache))
        .await
        .expect("sealed advance");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(fold.head_seq, 2);
    assert!(
        fold.snapshot(&id).running_tasks.is_empty(),
        "a future task must not enter the old snapshot"
    );
    assert_eq!(cache.replay_rows.load(Ordering::Relaxed), 1);
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");
    assert_eq!(stats.rows, 1, "one admitted row: {stats:?}");

    // Mirror control: the newer seal still folds the later task.
    extend_observe_fold(&store, &id, 6, &mut fold, Some(&cache))
        .await
        .expect("advance to the newer seal");
    let stats = crate::sealed_read::take_stats();
    let snapshot = fold.snapshot(&id);
    assert_eq!(fold.head_seq, 6);
    assert_eq!(snapshot.running_tasks.len(), 1);
    assert_eq!(snapshot.running_tasks[0].name, "future-task");
    assert_eq!(stats.rows, 4);
    assert_eq!(stats.beyond_seal, 0);
    store.close().await.expect("close");
}

/// Cold summary rebuild: the final partial page stops at the seal.
#[tokio::test]
async fn cold_summary_rebuild_final_page_stops_at_its_seal() {
    let id = SessionId::new("sealed-cold-summary");
    let rows = (1..=300)
        .map(|n| envelope(&id, n, None, unknown(n)))
        .collect();
    let (_root, store) = store_with(rows).await;
    let _ = crate::sealed_read::take_stats();
    let fold = rebuild_observe_fold(&store, &id, 260, "model")
        .await
        .expect("cold rebuild");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(fold.head_seq, 260);
    assert_eq!(stats.rows, 260, "{stats:?}");
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");
    assert_eq!(stats.reads, 2, "full page then sealed partial page");
    store.close().await.expect("close");
}

/// Fleet-child truth seals the child head; a later terminal is not read, and
/// a newer seal reports it.
#[tokio::test]
async fn fleet_child_truth_reads_only_through_the_child_seal() {
    let child = SessionId::new("sealed-fleet-child");
    let run = RunId::new("sealed-fleet-child-run");
    let rows = vec![
        envelope(&child, 1, Some(&run), run_state(RunState::Queued)),
        envelope(&child, 2, Some(&run), run_state(RunState::Thinking)),
        envelope(&child, 3, Some(&run), run_state(RunState::Streaming)),
        envelope(&child, 4, Some(&run), run_state(RunState::Done)),
        envelope(&child, 5, None, unknown(5)),
        envelope(&child, 6, None, unknown(6)),
    ];
    let (_root, store) = store_with(rows).await;
    let record = record(&child, &run);
    let _ = crate::sealed_read::take_stats();
    let old = fleet_child_truth(&store, &record, 2, "fake-model")
        .await
        .expect("old seal");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(old.state, haider_rpc::FleetAgentStateWire::Live);
    assert_eq!(stats.rows, 2, "{stats:?}");
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");

    let newer = fleet_child_truth(&store, &record, 6, "fake-model")
        .await
        .expect("newer seal");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(newer.state, haider_rpc::FleetAgentStateWire::Done);
    assert_eq!(stats.rows, 6);
    assert_eq!(stats.beyond_seal, 0);
    store.close().await.expect("close");
}

/// The direct-agent metrics fold shares the same bound.
#[tokio::test]
async fn direct_metrics_fold_reads_only_through_its_seal() {
    let id = SessionId::new("sealed-metrics");
    let rows = (1..=6)
        .map(|n| envelope(&id, n, None, unknown(n)))
        .collect();
    let (_root, store) = store_with(rows).await;
    let _ = crate::sealed_read::take_stats();
    let _ = session_agent_metrics_truth(&store, &id, 2, "fake-model")
        .await
        .expect("metrics fold");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(stats.rows, 2, "{stats:?}");
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");
    store.close().await.expect("close");
}

/// Session-read pages stop at their computed end even when the requested
/// window is wider than the journal.
#[tokio::test]
async fn session_journal_window_reads_only_through_its_end() {
    let id = SessionId::new("sealed-journal-window");
    let rows = (1..=6)
        .map(|n| envelope(&id, n, None, unknown(n)))
        .collect();
    let (_root, store) = store_with(rows).await;
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let _ = crate::sealed_read::take_stats();
    let (head, page) = hub
        .read_session_journal(&id, 1, 3)
        .await
        .expect("journal window")
        .expect("session exists");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(head, 6);
    assert_eq!(
        page.iter().map(|envelope| envelope.seq).collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert_eq!(stats.rows, 3, "{stats:?}");
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");
    let _ = hub.shutdown().await;
    store.close().await.expect("close");
}

/// Sealed loops whose live harness needs a socket or RPC session still route
/// through the shared bound; a reverted call site is a source-level change
/// this guard rejects. Each body must apply the bound itself (`limit`/`read`
/// or the sealed reducer read), not merely record the page it fetched.
#[test]
fn every_sealed_loop_requests_through_the_shared_bound() {
    fn body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("missing sealed reader `{signature}`"));
        let rest = &source[start..];
        let end = [
            "\nfn ",
            "\nasync fn ",
            "\npub",
            "\n#[",
            "\n    pub(",
            "\n    async fn ",
            "\n    fn ",
            "\n    #[",
        ]
        .iter()
        .filter_map(|marker| rest[1..].find(marker))
        .min()
        .map_or(rest.len(), |end| end + 1);
        &rest[..end]
    }
    let rpc = include_str!("rpc.rs");
    let replay = include_str!("replay.rs");
    let descendant = include_str!("descendant_stream.rs");
    let hub = include_str!("mod.rs");
    let pipe = include_str!("../pipe_native.rs");
    let evidence = include_str!("../worker_evidence.rs");
    let cases = [
        (rpc, "async fn replay_monitor_delivery_range("),
        (rpc, "pub(super) async fn canonical_metafork_proposal("),
        (rpc, "async fn extend_observe_fold("),
        (rpc, "async fn fleet_child_truth("),
        (rpc, "async fn session_agent_metrics_truth("),
        (replay, "async fn replay_range("),
        (descendant, "async fn replay_child("),
        (descendant, "async fn descendant_child_state("),
        (descendant, "async fn descendant_parent_anchors("),
        (hub, "pub(crate) async fn read_session_journal_for("),
        (pipe, "async fn prewarm_projector("),
        (evidence, "pub(super) async fn resolve("),
    ];
    for (source, signature) in cases {
        let body = body(source, signature);
        assert!(
            [
                "crate::sealed_read::limit(",
                "crate::sealed_read::read(",
                ".read_reducer_page_through_for("
            ]
            .iter()
            .any(|bound| body.contains(bound)),
            "`{signature}` must bound its read at the seal"
        );
    }
}

/// Descendant child stream truth seals the child head.
#[tokio::test]
async fn descendant_child_state_reads_only_through_the_child_seal() {
    let child = SessionId::new("sealed-descendant-child");
    let run = RunId::new("sealed-descendant-child-run");
    let rows = vec![
        envelope(&child, 1, Some(&run), run_state(RunState::Queued)),
        envelope(&child, 2, Some(&run), run_state(RunState::Thinking)),
        envelope(&child, 3, Some(&run), run_state(RunState::Done)),
        envelope(&child, 4, None, unknown(4)),
        envelope(&child, 5, None, unknown(5)),
        envelope(&child, 6, None, unknown(6)),
    ];
    let (_root, store) = store_with(rows).await;
    let record = record(&child, &run);
    let _ = crate::sealed_read::take_stats();
    let old = super::super::descendant_stream::descendant_child_state(&store, &record, 2)
        .await
        .expect("old seal");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(old, haider_rpc::FleetAgentStateWire::Live);
    assert_eq!(stats.rows, 2, "{stats:?}");
    assert_eq!(stats.beyond_seal, 0, "{stats:?}");
    let newer = super::super::descendant_stream::descendant_child_state(&store, &record, 6)
        .await
        .expect("newer seal");
    assert_eq!(newer, haider_rpc::FleetAgentStateWire::Done);
    let stats = crate::sealed_read::take_stats();
    assert_eq!((stats.rows, stats.beyond_seal), (6, 0));
    store.close().await.expect("close");
}

/// Parent delegation anchors read only the parent suffix their seal admits,
/// and a later seal still finds a report committed after the old one.
#[tokio::test]
async fn descendant_parent_anchors_read_only_through_the_parent_seal() {
    let child = SessionId::new("sealed-anchor-child");
    let run = RunId::new("sealed-anchor-child-run");
    let record = record(&child, &run);
    let parent = record.parent_session_id.clone();
    let parent_run = record.parent_run_id.clone();
    let report = haider_protocol::agent::ChildReport {
        agent: record.agent_id.clone(),
        summary: "done".into(),
        verified: haider_protocol::agent::ReportVerification::Verified,
        workspace_revision: None,
    };
    let rows = vec![
        envelope(&parent, 1, Some(&parent_run), unknown(1)),
        envelope(
            &parent,
            2,
            Some(&parent_run),
            serde_json::to_value(EventPayload::AgentSpawned(record.manifest.clone()))
                .expect("spawn payload"),
        ),
        envelope(
            &parent,
            3,
            Some(&parent_run),
            serde_json::to_value(EventPayload::AgentReport(report)).expect("report payload"),
        ),
        envelope(&parent, 4, None, unknown(4)),
        envelope(&parent, 5, None, unknown(5)),
        envelope(&parent, 6, None, unknown(6)),
    ];
    let (_root, store) = store_with(rows).await;
    let _ = crate::sealed_read::take_stats();
    let old = super::super::descendant_stream::descendant_parent_anchors(
        &store,
        &record,
        0,
        2,
        haider_rpc::DescendantParentAnchorsWire::default(),
    )
    .await
    .expect("old seal");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(old.spawn_seq, Some(2));
    assert_eq!(
        old.result_seq, None,
        "the later report is not in the old seal"
    );
    assert_eq!((stats.rows, stats.beyond_seal), (2, 0), "{stats:?}");
    let newer =
        super::super::descendant_stream::descendant_parent_anchors(&store, &record, 2, 6, old)
            .await
            .expect("newer seal");
    let stats = crate::sealed_read::take_stats();
    assert_eq!(newer.spawn_seq, Some(2));
    assert_eq!(newer.result_seq, Some(3));
    assert_eq!((stats.rows, stats.beyond_seal), (4, 0), "{stats:?}");
    store.close().await.expect("close");
}
