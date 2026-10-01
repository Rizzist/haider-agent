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
    WorkerUserCommandScope, worker_queue_consumed_for_test, worker_user_command_scope_for_test,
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
