#![allow(clippy::expect_used)]

use haider_core::{SessionCreateCommand, SqliteStoreHandle, StoreHandle};
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::{AgentId, BranchId, DeviceId, EventId, RunId, SessionId};
use haider_protocol::queue::{QueueChange, QueueDelta, QueueRow};
use haider_protocol::{DeliveryMode, EventPayload};
use serde_json::{Value, json};

use crate::session_hub::{HubStoreHandle, SessionHub, SessionHubConfig};
use crate::worker::{
    DeliveredNudges, WorkerUserCommandScope, worker_delivered_nudges_for_test,
    worker_queue_consumed_for_test, worker_user_command_scope_for_test,
};

fn command_start() -> Value {
    json!({"type":"item","event":"started","item_id":"command-item",
        "item":{"item":"command_execution","call_id":"call","command":"true","status":"in_progress"}})
}

fn command_origin() -> Value {
    json!({"type":"item","event":"completed","item_id":"origin-item",
        "item":{"item":"extension","kind":"user_command_origin_v1",
            "data":{"origin":"user_command","command_item_id":"command-item","call_id":"call"}}})
}

struct ScopeProfile {
    _root: tempfile::TempDir,
    store: SqliteStoreHandle,
    hub: SessionHub,
    lease: HubStoreHandle,
}

impl ScopeProfile {
    async fn close(self) {
        self.hub.shutdown().await.expect("scope hub shutdown");
        self.store.close().await.expect("scope store close");
    }
}

async fn seed_scope(
    terminal_runs: u64,
    commands: Vec<(Value, Option<&str>, Option<&str>)>,
) -> ScopeProfile {
    let root = tempfile::tempdir().expect("command scope profile");
    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("command scope store");
    let hub =
        SessionHub::new(store.clone(), SessionHubConfig::default()).expect("command scope hub");
    let session = SessionId::new("scope-session");
    hub.create_internal_session(SessionCreateCommand {
        command_id: "scope-create".into(),
        resolved_model: None,
        model_catalog_key: None,
        request_digest: "scope-digest".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: root.path().to_string_lossy().into_owned(),
        provider: "fake".into(),
        model: "fake-model".into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
        event_id: EventId::new("scope-created"),
        device_id: DeviceId::new("scope-device"),
    })
    .await
    .expect("create scope session");
    let mut journal = Vec::new();
    let mut add = |run: &str, payload: Value, branch: Option<&str>, agent: Option<&str>| {
        let seq = journal.len() as u64 + 1;
        let mut event: RawEnvelope = serde_json::from_value(json!({
            "schema_version":1,"event_id":format!("scope-{seq}"),"seq":seq,
            "session_id":session,"run_id":run,"device_id":"scope-device",
            "authority_epoch":1,"worker_generation":store.worker_generation(),
            "committed_at_ms":seq,"render":{"ui":false,"durable":true,"prompt":"omit"},
            "payload":payload,
        }))
        .expect("scope envelope");
        event.branch_id = branch.map(BranchId::new);
        event.agent_id = agent.map(AgentId::new);
        journal.push(event);
    };
    for turn in 0..terminal_runs {
        add(&format!("past-{turn}"), command_start(), None, None);
        add(
            &format!("past-{turn}"),
            json!({"type":"run_state","state":"done"}),
            None,
            None,
        );
    }
    add(
        "current",
        json!({"type":"item","event":"completed","item_id":"provider-view",
        "item":{"item":"extension","kind":"provider_view_attempt_v1","data":{"history":"x".repeat(terminal_runs as usize)}}}),
        None,
        None,
    );
    for (payload, branch, agent) in commands {
        add("current", payload, branch, agent);
    }
    store
        .append(&mut journal)
        .await
        .expect("seed command facts");
    let lease = hub
        .acquire_worker_lease(session)
        .await
        .expect("command scope lease");
    ScopeProfile {
        _root: root,
        store,
        hub,
        lease,
    }
}

async fn read_scope(
    terminal_runs: u64,
    commands: Vec<(Value, Option<&str>, Option<&str>)>,
) -> (usize, Result<WorkerUserCommandScope, HaiderError>) {
    let profile = seed_scope(terminal_runs, commands).await;
    let result = worker_user_command_scope_for_test(&profile.lease, &RunId::new("current")).await;
    profile.close().await;
    result
}

/// MUTATION: restoring the whole-session command-origin scan must decode past turns.
#[tokio::test]
async fn worker_command_scope_decodes_only_current_provenance() {
    for terminal_runs in [10, 100, 1000] {
        for (branch, agent) in [
            (None, None),
            (Some("branch"), None),
            (None, Some("agent")),
            (Some("branch"), Some("agent")),
        ] {
            let (rows, result) = read_scope(
                terminal_runs,
                vec![
                    (command_start(), branch, agent),
                    (command_origin(), branch, agent),
                ],
            )
            .await;
            assert_eq!(
                result.expect("valid command origin"),
                Some((branch.map(BranchId::new), agent.map(AgentId::new)))
            );
            assert_eq!(
                rows, 2,
                "{terminal_runs} terminal runs inflated command decoding"
            );
        }
        let (rows, result) = read_scope(terminal_runs, vec![(command_start(), None, None)]).await;
        assert_eq!(rows, 1);
        assert_eq!(result.expect("model tool without user origin"), None);
        let (rows, result) = read_scope(terminal_runs, vec![]).await;
        assert_eq!(rows, 0);
        assert_eq!(result.expect("ordinary provider turn"), None);
    }
}

#[tokio::test]
async fn worker_command_scope_keeps_corruption_checks() {
    let start = || (command_start(), None, None);
    let origin = || (command_origin(), None, None);
    let mut wrong_call = command_origin();
    wrong_call["item"]["data"]["call_id"] = json!("wrong");
    let mut malformed = command_origin();
    malformed["item"]["data"] = json!({});
    for (name, commands) in [
        ("duplicate command", vec![start(), start(), origin()]),
        ("duplicate origin", vec![start(), origin(), origin()]),
        ("missing command", vec![origin()]),
        ("wrong call", vec![start(), (wrong_call, None, None)]),
        (
            "wrong branch",
            vec![start(), (command_origin(), Some("other"), None)],
        ),
        (
            "wrong agent",
            vec![start(), (command_origin(), None, Some("other"))],
        ),
        ("malformed origin", vec![(malformed, None, None)]),
    ] {
        let (_, result) = read_scope(10, commands).await;
        assert_eq!(
            result.expect_err(name).code,
            ErrorCode::StoreCorrupt,
            "{name}"
        );
    }
}

/// MUTATION: restoring the whole-session queue scan decodes unrelated history.
#[tokio::test]
async fn worker_queue_recovery_decodes_only_current_delivery_changes() {
    let id = EventId::new("held-message");
    for terminal_runs in [10, 100, 1000] {
        for (changes, expected) in [
            (vec![], false),
            (vec![QueueChange::Consumed { id: id.clone() }], true),
            (
                vec![
                    QueueChange::Consumed { id: id.clone() },
                    QueueChange::Unknown,
                ],
                true,
            ),
            (
                vec![
                    QueueChange::Consumed { id: id.clone() },
                    QueueChange::Removed { id: id.clone() },
                ],
                false,
            ),
            (
                vec![
                    QueueChange::Consumed { id: id.clone() },
                    QueueChange::PromotedSteer { id: id.clone() },
                ],
                false,
            ),
            (
                vec![
                    QueueChange::Consumed { id: id.clone() },
                    QueueChange::Enqueued {
                        row: QueueRow {
                            id: id.clone(),
                            text: "re-enqueued".into(),
                            mode: DeliveryMode::Queue,
                            ordinal: 1,
                            created_at_ms: 1,
                        },
                    },
                ],
                false,
            ),
        ] {
            let expected_rows = changes.len();
            let facts = changes
                .into_iter()
                .map(|change| {
                    (
                        serde_json::to_value(EventPayload::QueueChanged(QueueDelta {
                            revision: 0,
                            change,
                        }))
                        .expect("queue fact"),
                        None,
                        None,
                    )
                })
                .collect();
            let profile = seed_scope(terminal_runs, facts).await;
            let (rows, result) =
                worker_queue_consumed_for_test(&profile.lease, &RunId::new("current")).await;
            assert_eq!(result.expect("queue recovery"), expected);
            assert_eq!(
                rows, expected_rows,
                "{terminal_runs} terminal runs inflated queue recovery"
            );
            profile.close().await;
        }
    }
}

fn nudge_facts() -> Vec<Value> {
    vec![
        serde_json::to_value(EventPayload::UserMessage {
            text: "human input".into(),
            attachments: vec![],
            mode: DeliveryMode::Steer,
        })
        .expect("human input"),
        json!({"type":"peer.message","msg_id":"peer-input",
            "from":{"id":"sender","name":"teammate","kind":"haider_session","trust":"verified_haider"},
            "to":"scope-session","message":"peer input","queued_at":1,"expires_at":0}),
        serde_json::to_value(EventPayload::UserMessage {
            text: "subturn input".into(),
            attachments: vec![],
            mode: DeliveryMode::Subturn,
        })
        .expect("subturn input"),
    ]
}

/// MUTATION: seeding accepted-message IDs by replaying the journal must fail
/// this bound, including supervisor re-creation after an idle retirement.
#[tokio::test]
async fn worker_nudge_seed_decodes_no_terminal_history() {
    for terminal_runs in [10, 100, 1000] {
        let facts = nudge_facts()
            .into_iter()
            .map(|fact| (fact, None, None))
            .collect();
        let profile = seed_scope(terminal_runs, facts).await;
        let head = StoreHandle::latest_seq(&profile.store, profile.lease.session_id())
            .await
            .expect("durable boundary");
        let journal =
            StoreHandle::read(&profile.store, profile.lease.session_id(), 0, head as usize)
                .await
                .expect("journal oracle");
        let mut old_messages = journal
            .iter()
            .filter_map(|event| {
                matches!(
                    event.payload.decode_event().expect("valid journal"),
                    EventPayload::UserMessage { .. } | EventPayload::PeerMessage(_)
                )
                .then_some(event.seq)
            })
            .collect::<Vec<_>>();
        assert_eq!(old_messages.len(), 3, "human, peer and subturn fixtures");
        for restart in 0..2 {
            let captured_head = StoreHandle::latest_seq(&profile.store, profile.lease.session_id())
                .await
                .expect("restart boundary");
            let (rows, tracker) = worker_delivered_nudges_for_test(&profile.lease).await;
            let mut tracker = tracker.expect("restarted supervisor seed");
            assert_eq!(
                rows, 0,
                "{terminal_runs} terminal runs inflated nudge seed decoding"
            );
            for sequence in &old_messages {
                tracker
                    .deliver(*sequence, || panic!("compiled message delivered twice"))
                    .expect("old receipt is an idempotent no-op");
            }
            assert!(
                !tracker.contains(&0),
                "synthetic zero is not a durable receipt"
            );
            let mut later = journal
                .iter()
                .filter(|event| old_messages.contains(&event.seq))
                .cloned()
                .collect::<Vec<_>>();
            for (index, event) in later.iter_mut().enumerate() {
                event.event_id = EventId::new(format!("later-{restart}-{index}"));
                event.seq = 0;
            }
            StoreHandle::append(&profile.store, &mut later)
                .await
                .expect("append after boundary");
            let mut delivered = Vec::new();
            for event in &later {
                assert!(event.seq > captured_head);
                assert!(
                    !tracker.contains(&event.seq),
                    "new committed input remains deliverable"
                );
                tracker
                    .deliver(event.seq, || {
                        delivered.push(event.seq);
                        Ok(())
                    })
                    .expect("deliver newly committed human/peer/subturn");
                tracker
                    .deliver(event.seq, || panic!("new receipt delivered twice"))
                    .expect("new receipt retry is idempotent");
                old_messages.push(event.seq);
            }
            assert_eq!(delivered.len(), 3);
        }
        profile.close().await;
    }
}

#[test]
fn worker_nudge_delivery_keeps_future_retries_and_idempotency() {
    let mut tracker = DeliveredNudges::default();
    let mut delivered = Vec::new();
    for sequence in [0, 1, 2, u64::MAX] {
        let error = tracker
            .deliver(sequence, || {
                Err(HaiderError::new(
                    ErrorCode::RunNotActive,
                    "delivery failed",
                    false,
                ))
            })
            .expect_err("failed delivery remains retryable");
        assert_eq!(error.code, ErrorCode::RunNotActive);
        assert!(!tracker.contains(&sequence));
        tracker
            .deliver(sequence, || {
                delivered.push(sequence);
                Ok(())
            })
            .expect("retry succeeds");
        tracker
            .deliver(sequence, || panic!("successful delivery duplicated"))
            .expect("successful delivery is idempotent");
    }
    assert_eq!(delivered, vec![0, 1, 2, u64::MAX]);
}
