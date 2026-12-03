use super::run_head_projection_tests::{event, state};
use super::*;
use haider_protocol::state::WaitReason;

fn create_ordinal_session(store: &Store, id: &str) -> SessionId {
    let session_id = SessionId::new(id);
    store
        .create_session(&SessionCreateCommand {
            command_id: format!("ordinal-create-{id}"),
            request_digest: "create-digest".into(),
            request_json: "{}".into(),
            session_id: session_id.clone(),
            cwd: "/tmp".into(),
            provider: "fake".into(),
            model: "fake-v1".into(),
            resolved_model: None,
            model_catalog_key: None,
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: "test-system-v1".into(),
            event_id: EventId::new(format!("ordinal-created-{id}")),
            device_id: DeviceId::new("ordinal-device"),
        })
        .expect("create typed ordinal session");
    session_id
}

fn turn_command(store: &Store, session: &SessionId, id: &str) -> TurnAcceptCommand {
    TurnAcceptCommand {
        command_id: id.into(),
        request_digest: format!("digest-{id}"),
        request_json: "{}".into(),
        session_id: session.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new(format!("run-{id}")),
        agent_id: None,
        branch_id: None,
        text: format!("message-{id}"),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new(format!("queued-{id}")),
        user_event_id: EventId::new(format!("user-{id}")),
        active_event_id: EventId::new(format!("active-{id}")),
        device_id: DeviceId::new("ordinal-device"),
    }
}

fn retry_command(store: &Store, session: &SessionId) -> RunRetryCommand {
    RunRetryCommand {
        command_id: "ordinal-retry".into(),
        request_digest: "retry-digest".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        worker_generation: store.worker_generation(),
        run_id: RunId::new("retry-candidate"),
        queued_event_id: EventId::new("retry-queued"),
        retried_event_id: EventId::new("retry-fact"),
        active_event_id: EventId::new("retry-active"),
        device_id: DeviceId::new("ordinal-device"),
    }
}

fn append_state(store: &Store, session: &SessionId, run: &RunId, status: RunState) -> RawEnvelope {
    let seq = store.latest_seq(session).expect("journal head") + 1;
    let mut envelope = state(seq, run.as_str(), None, status);
    envelope.session_id = session.clone();
    envelope.worker_generation = store.worker_generation();
    store
        .append(std::slice::from_mut(&mut envelope))
        .expect("append run state");
    envelope
}

fn seeded_store(prior_runs: u64) -> (tempfile::TempDir, Store, SessionId) {
    let root = tempfile::tempdir().expect("ordinal profile");
    let store = Store::open(root.path()).expect("open ordinal store");
    let session = create_ordinal_session(&store, "ordinal-call-site-session");
    for index in 0..prior_runs {
        let command = turn_command(&store, &session, &format!("prior-{index}"));
        let TurnAcceptOutcome::Committed { accepted, .. } =
            store.accept_turn(&command).expect("accept prior turn")
        else {
            panic!("prior turn must commit");
        };
        assert_eq!(accepted.turn_ordinal, index + 1);
        append_state(&store, &session, &command.run_id, RunState::Done);
    }
    (root, store, session)
}

/// Bound the real operation, after its fixture commits. The legacy counter
/// counts authority-envelope decodes; the head counter also catches a full
/// run-head walk even when it returns before reading the authority journal.
fn bounded<T>(prior_runs: u64, label: &str, max_heads: usize, operation: impl FnOnce() -> T) -> T {
    RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
    LEGACY_ORDINAL_DECODE_COUNT.with(|count| count.set(0));
    let result = operation();
    let heads = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
    let legacy = LEGACY_ORDINAL_DECODE_COUNT.with(std::cell::Cell::get);
    println!("ordinal-counter {label} prior_runs={prior_runs} heads={heads} legacy={legacy}");
    assert_eq!(
        legacy, 0,
        "{label}: {prior_runs} prior runs decoded {legacy} legacy envelopes"
    );
    assert!(
        heads <= max_heads,
        "{label}: {prior_runs} prior runs decoded {heads} heads (bound {max_heads})"
    );
    result
}

#[test]
fn fresh_and_queued_accept_ordinals_decode_only_live_delta() {
    for prior_runs in [10, 100] {
        for queued in [false, true] {
            let (_root, store, session) = seeded_store(prior_runs);
            if queued {
                store
                    .accept_turn(&turn_command(&store, &session, "live"))
                    .expect("accept live turn");
            }
            let command = turn_command(&store, &session, "target");
            let label = if queued {
                "accept-queued"
            } else {
                "accept-fresh"
            };
            let TurnAcceptOutcome::Committed { accepted, .. } =
                bounded(prior_runs, label, 2, || {
                    store.accept_turn(&command).expect("accept target turn")
                })
            else {
                panic!("new acceptance must commit");
            };
            assert_eq!(accepted.run_id, command.run_id);
            assert_eq!(accepted.turn_ordinal, prior_runs + 1 + u64::from(queued));
            assert_eq!(
                accepted.disposition,
                if queued {
                    TurnAdmissionDisposition::Queued
                } else {
                    TurnAdmissionDisposition::Started
                }
            );
            assert_eq!(
                bounded(prior_runs, "accept-replay", 0, || store
                    .accept_turn(&command)
                    .expect("replay acceptance")),
                TurnAcceptOutcome::IdempotentReplay { accepted }
            );
        }
    }
}

fn same_run_accept(prior_runs: u64, mode: DeliveryMode, explicit_run: bool) {
    let (_root, store, session) = seeded_store(prior_runs);
    let active = turn_command(&store, &session, "live");
    store.accept_turn(&active).expect("accept live run");
    append_state(&store, &session, &active.run_id, RunState::Streaming);
    let mut command = turn_command(&store, &session, "delivery");
    command.mode = mode;
    if explicit_run {
        command.run_id = active.run_id.clone();
    }
    let label = if mode == DeliveryMode::Steer {
        "accept-steer"
    } else if explicit_run {
        "accept-subturn-explicit"
    } else {
        "accept-subturn-minted"
    };
    let TurnAcceptOutcome::Committed {
        accepted,
        envelopes,
    } = bounded(prior_runs, label, 2, || {
        store
            .accept_turn(&command)
            .expect("accept same-run delivery")
    })
    else {
        panic!("same-run delivery must commit");
    };
    assert_eq!(accepted.run_id, active.run_id);
    assert_eq!(accepted.turn_ordinal, prior_runs + 1);
    assert_eq!(
        accepted.disposition,
        if mode == DeliveryMode::Steer {
            TurnAdmissionDisposition::SteerPending
        } else {
            TurnAdmissionDisposition::SubturnPending
        }
    );
    assert_eq!(envelopes.len(), 2, "same-run delivery has no queued prefix");
    assert_eq!(
        bounded(prior_runs, "same-run-replay", 0, || store
            .accept_turn(&command)
            .expect("replay same-run delivery")),
        TurnAcceptOutcome::IdempotentReplay { accepted }
    );
}

#[test]
fn steer_accept_ordinal_decodes_only_live_delta() {
    for prior_runs in [10, 100] {
        same_run_accept(prior_runs, DeliveryMode::Steer, true);
    }
}

#[test]
fn subturn_accept_ordinal_decodes_only_live_delta() {
    for prior_runs in [10, 100] {
        for explicit_run in [false, true] {
            same_run_accept(prior_runs, DeliveryMode::Subturn, explicit_run);
        }
    }
}

fn prepare_retry(
    store: &Store,
    session: &SessionId,
    same_run: bool,
) -> (TurnAcceptCommand, RawEnvelope) {
    let source = turn_command(store, session, "retry-source");
    store.accept_turn(&source).expect("accept retry source");
    if !same_run {
        let seq = store.latest_seq(session).expect("head before failure") + 1;
        let mut failed = event(
            seq,
            Some(source.run_id.as_str()),
            None,
            EventPayload::RunFailed {
                code: ErrorCode::ProviderError,
                message: "fake provider failed".into(),
                retryable: false,
                presentation: None,
            },
        );
        failed.session_id = session.clone();
        failed.worker_generation = store.worker_generation();
        store
            .append(std::slice::from_mut(&mut failed))
            .expect("append retryable source failure");
    }
    let status = if same_run {
        RunState::Retrying {
            attempt: 1,
            max: 3,
            delay_ms: 1,
            reason: WaitReason::ProviderBackoff,
        }
    } else {
        RunState::Errored
    };
    let envelope = append_state(store, session, &source.run_id, status);
    (source, envelope)
}

fn retry_accept(prior_runs: u64, same_run: bool) {
    let (_root, store, session) = seeded_store(prior_runs);
    let (source, backoff) = prepare_retry(&store, &session, same_run);
    let command = retry_command(&store, &session);
    let before = store.latest_seq(&session).expect("head before retry");
    let label = if same_run {
        "retry-same-run"
    } else {
        "retry-new-run"
    };
    let RunRetryOutcome::Committed {
        accepted,
        envelopes,
    } = bounded(prior_runs, label, 2, || {
        store.accept_run_retry(&command).expect("accept retry")
    })
    else {
        panic!("retry must commit");
    };
    assert_eq!(
        accepted.run_id,
        if same_run {
            source.run_id.clone()
        } else {
            command.run_id.clone()
        }
    );
    assert_eq!(
        accepted.turn_ordinal,
        prior_runs + if same_run { 1 } else { 2 }
    );
    assert_eq!(accepted.failed_run_id, source.run_id);
    assert_eq!(accepted.prompt_run_id, source.run_id);
    assert_eq!(
        accepted.backoff_event_id,
        same_run.then_some(backoff.event_id)
    );
    assert_eq!(envelopes.len(), if same_run { 0 } else { 3 });
    assert_eq!(
        store.latest_seq(&session).expect("head after retry"),
        before + envelopes.len() as u64
    );
    assert_eq!(
        bounded(prior_runs, "retry-replay", 0, || store
            .accept_run_retry(&command)
            .expect("replay retry")),
        RunRetryOutcome::IdempotentReplay { accepted }
    );
}

#[test]
fn new_run_retry_ordinal_decodes_only_live_delta() {
    for prior_runs in [10, 100] {
        retry_accept(prior_runs, false);
    }
}

#[test]
fn same_run_retry_ordinal_decodes_only_live_delta() {
    for prior_runs in [10, 100] {
        retry_accept(prior_runs, true);
    }
}

#[test]
fn public_turn_ordinal_decodes_no_terminal_history() {
    for prior_runs in [10, 100] {
        let (_root, store, session) = seeded_store(prior_runs);
        let other_session = create_ordinal_session(&store, "other-ordinal-session");
        for (run, ordinal) in [
            ("run-prior-0".to_owned(), Some(1)),
            (format!("run-prior-{}", prior_runs - 1), Some(prior_runs)),
            ("absent-run".to_owned(), None),
        ] {
            assert_eq!(
                bounded(prior_runs, "public-ordinal", 0, || store
                    .turn_ordinal(&session, &RunId::new(run))
                    .expect("public ordinal lookup")),
                ordinal
            );
        }
        assert_eq!(
            bounded(prior_runs, "other-session", 0, || store
                .turn_ordinal(&other_session, &RunId::new("run-prior-0"))
                .expect("session-scoped ordinal")),
            None
        );
    }
}

fn legacy_receipt(store: &Store, command_id: &str, explicit_zero: bool) {
    let connection = store.connection().expect("receipt connection");
    let response: String = connection
        .query_row(
            "SELECT response_json FROM command_receipts WHERE command_id = ?1",
            [command_id],
            |row| row.get(0),
        )
        .expect("stored receipt JSON");
    let mut response: serde_json::Value =
        serde_json::from_str(&response).expect("decode receipt JSON");
    if explicit_zero {
        response["turn_ordinal"] = serde_json::json!(0);
    } else {
        response
            .as_object_mut()
            .expect("receipt object")
            .remove("turn_ordinal");
    }
    assert_eq!(
        connection
            .execute(
                "UPDATE command_receipts SET response_json = ?1 WHERE command_id = ?2",
                params![response.to_string(), command_id]
            )
            .expect("write legacy receipt"),
        1
    );
}

#[test]
fn legacy_turn_receipt_ordinal_decodes_no_terminal_history_after_reopen() {
    for prior_runs in [10, 100] {
        for explicit_zero in [false, true] {
            let (root, store, session) = seeded_store(prior_runs);
            let command = turn_command(&store, &session, "legacy");
            let TurnAcceptOutcome::Committed { accepted, .. } =
                store.accept_turn(&command).expect("accept receipt source")
            else {
                panic!("source must commit");
            };
            legacy_receipt(&store, &command.command_id, explicit_zero);
            let before = store.latest_seq(&session).expect("head before replay");
            drop(store);
            let store = Store::open(root.path()).expect("reopen legacy receipt");
            assert_eq!(
                bounded(prior_runs, "legacy-turn-receipt", 0, || store
                    .turn_accept_receipt(
                        &command.command_id,
                        &command.request_digest,
                        &command.request_json
                    )
                    .expect("lookup legacy receipt")),
                Some(accepted.clone())
            );
            assert_eq!(
                bounded(prior_runs, "legacy-turn-replay", 0, || store
                    .accept_turn(&command)
                    .expect("replay legacy receipt")),
                TurnAcceptOutcome::IdempotentReplay { accepted }
            );
            assert_eq!(
                store.latest_seq(&session).expect("head after replay"),
                before
            );
        }
    }
}

#[test]
fn legacy_retry_receipt_ordinal_decodes_no_terminal_history() {
    for prior_runs in [10, 100] {
        for same_run in [false, true] {
            for explicit_zero in [false, true] {
                let (_root, store, session) = seeded_store(prior_runs);
                prepare_retry(&store, &session, same_run);
                let command = retry_command(&store, &session);
                let RunRetryOutcome::Committed { accepted, .. } = store
                    .accept_run_retry(&command)
                    .expect("accept receipt source")
                else {
                    panic!("retry source must commit");
                };
                legacy_receipt(&store, &command.command_id, explicit_zero);
                let before = store.latest_seq(&session).expect("head before replay");
                assert_eq!(
                    bounded(prior_runs, "legacy-retry-receipt", 0, || store
                        .run_retry_receipt(
                            &command.command_id,
                            &command.request_digest,
                            &command.request_json
                        )
                        .expect("lookup legacy retry")),
                    Some(accepted.clone())
                );
                assert_eq!(
                    bounded(prior_runs, "legacy-retry-replay", 0, || store
                        .accept_run_retry(&command)
                        .expect("replay legacy retry")),
                    RunRetryOutcome::IdempotentReplay { accepted }
                );
                assert_eq!(
                    store.latest_seq(&session).expect("head after replay"),
                    before
                );
            }
        }
    }
}

#[test]
fn legacy_full_walk_counter_observes_history_and_preserves_ordinal() {
    for prior_runs in [10, 100] {
        let (_root, store, session) = seeded_store(prior_runs);
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        LEGACY_ORDINAL_DECODE_COUNT.with(|count| count.set(0));
        let connection = store.connection().expect("legacy ordinal connection");
        assert_eq!(
            legacy_projected_turn_ordinal(
                &connection,
                &session,
                &RunId::new(format!("run-prior-{}", prior_runs - 1))
            )
            .expect("legacy ordinal"),
            Some(prior_runs)
        );
        let decoded = LEGACY_ORDINAL_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded >= prior_runs as usize,
            "full walk must count authority envelopes: {decoded}"
        );
        assert_eq!(
            RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get),
            prior_runs as usize
        );
    }
}
