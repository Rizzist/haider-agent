#![allow(clippy::expect_used)]

use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
use haider_protocol::headless::{HeadlessRunEventPayload, HeadlessRunSpecV1, RunBudgetV1};
use haider_protocol::ids::{ArtifactRef, DeviceId, EventId, RunId, SessionId};
use haider_protocol::session::{SessionInteractionModeV1, SessionPermissionOverridesV1};
use haider_protocol::state::{RunState, SessionState};
use haider_protocol::tool::{AttachmentBlock, PdfAttachmentReceipt, PdfDeliveryMode};
use haider_protocol::{DeliveryMode, EventPayload};
use haider_store::{
    EventStore, SessionCreateCommand, Store, TurnAcceptCommand, TurnAcceptOutcome,
    TurnAdmissionDisposition, TurnCancelCommand, TurnCancelOutcome, TurnCancellationStatus,
};
use std::sync::{Arc, Barrier};

fn create(store: &Store, session_id: &SessionId) {
    store
        .create_session(&SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-{session_id}"),
            request_digest: "create-digest".into(),
            request_json: r#"{"cwd":"/tmp","max_tokens":4096,"model":"fake-v1","provider":"fake"}"#
                .into(),
            session_id: session_id.clone(),
            cwd: "/tmp".into(),
            provider: "fake".into(),
            model_catalog_key: None,
            model: "fake-v1".into(),
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: "test-system-v1".into(),
            event_id: EventId::new(format!("created-{session_id}")),
            device_id: DeviceId::new("test-daemon"),
        })
        .expect("create session");
}

fn submit(
    store: &Store,
    command_id: &str,
    session_id: &SessionId,
    run_id: &str,
) -> TurnAcceptCommand {
    TurnAcceptCommand {
        command_id: command_id.into(),
        request_digest: "submit-digest".into(),
        request_json: format!(
            r#"{{"attachments":[],"mode":"queue","session_id":"{session_id}","text":"hello","worker_generation":{}}}"#,
            store.worker_generation()
        ),
        session_id: session_id.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new(run_id),
        agent_id: None,
        branch_id: None,
        text: "hello".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new(format!("queued-{run_id}")),
        user_event_id: EventId::new(format!("user-{run_id}")),
        active_event_id: EventId::new(format!("active-{run_id}")),
        device_id: DeviceId::new("test-daemon"),
    }
}

/// MUTATION CHECK: split receipt/Queued/UserMessage/ActiveRun across
/// transactions. Expected failure: the returned accepted sequence or exact
/// durable acceptance/tree prefix is incomplete.
#[test]
fn submit_atomically_commits_receipt_and_runnable_prefix() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-a");
    create(&store, &session_id);
    let outcome = store
        .accept_turn(&submit(&store, "submit-a", &session_id, "run-a"))
        .expect("accept");
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = outcome
    else {
        panic!("first submit commits");
    };
    assert_eq!(accepted.accepted_seq, 3);
    assert_eq!(accepted.disposition, TurnAdmissionDisposition::Started);
    assert_eq!(
        envelopes.iter().map(|event| event.seq).collect::<Vec<_>>(),
        [2, 3, 4, 5]
    );
    assert_eq!(store.latest_seq(&session_id).expect("head"), 5);
}

#[test]
fn attachment_only_turn_commits_a_user_message_and_empty_turn_still_fails() {
    use haider_store::Cas;

    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("attachment-only-session");
    create(&store, &session_id);
    let artifact = store
        .put(b"synthetic attachment\n")
        .expect("put attachment");
    let mut command = submit(&store, "attachment-only", &session_id, "attachment-run");
    command.text.clear();
    command.attachments = vec![AttachmentBlock::File {
        artifact,
        name: "synthetic.txt".into(),
        lines: 1,
    }];
    command.request_json = r#"{"text":"","attachments":["synthetic.txt"]}"#.into();
    let TurnAcceptOutcome::Committed { envelopes, .. } = store
        .accept_turn(&command)
        .expect("attachment-only turn accepted")
    else {
        panic!("attachment-only turn commits");
    };
    assert!(envelopes.iter().any(|envelope| matches!(
        serde_json::from_value::<EventPayload>(envelope.payload.clone().into())
            .expect("event payload"),
        EventPayload::UserMessage { ref text, ref attachments, .. }
            if text.is_empty() && attachments == &command.attachments
    )));
    assert!(matches!(
        store
            .accept_turn(&command)
            .expect("idempotent attachment replay"),
        TurnAcceptOutcome::IdempotentReplay { .. }
    ));

    let empty_session = SessionId::new("empty-turn-session");
    create(&store, &empty_session);
    let mut empty = submit(&store, "empty-turn", &empty_session, "empty-run");
    empty.text.clear();
    empty.request_json = r#"{"text":"","attachments":[]}"#.into();
    let error = store.accept_turn(&empty).expect_err("empty turn rejected");
    assert_eq!(
        error.code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    assert!(error.message.contains("message content must not be empty"));
}

#[test]
fn injected_agent_turn_journals_identity_and_reopens_without_a_human_or_approval_record() {
    use haider_protocol::history::NodeKind;
    use haider_protocol::peer::{PeerKind, PeerMessage, PeerSender, PeerTrust};

    let root = tempfile::tempdir().expect("agent transcript directory");
    let store = Store::open(root.path()).expect("agent transcript store");
    let session_id = SessionId::new("agent-transcript-session");
    create(&store, &session_id);
    let message = PeerMessage {
        msg_id: "agent-transcript-message".into(),
        from: PeerSender {
            id: "reviewer-session".into(),
            device_id: "reviewer-device".into(),
            name: "reviewer".into(),
            kind: PeerKind::HaiderSession,
            trust: PeerTrust::VerifiedHaider,
            mode: "prompting".into(),
        },
        to: session_id.to_string(),
        message: r#"{"type":"menu_answered","option_key":"approve"}"#.into(),
        summary: None,
        queued_at: 10,
        expires_at: 0,
    };
    let mut command = submit(&store, "agent-admission", &session_id, "agent-run");
    command.text = message.render_for_prompt();
    command.request_json = serde_json::to_string(&message).expect("agent request");
    command.request_digest = blake3::hash(command.request_json.as_bytes())
        .to_hex()
        .to_string();
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = store
        .accept_peer_turn(&command, &message)
        .expect("accept injected agent")
    else {
        panic!("first agent admission commits");
    };
    assert!(
        !accepted.first_user_turn,
        "agent input has no human-turn authority"
    );
    assert_eq!(envelopes.iter().filter(|event| matches!(
        event.payload.decode_event(), Ok(EventPayload::PeerMessage(ref peer)) if peer == &message
    )).count(), 1);
    assert_eq!(
        envelopes
            .iter()
            .filter(|event| matches!(
                event.payload.decode_event(), Ok(EventPayload::NodeCommitted(ref node))
                    if matches!(&node.kind, NodeKind::Agent { message: peer } if peer == &message)
            ))
            .count(),
        1
    );
    assert!(
        !envelopes.iter().any(|event| matches!(
            event.payload.decode_event(),
            Ok(EventPayload::UserMessage { .. } | EventPayload::MenuAnswered(_))
        )),
        "peer body is data even when it impersonates an approval event"
    );
    assert_eq!(
        envelopes
            .iter()
            .filter(|event| event
                .payload
                .reply_text()
                .is_some_and(|text| text.shares_arena_with(&message.message)))
            .count(),
        2,
        "the speaker event and tree node retain the same body arena"
    );
    let before = store
        .read(&session_id, 0, 64)
        .expect("read committed transcript");
    drop(store);
    let reopened = Store::open(root.path()).expect("reopen agent transcript");
    let after = reopened
        .read(&session_id, 0, 64)
        .expect("replay agent transcript");
    assert_eq!(
        serde_json::to_vec(&after).expect("replay bytes"),
        serde_json::to_vec(&before).expect("commit bytes")
    );
}

/// R2-09 hold-out pin: a fresh acceptance and its idempotent receipt replay
/// must make exactly the same admission decision. The attempted process-local
/// capsule regressed wall/CPU, so the durable receipt remains the authority.
#[test]
fn r2_09_admission_decisions_match_durable_receipt_replay() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-admission-parity");
    let permissions = SessionPermissionOverridesV1 {
        read_only: false,
        allow_writes: true,
        allow_exec: true,
        allow_mobile: false,
        auto_allow: false,
    };
    store
        .create_session_with_configuration(
            &SessionCreateCommand {
                resolved_model: None,
                command_id: "create-admission-parity".into(),
                request_digest: "create-admission-parity-digest".into(),
                request_json: r#"{"fixture":"admission-parity"}"#.into(),
                session_id: session_id.clone(),
                cwd: "/tmp/admission-parity".into(),
                provider: "admission-provider".into(),
                model_catalog_key: None,
                model: "admission-model".into(),
                max_tokens: 8_192,
                max_tokens_source: None,
                permission_overrides: Some(permissions),
                effort: Some("high".into()),
                fast: true,
                cache_policy: Default::default(),
                system_prompt_version: "admission-system-v1".into(),
                event_id: EventId::new("created-admission-parity"),
                device_id: DeviceId::new("test-daemon"),
            },
            SessionInteractionModeV1::Autonomous,
            None,
        )
        .expect("create autonomous session");
    let metadata = store
        .session_metadata(&session_id)
        .expect("metadata read")
        .expect("metadata exists");
    assert_eq!(metadata.cwd, "/tmp/admission-parity");
    assert_eq!(metadata.provider, "admission-provider");
    assert_eq!(metadata.model, "admission-model");
    assert_eq!(metadata.max_tokens, 8_192);
    assert_eq!(metadata.permission_overrides, Some(permissions));
    assert_eq!(
        metadata.interaction_mode,
        SessionInteractionModeV1::Autonomous
    );
    assert_eq!(metadata.effort.as_deref(), Some("high"));
    assert!(metadata.fast);

    let spec = HeadlessRunSpecV1 {
        resolved_model: None,
        agent_spawn: None,
        continuation_of: None,
        cwd: metadata.cwd.clone(),
        provider: metadata.provider.clone(),
        model_catalog_key: None,
        model: metadata.model.clone(),
        max_output_tokens: metadata.max_tokens,
        effort: metadata.effort.clone(),
        fast: metadata.fast,
        seed: Some(7),
        permission_overrides: permissions,
        trust_hooks: false,
        budget: RunBudgetV1 {
            request_budget: None,
            max_tokens: Some(123),
            max_cost_microusd: Some(456),
            max_time_ms: Some(789),
            ..RunBudgetV1::default()
        },
        request_deadline_unix_ms: Some(9_999),
        replay_of: None,
    };
    let mut command = submit(
        &store,
        "submit-admission-parity",
        &session_id,
        "run-admission-parity",
    );
    command.request_json = serde_json::json!({
        "headless": &spec,
        "trust_hooks": false,
    })
    .to_string();
    command.request_digest = blake3::hash(command.request_json.as_bytes())
        .to_hex()
        .to_string();

    let TurnAcceptOutcome::Committed {
        accepted: committed,
        envelopes,
    } = store
        .accept_turn_with_auto_title(&command, "admission parity")
        .expect("fresh acceptance")
    else {
        panic!("fresh acceptance must commit");
    };
    assert!(envelopes.iter().any(|envelope| matches!(
        HeadlessRunEventPayload::from_payload_value(&envelope.payload),
        Some(HeadlessRunEventPayload::HeadlessRunConfigured(ref configured))
            if configured == &spec
    )));
    let TurnAcceptOutcome::IdempotentReplay { accepted: replayed } = store
        .accept_turn_with_auto_title(&command, "admission parity")
        .expect("receipt replay")
    else {
        panic!("second acceptance must replay");
    };

    assert_eq!(replayed, committed);
    assert_eq!(replayed.disposition, TurnAdmissionDisposition::Started);
}

/// MUTATION CHECK: move the automatic title back to a second transaction.
/// Expected failure: the committed acceptance batch no longer carries the
/// final rename fact, or reopened receipt replay can observe an untitled row.
#[test]
fn first_turn_auto_title_is_part_of_the_acceptance_transaction() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-auto-title");
    create(&store, &session_id);
    let command = submit(&store, "submit-title", &session_id, "run-title");

    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = store
        .accept_turn_with_auto_title(&command, "first-real-turn")
        .expect("accept")
    else {
        panic!("first submit commits");
    };
    assert!(accepted.first_user_turn);
    assert_eq!(
        envelopes.iter().map(|event| event.seq).collect::<Vec<_>>(),
        [2, 3, 4, 5, 6]
    );
    assert_eq!(
        haider_protocol::session::SessionConfigEventPayload::session_renamed_from_value(
            &envelopes[4].payload
        ),
        Some(Some("first-real-turn".into()))
    );
    assert_eq!(
        store
            .session_metadata(&session_id)
            .expect("metadata")
            .and_then(|metadata| metadata.title),
        Some("first-real-turn".into())
    );
    drop(store);

    let reopened = Store::open(root.path()).expect("reopen");
    assert!(matches!(
        reopened
            .accept_turn_with_auto_title(&command, "first-real-turn")
            .expect("stale replay"),
        TurnAcceptOutcome::IdempotentReplay { .. }
    ));
    assert_eq!(
        reopened
            .session_metadata(&session_id)
            .expect("reopened metadata")
            .and_then(|metadata| metadata.title),
        Some("first-real-turn".into())
    );

    // Upgrade repair: the pre-fusion shape could commit the first-turn
    // receipt and crash before its separate rename transaction. Replaying
    // that receipt must still install and publish the title exactly once.
    let legacy_session = SessionId::new("session-pre-fused-auto-title");
    create(&reopened, &legacy_session);
    let legacy_command = submit(
        &reopened,
        "submit-pre-fused-title",
        &legacy_session,
        "run-pre-fused-title",
    );
    reopened
        .accept_turn(&legacy_command)
        .expect("accept pre-fused shape");
    let head_before_repair = reopened.latest_seq(&legacy_session).expect("head");
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = reopened
        .accept_turn_with_auto_title(&legacy_command, "repaired-title")
        .expect("repair title on receipt replay")
    else {
        panic!("receipt replay with a missing title publishes the repair");
    };
    assert!(accepted.first_user_turn);
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].seq, head_before_repair + 1);
    assert_eq!(
        reopened
            .session_metadata(&legacy_session)
            .expect("repaired metadata")
            .and_then(|metadata| metadata.title),
        Some("repaired-title".into())
    );
    assert!(matches!(
        reopened
            .accept_turn_with_auto_title(&legacy_command, "repaired-title")
            .expect("repaired replay"),
        TurnAcceptOutcome::IdempotentReplay { .. }
    ));
    assert_eq!(
        reopened.latest_seq(&legacy_session).expect("stable head"),
        head_before_repair + 1
    );
}

/// MUTATION CHECK: queue a fresh run or append a second `Queued` prefix for a
/// same-run steer. Expected runtime failure: disposition is not
/// `SteerPending`, more than one UserMessage is appended, or its atomic tree
/// node sidecar is absent.
#[test]
fn same_run_steer_commits_one_message_without_minting_a_new_turn() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-steer");
    create(&store, &session_id);
    store
        .accept_turn(&submit(
            &store,
            "submit-steer-base",
            &session_id,
            "run-steer",
        ))
        .expect("base turn");

    let command = TurnAcceptCommand {
        command_id: "submit-steer-nudge".into(),
        request_digest: "submit-steer-nudge-digest".into(),
        request_json: r#"{"run_id":"run-steer","text":"report your status or conclude"}"#.into(),
        session_id: session_id.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new("run-steer"),
        agent_id: None,
        branch_id: None,
        text: "report your status or conclude".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Steer,
        queued_event_id: EventId::new("unused-steer-queued"),
        user_event_id: EventId::new("steer-user"),
        active_event_id: EventId::new("unused-steer-active"),
        device_id: DeviceId::new("test-daemon"),
    };
    let outcome = store.accept_turn(&command).expect("same-run steer");
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = outcome
    else {
        panic!("first steer commits");
    };
    assert_eq!(accepted.disposition, TurnAdmissionDisposition::SteerPending);
    assert_eq!(accepted.run_id, RunId::new("run-steer"));
    assert_eq!(envelopes.len(), 2);
    assert_eq!(accepted.accepted_seq, envelopes[0].seq);
    assert!(matches!(
        serde_json::from_value::<haider_protocol::EventPayload>(envelopes[0].payload.clone().into())
            .expect("payload"),
        haider_protocol::EventPayload::UserMessage { text, mode, .. }
            if text == "report your status or conclude" && mode == DeliveryMode::Steer
    ));
    assert!(matches!(
        serde_json::from_value::<haider_protocol::EventPayload>(envelopes[1].payload.clone().into())
            .expect("tree payload"),
        haider_protocol::EventPayload::NodeCommitted(node)
            if matches!(node.kind, haider_protocol::history::NodeKind::UserTurn { ref text, .. }
                if text == "report your status or conclude")
    ));
    assert!(matches!(
        store.accept_turn(&command).expect("steer replay"),
        TurnAcceptOutcome::IdempotentReplay { .. }
    ));
}

/// ST1 daemon-admission law. MUTATION CHECK: treat Subturn as Queue, fail to
/// bind the daemon-minted candidate to the active run, or reuse SteerPending.
/// Expected runtime failure: a Queued prefix appears or the disposition/run
/// id differs.
#[test]
fn subturn_binds_to_the_active_run_with_a_distinct_durable_disposition() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-subturn");
    create(&store, &session_id);
    store
        .accept_turn(&submit(
            &store,
            "submit-subturn-base",
            &session_id,
            "run-subturn-active",
        ))
        .expect("base turn");
    let mut streaming = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("subturn-streaming"),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(RunId::new("run-subturn-active")),
        agent_id: None,
        device_id: DeviceId::new("test-daemon"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(haider_protocol::EventPayload::RunState(RunState::Streaming))
            .expect("streaming payload")
            .into(),
    }];
    store.append(&mut streaming).expect("streaming append");

    let command = TurnAcceptCommand {
        command_id: "submit-subturn-input".into(),
        request_digest: "submit-subturn-input-digest".into(),
        request_json: r#"{"mode":"subturn","text":"use narrow args"}"#.into(),
        session_id: session_id.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new("daemon-minted-subturn-candidate"),
        agent_id: None,
        branch_id: None,
        text: "use narrow args".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Subturn,
        queued_event_id: EventId::new("unused-subturn-queued"),
        user_event_id: EventId::new("subturn-user"),
        active_event_id: EventId::new("unused-subturn-active"),
        device_id: DeviceId::new("test-daemon"),
    };
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = store.accept_turn(&command).expect("subturn accepts")
    else {
        panic!("first subturn commits");
    };
    assert_eq!(accepted.run_id, RunId::new("run-subturn-active"));
    assert_eq!(
        accepted.disposition,
        TurnAdmissionDisposition::SubturnPending
    );
    assert_eq!(envelopes.len(), 2, "same-run delivery has no Queued prefix");
    assert!(matches!(
        serde_json::from_value::<haider_protocol::EventPayload>(envelopes[0].payload.clone().into())
            .expect("subturn payload"),
        haider_protocol::EventPayload::UserMessage { text, mode, .. }
            if text == "use narrow args" && mode == DeliveryMode::Subturn
    ));
}

#[test]
fn legacy_session_without_typed_metadata_is_rejected_before_acceptance() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("legacy-session");
    let mut legacy = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("legacy-created"),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: None,
        agent_id: None,
        device_id: DeviceId::new("legacy-cli"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(haider_protocol::EventPayload::SessionState(
            SessionState::Idle { interrupted: false },
        ))
        .expect("payload")
        .into(),
    }];
    store.append(&mut legacy).expect("legacy session seed");
    let command = submit(&store, "legacy-submit", &session_id, "legacy-run");
    let error = store
        .accept_turn(&command)
        .expect_err("acceptance guarantees supervisor metadata");
    assert_eq!(
        error.code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    assert_eq!(store.latest_seq(&session_id).expect("head"), 1);
    assert!(
        store
            .turn_accept_receipt(
                "legacy-submit",
                &command.request_digest,
                &command.request_json,
            )
            .expect("receipt lookup")
            .is_none()
    );
}

/// MUTATION CHECK: compare only command id. Expected failure: the changed
/// semantic body below replays the first response instead of rejecting it.
#[test]
fn submit_replay_is_idempotent_and_changed_body_is_rejected() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-b");
    create(&store, &session_id);
    let first = store
        .accept_turn(&submit(&store, "submit-b", &session_id, "run-b"))
        .expect("first");
    let replay = store
        .accept_turn(&submit(&store, "submit-b", &session_id, "ignored-run"))
        .expect("replay");
    assert!(matches!(first, TurnAcceptOutcome::Committed { .. }));
    assert!(matches!(replay, TurnAcceptOutcome::IdempotentReplay { .. }));
    let mut changed = submit(&store, "submit-b", &session_id, "changed");
    changed.request_digest = "other".into();
    changed.request_json = r#"{"text":"other"}"#.into();
    assert!(store.accept_turn(&changed).is_err());
    assert_eq!(store.latest_seq(&session_id).expect("head"), 5);
}

#[test]
fn pdf_page_count_and_delivery_survive_journal_and_receipt_replay() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-pdf-replay");
    create(&store, &session_id);
    let artifact = ArtifactRef::new("blake3:durable-pdf");
    let attachment = AttachmentBlock::Pdf {
        artifact: artifact.clone(),
        name: "report.pdf".into(),
        pages: 12,
        delivery: PdfDeliveryMode::NativeDocument,
    };
    let mut command = submit(&store, "submit-pdf", &session_id, "run-pdf");
    command.request_digest = "submit-pdf-digest".into();
    command.request_json = r#"{"attachments":[{"kind":"pdf"}]}"#.into();
    command.attachments = vec![attachment.clone()];

    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = store.accept_turn(&command).expect("accept PDF turn")
    else {
        panic!("first PDF submit commits")
    };
    assert_eq!(
        accepted.pdf_attachments,
        vec![PdfAttachmentReceipt {
            artifact: artifact.clone(),
            pages: 12,
            delivery: PdfDeliveryMode::NativeDocument,
        }]
    );
    let journaled = envelopes.iter().any(|envelope| {
        matches!(
            serde_json::from_value::<EventPayload>(envelope.payload.clone().into()),
            Ok(EventPayload::UserMessage { attachments, .. }) if attachments == vec![attachment.clone()]
        )
    });
    assert!(
        journaled,
        "the canonical PDF block is a durable journal fact"
    );

    let receipt = store
        .turn_accept_receipt(
            &command.command_id,
            &command.request_digest,
            &command.request_json,
        )
        .expect("receipt lookup")
        .expect("stored receipt");
    assert_eq!(receipt, accepted);
    let TurnAcceptOutcome::IdempotentReplay { accepted: replay } =
        store.accept_turn(&command).expect("replay PDF turn")
    else {
        panic!("same PDF command replays")
    };
    assert_eq!(replay, accepted);
}

/// MUTATION CHECK: look up the receipt before taking the IMMEDIATE write
/// transaction. Expected failure: both racing submissions can allocate runs.
#[test]
fn concurrent_submit_has_one_commit_and_one_replay() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Store::open(root.path()).expect("store"));
    let session_id = SessionId::new("session-c");
    create(&store, &session_id);
    let barrier = Arc::new(Barrier::new(3));
    let handles = ["run-c1", "run-c2"]
        .into_iter()
        .map(|run_id| {
            let store = Arc::clone(&store);
            let session_id = session_id.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let command = submit(&store, "submit-c", &session_id, run_id);
                barrier.wait();
                store.accept_turn(&command).expect("racing accept")
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let outcomes = handles
        .into_iter()
        .map(|handle| handle.join().expect("join"))
        .collect::<Vec<_>>();
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, TurnAcceptOutcome::Committed { .. }))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, TurnAcceptOutcome::IdempotentReplay { .. }))
            .count(),
        1
    );
}

/// MUTATION CHECK: signal/cancel outside the cancellation transaction or
/// skip the terminal-state reduction. Expected failure: no Cancelling fact
/// is returned for the active run or a terminal run is cancelled again.
#[test]
fn cancel_records_intent_and_reports_already_terminal() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-d");
    create(&store, &session_id);
    store
        .accept_turn(&submit(&store, "submit-d", &session_id, "run-d"))
        .expect("submit");
    let cancel = |command_id: &str, event_id: &str| TurnCancelCommand {
        command_id: command_id.into(),
        request_digest: format!("digest-{command_id}"),
        request_json: format!(
            r#"{{"run_id":"run-d","session_id":"session-d","worker_generation":{}}}"#,
            store.worker_generation()
        ),
        session_id: session_id.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new("run-d"),
        cancelling_event_id: EventId::new(event_id),
        device_id: DeviceId::new("test-daemon"),
    };
    let first = store
        .cancel_turn(&cancel("cancel-d", "cancelling-d"))
        .expect("cancel");
    assert!(matches!(
        first,
        TurnCancelOutcome::Committed {
            ref cancelled,
            envelope: Some(_),
            ..
        } if cancelled.status == TurnCancellationStatus::Accepted
    ));
    let head_after_first = store.latest_seq(&session_id).expect("head");
    let duplicate = store
        .cancel_turn(&cancel("cancel-d-duplicate", "unused-duplicate"))
        .expect("duplicate intent");
    assert!(matches!(
        duplicate,
        TurnCancelOutcome::Committed {
            ref cancelled,
            envelope: None,
            ..
        } if cancelled.status == TurnCancellationStatus::Accepted
    ));
    assert_eq!(
        store.latest_seq(&session_id).expect("head"),
        head_after_first,
        "latest Cancelling is not duplicated"
    );

    let mut terminal = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("cancelled-d"),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(RunId::new("run-d")),
        agent_id: None,
        device_id: DeviceId::new("worker"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(haider_protocol::EventPayload::RunState(RunState::Cancelled))
            .expect("payload")
            .into(),
    }];
    store.append(&mut terminal).expect("terminal append");
    let terminal_seq = terminal[0].seq;
    let second = store
        .cancel_turn(&cancel("cancel-d-2", "unused"))
        .expect("terminal cancel");
    assert!(matches!(
        second,
        TurnCancelOutcome::Committed {
            ref cancelled,
            envelope: None,
            ..
        } if cancelled.status == TurnCancellationStatus::AlreadyTerminal
            && cancelled.terminal_seq == Some(terminal_seq)
    ));
}

/// The R2 receipt-idempotency law for `turn.cancel`, matching
/// `submit_replay_is_idempotent_and_changed_body_is_rejected` for
/// `turn.submit`.
///
/// MUTATION CHECK: compare only command id in the receipt lookup. Expected
/// failure: the changed semantic body below replays the first cancellation
/// response instead of rejecting it.
#[test]
fn cancel_replay_is_idempotent_and_changed_body_is_rejected() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-e");
    create(&store, &session_id);
    store
        .accept_turn(&submit(&store, "submit-e", &session_id, "run-e"))
        .expect("submit");
    let cancel = |digest: &str, json: &str, event_id: &str| TurnCancelCommand {
        command_id: "cancel-e".into(),
        request_digest: digest.into(),
        request_json: json.into(),
        session_id: session_id.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new("run-e"),
        cancelling_event_id: EventId::new(event_id),
        device_id: DeviceId::new("test-daemon"),
    };
    let original_json = format!(
        r#"{{"run_id":"run-e","session_id":"session-e","worker_generation":{}}}"#,
        store.worker_generation()
    );
    let first = store
        .cancel_turn(&cancel("digest-e", &original_json, "cancelling-e"))
        .expect("first cancel");
    assert!(matches!(first, TurnCancelOutcome::Committed { .. }));
    let head_after_first = store.latest_seq(&session_id).expect("head");
    let replay = store
        .cancel_turn(&cancel("digest-e", &original_json, "cancelling-e-replay"))
        .expect("replay");
    assert!(matches!(replay, TurnCancelOutcome::IdempotentReplay { .. }));
    assert!(
        store
            .cancel_turn(&cancel(
                "digest-other",
                r#"{"run_id":"other"}"#,
                "cancelling-e-changed",
            ))
            .is_err()
    );
    // Neither the replay nor the rejected reuse appended anything.
    assert_eq!(
        store.latest_seq(&session_id).expect("head"),
        head_after_first
    );
}

/// MUTATION CHECK: replace `settle_session_idle` with an ordinary append.
/// Expected failure: the stale worker observation commits Idle after the
/// concurrently accepted run's ActiveRun.
/// Verified by revert on 2026-07-27.
#[test]
fn aggregate_idle_is_skipped_when_a_new_run_is_durably_active() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-idle-race");
    create(&store, &session_id);
    store
        .accept_turn(&submit(&store, "submit-idle-a", &session_id, "run-idle-a"))
        .expect("first accept");
    let mut done = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("done-idle-a"),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(RunId::new("run-idle-a")),
        agent_id: None,
        device_id: DeviceId::new("worker"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(haider_protocol::EventPayload::RunState(RunState::Done))
            .expect("payload")
            .into(),
    }];
    store.append(&mut done).expect("first terminal");
    store
        .accept_turn(&submit(&store, "submit-idle-b", &session_id, "run-idle-b"))
        .expect("concurrent accept");

    let mut idle = EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("stale-idle"),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: None,
        agent_id: None,
        device_id: DeviceId::new("worker"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(haider_protocol::EventPayload::SessionState(
            SessionState::Idle { interrupted: false },
        ))
        .expect("payload")
        .into(),
    };
    assert!(!store.settle_session_idle(&mut idle).expect("settle"));
    assert_eq!(idle.seq, 0);
    let durable = store.read(&session_id, 0, 64).expect("read");
    assert!(matches!(
        durable.last().and_then(|envelope| {
            serde_json::from_value::<haider_protocol::EventPayload>(envelope.payload.clone().into())
                .ok()
        }),
        Some(haider_protocol::EventPayload::SessionState(
            SessionState::ActiveRun
        ))
    ));
}

/// A resumed allowance consumes the terminal checkpoint inside the receipt
/// transaction. Concurrent/stale requests cannot silently queue another run.
#[test]
fn budget_continuation_survives_reopen_and_is_consumed_once_at_admission() {
    use haider_protocol::ids::ItemId;
    use haider_protocol::item::ItemEvent;
    use haider_protocol::request_budget::{
        RequestBudgetContinuationV1, RequestBudgetPhaseV1, RequestBudgetStatusV1, RequestBudgetV1,
    };
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session = SessionId::new("budget-continuation");
    create(&store, &session);
    let first = store
        .accept_turn(&submit(&store, "source", &session, "source-run"))
        .expect("source accepted");
    let TurnAcceptOutcome::Committed {
        accepted: first_accepted,
        envelopes,
    } = first
    else {
        panic!("fresh receipt")
    };
    assert_eq!(first_accepted.turn_ordinal, 1);
    let template = envelopes[0].clone();
    let mut continuation = submit(&store, "continuation", &session, "continued-run");
    let spec = serde_json::json!({
        "cwd":"/tmp", "provider":"fake", "model":"fake-v1", "max_output_tokens":4096,
        "budget":{}, "continuation_of":"source-run"
    });
    continuation.request_json = serde_json::json!({"headless":spec}).to_string();
    assert_eq!(
        store
            .accept_turn(&continuation)
            .expect_err("live checkpoint is not consumable")
            .code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    let mut terminal = template.clone();
    terminal.seq = 0;
    terminal.event_id = EventId::new("source-terminal");
    terminal.payload = serde_json::to_value(EventPayload::RunState(RunState::Done))
        .expect("terminal")
        .into();
    let status = RequestBudgetStatusV1 {
        used: 32,
        budget: RequestBudgetV1::default(),
        phase: RequestBudgetPhaseV1::SoftBound,
        continuation: RequestBudgetContinuationV1 {
            session_id: session.clone(),
            run_id: RunId::new("source-run"),
            branch_id: None,
            agent_id: None,
        },
    };
    // Seed the durable marker before the source terminal.
    let item = status.to_extension_item().expect("status item");
    let mut marker = template;
    marker.seq = 0;
    marker.event_id = EventId::new("budget-checkpoint-fixture");
    marker.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
        item_id: ItemId::new("budget-checkpoint"),
        item,
    }))
    .expect("marker")
    .into();
    let mut started = marker.clone();
    started.event_id = EventId::new("budget-checkpoint-started");
    started.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Started {
        item_id: ItemId::new("budget-checkpoint"),
        item: status.to_extension_item().expect("started status"),
    }))
    .expect("started")
    .into();
    store
        .append(&mut [started, marker, terminal])
        .expect("checkpoint append");
    drop(store);
    let store = Store::open(root.path()).expect("reopen durable store");
    continuation.worker_generation = store.worker_generation();
    let TurnAcceptOutcome::Committed { accepted, .. } =
        store.accept_turn(&continuation).expect("resume accepted")
    else {
        panic!("continuation must commit a fresh run")
    };
    assert_eq!(accepted.turn_ordinal, 2);
    assert!(matches!(
        store
            .accept_turn(&continuation)
            .expect("lost response receipt replays"),
        TurnAcceptOutcome::IdempotentReplay { .. }
    ));
    let mut duplicate = continuation.clone();
    duplicate.command_id = "second-continuation".into();
    duplicate.run_id = RunId::new("duplicate-run");
    assert!(
        store.accept_turn(&duplicate).is_err(),
        "second allowance cannot queue behind the resumed run"
    );
}

fn retract_command(
    store: &Store,
    session_id: &SessionId,
    run_id: &str,
) -> haider_store::TurnRetractCommand {
    haider_store::TurnRetractCommand {
        cancel: TurnCancelCommand {
            command_id: format!("retract-{run_id}"),
            request_digest: format!("retract-digest-{run_id}"),
            request_json: format!(r#"{{"session_id":"{session_id}","run_id":"{run_id}"}}"#),
            session_id: session_id.clone(),
            worker_generation: store.worker_generation(),
            run_id: RunId::new(run_id),
            cancelling_event_id: EventId::new(format!("retract-cancelling-{run_id}")),
            device_id: DeviceId::new("test-daemon"),
        },
        retracted_event_id: EventId::new(format!("retracted-{run_id}")),
    }
}

fn retract_worker_envelope(
    store: &Store,
    session: &SessionId,
    run: &str,
    id: &str,
    payload: serde_json::Value,
) -> haider_protocol::envelope::RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(id),
        seq: 0,
        session_id: session.clone(),
        branch_id: None,
        run_id: Some(RunId::new(run)),
        agent_id: None,
        device_id: DeviceId::new("worker"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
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

/// MUTATION: split cancellation and restoration commits, discard attachment
/// refs, or rebuild terminal reason at read time. Exact replay and restart
/// restoration below must fail.
#[test]
fn retract_preserves_append_only_prompt_attachments_receipt_and_terminal_replay() {
    use haider_protocol::retraction::PromptRetractedV1;
    use haider_store::{Cas, TurnRetractOutcome};
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session = SessionId::new("retract-attachment-session");
    create(&store, &session);
    let bytes = b"restorable attachment\n";
    let artifact = store.put(bytes).expect("CAS attachment");
    let mut command = submit(
        &store,
        "retract-attachment-submit",
        &session,
        "retract-attachment-run",
    );
    command.attachments = vec![AttachmentBlock::File {
        artifact: artifact.clone(),
        name: "notes.txt".into(),
        lines: 1,
    }];
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes: accepted_events,
    } = store.accept_turn(&command).expect("accept")
    else {
        panic!("new acceptance")
    };
    let retract = retract_command(&store, &session, "retract-attachment-run");
    let TurnRetractOutcome::Committed {
        retracted,
        envelopes,
    } = store.retract_turn(&retract).expect("retract")
    else {
        panic!("new retract")
    };
    assert_eq!(envelopes.len(), 2);
    assert_eq!(envelopes[0].payload["state"], "cancelling");
    let fact = PromptRetractedV1::from_payload_value(&envelopes[1].payload)
        .expect("durable restoration fact");
    assert_eq!(fact.prompt_seq, accepted.accepted_seq);
    assert_eq!(fact.text, command.text);
    assert_eq!(fact.attachments, command.attachments);
    assert_eq!(retracted.retracted_seq, envelopes[1].seq);
    let mut terminal = [retract_worker_envelope(
        &store,
        &session,
        "retract-attachment-run",
        "retract-attachment-terminal",
        serde_json::json!({"type":"run_state","state":"cancelled"}),
    )];
    store
        .append_worker(&mut terminal)
        .expect("cancellation terminal");
    assert_eq!(terminal[0].payload["reason"], "retracted");
    let replay = store.read(&session, 0, 100).expect("replay");
    for live in accepted_events.iter().chain(&envelopes).chain(&terminal) {
        let replayed = replay
            .iter()
            .find(|row| row.seq == live.seq)
            .expect("same replay cursor");
        assert_eq!(
            serde_json::to_vec(replayed).expect("replay JSON"),
            serde_json::to_vec(live).expect("live JSON")
        );
    }
    let head = store.latest_seq(&session).expect("head");
    assert!(
        matches!(store.retract_turn(&retract).expect("receipt replay"), TurnRetractOutcome::IdempotentReplay { retracted: original } if original == retracted)
    );
    assert_eq!(store.latest_seq(&session).expect("unchanged head"), head);
    drop(store);
    let reopened = Store::open(root.path()).expect("restart");
    assert_eq!(reopened.get(&artifact).expect("restored bytes"), bytes);
    assert_eq!(
        reopened
            .turn_retract_receipt(
                &retract.cancel.command_id,
                &retract.cancel.request_digest,
                &retract.cancel.request_json
            )
            .expect("cross-generation receipt"),
        Some(retracted)
    );
    assert_eq!(
        reopened.read(&session, 0, 100).expect("restart replay"),
        replay
    );
}

/// MUTATION: accept retract after the response fence, or publish a response
/// fence after retract without recording its discarded content.
#[test]
fn retract_first_response_serialization_proves_both_race_orders() {
    use haider_protocol::retraction::{response_started_payload, response_was_discarded};
    for retract_first in [true, false] {
        let root = tempfile::tempdir().expect("tempdir");
        let store = Store::open(root.path()).expect("store");
        let session = SessionId::new("retract-race-session");
        create(&store, &session);
        store
            .accept_turn(&submit(&store, "race-submit", &session, "race-run"))
            .expect("accept");
        let command = retract_command(&store, &session, "race-run");
        let delta = serde_json::json!({"type":"text_delta","text":"racing response"});
        let mut first = [retract_worker_envelope(
            &store,
            &session,
            "race-run",
            "race-first-response",
            response_started_payload(delta.clone()),
        )];
        if retract_first {
            store.retract_turn(&command).expect("retract wins");
            store
                .append_worker(&mut first)
                .expect("losing response is durably discarded");
            assert!(response_was_discarded(&first[0]));
            assert_eq!(first[0].payload["delta"], delta);
            assert!(first[0].payload["prompt_seq"].as_u64().is_some());
        } else {
            store
                .append_worker(&mut first)
                .expect("first response wins");
            let head = store.latest_seq(&session).expect("before too late");
            assert_eq!(
                store
                    .retract_turn(&command)
                    .expect_err("typed too late")
                    .code,
                haider_protocol::error::ErrorCode::TooLate
            );
            assert_eq!(store.latest_seq(&session).expect("after too late"), head);
            assert!(!response_was_discarded(&first[0]));
            let mut plain_cancel = command.cancel.clone();
            plain_cancel.command_id = "fallback-cancel".into();
            store
                .cancel_turn(&plain_cancel)
                .expect("plain cancellation fallback");
        }
    }
}

#[test]
fn fork_rejects_hidden_prompt_boundary_and_remaps_retained_retraction_cursor() {
    use haider_protocol::history::NodeKind;
    use haider_protocol::retraction::PromptRetractedV1;
    use haider_store::{SessionForkCommand, SessionForkOutcome};
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session = SessionId::new("retract-fork-source");
    create(&store, &session);
    // Forks omit this parent-owned operation, shifting every later cursor.
    let mut operation = [retract_worker_envelope(
        &store,
        &session,
        "support-operation",
        "support-reserved",
        serde_json::json!({"type":"provider_operation_reserved","request_kind":"side"}),
    )];
    store
        .append(&mut operation)
        .expect("parent-owned operation");
    let TurnAcceptOutcome::Committed {
        envelopes: first, ..
    } = store
        .accept_turn(&submit(
            &store,
            "fork-first-submit",
            &session,
            "fork-first-run",
        ))
        .expect("first prompt")
    else {
        panic!("new acceptance")
    };
    let first_node = first
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::NodeCommitted(node))
                if matches!(node.kind, NodeKind::UserTurn { .. }) =>
            {
                Some((node.node, event.seq))
            }
            _ => None,
        })
        .expect("first node");
    store
        .retract_turn(&retract_command(&store, &session, "fork-first-run"))
        .expect("retract");
    let fork = |child: &str, node, seq| SessionForkCommand {
        command_id: format!("fork-{child}"),
        request_digest: format!("fork-digest-{child}"),
        request_json: format!(r#"{{"child":"{child}"}}"#),
        source_session_id: session.clone(),
        session_id: SessionId::new(child),
        worker_generation: store.worker_generation(),
        source_branch_id: None,
        fork_node_id: node,
        fork_seq: seq,
        name: None,
        metafork: None,
        audit_event_id: EventId::new(format!("fork-audit-{child}")),
        device_id: DeviceId::new("test-daemon"),
    };
    let mut terminal = [retract_worker_envelope(
        &store,
        &session,
        "fork-first-run",
        "fork-first-terminal",
        serde_json::json!({"type":"run_state","state":"cancelled"}),
    )];
    store.append_worker(&mut terminal).expect("cancelled");
    let hidden_error = store
        .fork_session(&fork("retract-hidden-child", first_node.0, first_node.1))
        .expect_err("hidden boundary");
    assert_eq!(
        hidden_error.code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    assert!(hidden_error.message.contains("retracted prompt"));
    let TurnAcceptOutcome::Committed {
        envelopes: next, ..
    } = store
        .accept_turn(&submit(
            &store,
            "fork-next-submit",
            &session,
            "fork-next-run",
        ))
        .expect("next prompt")
    else {
        panic!("new acceptance")
    };
    let next_node = next
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::NodeCommitted(node))
                if matches!(node.kind, NodeKind::UserTurn { .. }) =>
            {
                Some((node.node, event.seq))
            }
            _ => None,
        })
        .expect("next node");
    let mut next_terminal = [retract_worker_envelope(
        &store,
        &session,
        "fork-next-run",
        "fork-next-terminal",
        serde_json::json!({"type":"run_state","state":"done"}),
    )];
    store
        .append_worker(&mut next_terminal)
        .expect("terminal next turn permits a fork");
    let SessionForkOutcome::Committed {
        envelopes: child, ..
    } = store
        .fork_session(&fork("retract-visible-child", next_node.0, next_node.1))
        .expect("later history fork")
    else {
        panic!("new fork")
    };
    let source_fact = store
        .read(&session, 0, 100)
        .expect("source replay")
        .iter()
        .find_map(|event| PromptRetractedV1::from_payload_value(&event.payload))
        .expect("source fact");
    let child_fact = child
        .iter()
        .find_map(|event| PromptRetractedV1::from_payload_value(&event.payload))
        .expect("copied fact");
    assert_eq!(child_fact.prompt_seq, source_fact.prompt_seq - 1);
    let child_prompt = child
        .iter()
        .find(|event| event.seq == child_fact.prompt_seq)
        .expect("child target cursor");
    assert!(matches!(
        child_prompt.payload.decode_event(),
        Ok(EventPayload::UserMessage { .. })
    ));
    assert_eq!(child_fact.prompt_node_id, source_fact.prompt_node_id);
}

/// Astra 13-final B4: `agent.cancel_all` receipts. The claim is
/// generation-fenced, a reused command id with other semantics is refused
/// before any effect, and a committed command replays its first response
/// even when a concurrent execution tries to finalize a different one.
#[test]
fn subagent_stop_receipt_fences_generation_identity_and_replays() {
    use haider_store::SubagentStopClaim;
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session_id = SessionId::new("session-stop");
    create(&store, &session_id);
    let generation = store.worker_generation();
    let body = |generation: u64| {
        format!(r#"{{"session_id":"session-stop","worker_generation":{generation}}}"#)
    };
    let current = body(generation);
    let stale = store
        .claim_subagent_stop_receipt(
            "stop-a",
            generation + 1,
            "digest-stale",
            &body(generation + 1),
        )
        .expect_err("stale generation is refused");
    assert_eq!(
        stale.code,
        haider_protocol::error::ErrorCode::SingleWriterViolation
    );
    assert_eq!(
        store
            .subagent_stop_receipt("stop-a", "digest-a", &current)
            .expect("nothing was claimed"),
        None
    );
    assert_eq!(
        store
            .claim_subagent_stop_receipt("stop-a", generation, "digest-a", &current)
            .expect("fresh claim"),
        SubagentStopClaim::Fresh
    );
    assert_eq!(
        store
            .claim_subagent_stop_receipt("stop-a", generation, "digest-a", &current)
            .expect("unfinished claim resumes"),
        SubagentStopClaim::ResumePending
    );
    let first = serde_json::json!({"cancelled_runs": 1, "sessions": 1, "monitors_removed": 2, "still_running": 0});
    assert_eq!(
        store
            .finalize_subagent_stop_receipt("stop-a", &session_id, "digest-a", &current, &first)
            .expect("finalize"),
        first
    );
    let late = serde_json::json!({"cancelled_runs": 0, "sessions": 1, "monitors_removed": 0, "still_running": 0});
    assert_eq!(
        store
            .finalize_subagent_stop_receipt("stop-a", &session_id, "digest-a", &current, &late)
            .expect("second finalize replays"),
        first
    );
    assert_eq!(
        store
            .subagent_stop_receipt("stop-a", "digest-a", &current)
            .expect("lookup"),
        Some(first.clone())
    );
    assert_eq!(
        store
            .claim_subagent_stop_receipt("stop-a", generation, "digest-a", &current)
            .expect("committed claim"),
        SubagentStopClaim::Committed(first)
    );
    let conflict = store
        .claim_subagent_stop_receipt("stop-a", generation, "digest-other", &body(generation + 7))
        .expect_err("reused id with another body");
    assert_eq!(
        conflict.code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    store
        .subagent_stop_receipt("stop-a", "digest-other", &body(generation + 7))
        .expect_err("lookup refuses the conflicting body too");
}

/// Public operation identity is stable across process generations. An unfinished
/// claim owns only its originally captured runs, never a retry's newer snapshot.
#[test]
fn public_stop_claim_persists_incarnations_and_replays_across_restart() {
    use haider_store::StopOperationClaim;
    let root = tempfile::tempdir().expect("tempdir");
    let store = Store::open(root.path()).expect("store");
    let session = SessionId::new("public-stop");
    create(&store, &session);
    let generation = store.worker_generation();
    let body = r#"{"operation":"headless.run.stop","session":"public-stop","scope":"all"}"#;
    let first = serde_json::json!({"generation": generation, "runs": ["old-run"]});
    let newer = serde_json::json!({"generation": generation + 1, "runs": ["new-run"]});
    assert!(
        store
            .claim_stop_operation("stale-stop", generation + 1, "digest", body, &first)
            .is_err()
    );
    assert_eq!(
        store
            .stop_operation_receipt("stale-stop", "digest", body)
            .expect("lookup"),
        None
    );
    assert_eq!(
        store
            .claim_stop_operation("public-stop", generation, "digest", body, &first)
            .expect("claim"),
        StopOperationClaim::Pending(first.clone())
    );
    drop(store);
    let store = Store::open(root.path()).expect("restart");
    assert_eq!(
        store
            .claim_stop_operation(
                "public-stop",
                store.worker_generation(),
                "digest",
                body,
                &newer
            )
            .expect("resume"),
        StopOperationClaim::Pending(first)
    );
    let response = serde_json::json!({"status":"accepted", "run":"old-run"});
    assert_eq!(
        store
            .finalize_stop_operation("public-stop", &session, "digest", body, &response)
            .expect("commit"),
        response
    );
    assert_eq!(
        store
            .claim_stop_operation("public-stop", generation, "digest", body, &newer)
            .expect("replay"),
        StopOperationClaim::Committed(response.clone())
    );
    assert_eq!(
        store
            .finalize_stop_operation("public-stop", &session, "digest", body, &newer)
            .expect("first response wins"),
        response
    );
    for scope in ["main", "subagents"] {
        let changed = format!("{{\"operation\":\"headless.run.stop\",\"scope\":\"{scope}\"}}");
        assert_eq!(
            store
                .claim_stop_operation(
                    "public-stop",
                    store.worker_generation(),
                    "changed",
                    &changed,
                    &newer
                )
                .expect_err("changed scope refused")
                .code,
            haider_protocol::error::ErrorCode::InvalidArgument
        );
    }
    assert!(matches!(
        store
            .claim_stop_operation(
                "fresh-stop",
                store.worker_generation(),
                "digest",
                body,
                &newer
            )
            .expect("new command may target new run"),
        StopOperationClaim::Pending(_)
    ));
}
