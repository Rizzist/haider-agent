use super::*;

fn raw_event(
    seq: u64,
    run_id: Option<&str>,
    branch_id: Option<&str>,
    payload: serde_json::Value,
) -> RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("run-head-event-{seq}")),
        seq,
        session_id: SessionId::new("run-head-session"),
        branch_id: branch_id.map(BranchId::new),
        run_id: run_id.map(RunId::new),
        agent_id: None,
        device_id: DeviceId::new("run-head-device"),
        authority_epoch: 0,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: seq,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: payload.into(),
    }
}

pub(super) fn event(
    seq: u64,
    run_id: Option<&str>,
    branch_id: Option<&str>,
    payload: EventPayload,
) -> RawEnvelope {
    raw_event(
        seq,
        run_id,
        branch_id,
        serde_json::to_value(payload).expect("serialize run-head test payload"),
    )
}

pub(super) fn state(
    seq: u64,
    run_id: &str,
    branch_id: Option<&str>,
    state: RunState,
) -> RawEnvelope {
    event(seq, Some(run_id), branch_id, EventPayload::RunState(state))
}

fn user(seq: u64, run_id: &str, branch_id: Option<&str>) -> RawEnvelope {
    event(
        seq,
        Some(run_id),
        branch_id,
        EventPayload::UserMessage {
            text: format!("message-{seq}"),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
        },
    )
}

#[test]
fn worker_compaction_fact_requires_typed_scope_matching_overlay_and_active_run() {
    let root = tempfile::tempdir().expect("compaction store root");
    let store = Store::open(root.path()).expect("compaction store");
    let mut seed = [state(1, "compaction-run", None, RunState::Compacting)];
    seed[0].worker_generation = store.worker_generation();
    store.append(&mut seed).expect("seed active compaction run");
    let session = seed[0].session_id.clone();
    let node = event(
        2,
        Some("compaction-run"),
        None,
        EventPayload::NodeCommitted(TreeNode {
            node: NodeId::new("compaction-node"),
            parent: None,
            kind: NodeKind::Compaction {
                covers_from: NodeId::new("covered-a"),
                covers_to: NodeId::new("covered-b"),
                summary_artifact: ArtifactRef::new("blake3:summary"),
                tokens_before: 10,
                tokens_after: 2,
                resume_cause: haider_protocol::history::CompactionResume::AutoMidTurn,
            },
        }),
    );
    let fact = raw_event(
        3,
        Some("compaction-run"),
        None,
        serde_json::json!({
            "type": "context_compaction",
            "turn_ordinal": 1,
            "request_ordinal": 1,
            "operation_id": "compaction-operation",
            "covers_from": "covered-a",
            "covers_to": "covered-b",
            "summary_artifact": "blake3:summary",
            "dropped_item_count": 2,
            "dropped_item_unit": "provider_message",
            "retained_suffix_size": 1,
            "retained_suffix_unit": "provider_message",
            "resume_cause": "auto_mid_turn"
        }),
    );
    let connection = store.connection().expect("store connection");
    validate_worker_run_transitions(&connection, &session, &[node.clone(), fact.clone()], 1)
        .expect("recognized typed compaction fact passes its owning run gate");
    for mutation in [
        "missing-field",
        "unknown-kind",
        "wrong-unit",
        "wrong-scope",
        "no-run",
        "wrong-branch",
        "not-durable",
        "prompt-visible",
        "zero-coordinate",
        "no-overlay",
    ] {
        let mut candidate = fact.clone();
        match mutation {
            "missing-field" => {
                candidate
                    .payload
                    .as_object_mut()
                    .expect("object")
                    .remove("covers_to");
            }
            "unknown-kind" => {
                candidate.payload["type"] = serde_json::json!("context_compaction_unknown")
            }
            "wrong-unit" => {
                candidate.payload["dropped_item_unit"] = serde_json::json!("journal_event")
            }
            "wrong-scope" => candidate.payload["covers_to"] = serde_json::json!("uncovered-node"),
            "no-run" => candidate.run_id = None,
            "wrong-branch" => candidate.branch_id = Some(BranchId::new("other-branch")),
            "not-durable" => candidate.render.durable = false,
            "prompt-visible" => candidate.render.prompt = PromptRender::Verbatim,
            "zero-coordinate" => candidate.payload["request_ordinal"] = serde_json::json!(0),
            "no-overlay" => {}
            _ => unreachable!(),
        }
        let batch = if mutation == "no-overlay" {
            vec![candidate]
        } else {
            vec![node.clone(), candidate]
        };
        let error =
            validate_worker_run_transitions(&connection, &session, &batch, 1).expect_err(mutation);
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{mutation}");
    }
}

fn legacy_run_states(journal: &[RawEnvelope]) -> StoreResult<HashMap<RunId, DurableRunHead>> {
    let mut states = HashMap::new();
    for envelope in journal {
        let Some(run_id) = envelope.run_id.clone() else {
            continue;
        };
        let Ok(EventPayload::RunState(state)) = envelope.payload.decode_event() else {
            continue;
        };
        if states
            .get(&run_id)
            .is_some_and(|(_, _, branch_id)| branch_id != &envelope.branch_id)
        {
            return Err(corrupt("legacy run crossed branch scopes"));
        }
        states.insert(run_id, (state, envelope.seq, envelope.branch_id.clone()));
    }
    Ok(states)
}

fn legacy_durable_runs(journal: &[RawEnvelope]) -> StoreResult<HashMap<RunId, ProjectedRunHead>> {
    let mut runs = HashMap::<RunId, ProjectedRunHead>::new();
    for envelope in journal {
        let Some(run_id) = envelope.run_id.clone() else {
            continue;
        };
        if let Ok(RunRetryEventPayload::RunRetried { prompt_run_id, .. }) =
            RunRetryEventPayload::from_payload_value(envelope.payload.clone().into())
        {
            let head = runs
                .entry(run_id.clone())
                .or_insert_with(|| ProjectedRunHead {
                    state: RunState::Queued,
                    state_seq: None,
                    accepted_seq: None,
                    branch_id: envelope.branch_id.clone(),
                    prompt_run_id: None,
                });
            if head.branch_id != envelope.branch_id {
                return Err(corrupt("legacy retry crossed branch scopes"));
            }
            head.accepted_seq = Some(envelope.seq);
            head.prompt_run_id = Some(prompt_run_id);
            continue;
        }
        let Ok(payload) = envelope.payload.decode_event() else {
            continue;
        };
        match payload {
            EventPayload::RunState(state) => {
                let head = runs
                    .entry(run_id.clone())
                    .or_insert_with(|| ProjectedRunHead {
                        state: state.clone(),
                        state_seq: None,
                        accepted_seq: None,
                        branch_id: envelope.branch_id.clone(),
                        prompt_run_id: None,
                    });
                if head.branch_id != envelope.branch_id {
                    return Err(corrupt("legacy state crossed branch scopes"));
                }
                head.state = state;
                head.state_seq = Some(envelope.seq);
            }
            EventPayload::UserMessage { .. } | EventPayload::PeerMessage(_) => {
                let head = runs
                    .entry(run_id.clone())
                    .or_insert_with(|| ProjectedRunHead {
                        state: RunState::Queued,
                        state_seq: None,
                        accepted_seq: None,
                        branch_id: envelope.branch_id.clone(),
                        prompt_run_id: None,
                    });
                if head.branch_id != envelope.branch_id {
                    return Err(corrupt("legacy user message crossed branch scopes"));
                }
                head.accepted_seq = Some(envelope.seq);
            }
            _ => {}
        }
    }
    Ok(runs)
}

fn projected_from_journal(
    journal: &[RawEnvelope],
) -> StoreResult<HashMap<RunId, ProjectedRunHead>> {
    let mut projected = HashMap::new();
    for envelope in journal {
        apply_run_head_envelope(&mut projected, envelope)?;
    }
    Ok(projected)
}

fn assert_projection_equivalent(journal: &[RawEnvelope]) {
    let projected = projected_from_journal(journal).expect("project journal");
    assert_eq!(
        projected,
        legacy_durable_runs(journal).expect("legacy durable reduction")
    );
    let projected_states = projected
        .into_iter()
        .filter_map(|(run_id, head)| {
            head.state_seq
                .map(|state_seq| (run_id, (head.state, state_seq, head.branch_id)))
        })
        .collect::<HashMap<_, _>>();
    assert_eq!(
        projected_states,
        legacy_run_states(journal).expect("legacy state reduction")
    );
}

#[test]
fn peer_run_heads_match_independent_fold_and_repair_legacy_missing_acceptance() {
    use haider_protocol::peer::{PeerKind, PeerSender, PeerTrust};
    let root = tempfile::tempdir().expect("peer projection profile");
    let message = PeerMessage {
        msg_id: "peer-recovery-message".into(),
        from: PeerSender {
            id: "sender".into(),
            device_id: "device".into(),
            name: "reviewer".into(),
            kind: PeerKind::HaiderSession,
            trust: PeerTrust::VerifiedHaider,
            mode: "prompting".into(),
        },
        to: "run-head-session".into(),
        message: "Recover this teammate input.".into(),
        summary: None,
        queued_at: 1,
        expires_at: 0,
    };
    let mut journal = vec![
        state(1, "peer-recovery-run", None, RunState::Queued),
        event(
            2,
            Some("peer-recovery-run"),
            None,
            EventPayload::PeerMessage(message),
        ),
    ];
    assert_projection_equivalent(&journal);
    let session = journal[0].session_id.clone();
    let run = RunId::new("peer-recovery-run");
    let expected = legacy_durable_runs(&journal).expect("independent peer fold");
    assert_eq!(expected[&run].accepted_seq, Some(2));
    {
        let store = Store::open(root.path()).expect("store");
        store.append(&mut journal).expect("append peer facts");
        let connection = store.connection().expect("projection connection");
        assert_eq!(
            load_projected_run_heads(&connection, &session).expect("live projection"),
            expected
        );
        assert_eq!(
            main_timeline_run_prompt_source(&connection, &session, &run)
                .expect("peer prompt source"),
            Some((run.clone(), 2))
        );
        // Model the shipped omission with an otherwise valid checksum and
        // current watermark; ordinary corruption checks cannot repair it.
        let mut legacy = expected[&run].clone();
        legacy.accepted_seq = None;
        write_projected_run_head(&connection, &session, &run, &legacy)
            .expect("legacy incomplete projection");
    }
    let store = Store::open(root.path()).expect("reopen legacy peer projection");
    let connection = store.connection().expect("repaired connection");
    assert_eq!(
        load_projected_run_heads(&connection, &session).expect("repaired projection"),
        expected
    );
    let checkpoint =
        run_heads_projection_checkpoint(&connection, &session).expect("recovery checkpoint");
    let checkpoint: RunHeadsCheckpointPayload =
        rmp_serde::from_slice(&checkpoint.payload).expect("checkpoint payload");
    assert_eq!(checkpoint.heads.len(), 1);
    assert_eq!(checkpoint.heads[0].accepted_seq, Some(2));
}

fn representative_journal() -> Vec<RawEnvelope> {
    let compaction_item = TurnItem::Extension {
        kind: COMPACTION_INTENT_EXTENSION_KIND.into(),
        data: serde_json::json!({
            "operation_id": "compact-op",
            "covers_from": "node-a",
            "covers_to": "node-b",
            "resume_cause": "manual_idle"
        }),
    };
    vec![
        state(1, "run-a", None, RunState::Queued),
        user(2, "run-a", None),
        state(3, "run-a", None, RunState::Thinking),
        state(4, "run-b", Some("branch-b"), RunState::Queued),
        user(5, "run-b", Some("branch-b")),
        state(6, "run-b", Some("branch-b"), RunState::Cancelling),
        state(7, "run-b", Some("branch-b"), RunState::Cancelled),
        state(8, "run-a", None, RunState::Errored),
        raw_event(
            9,
            Some("run-retry"),
            None,
            RunRetryEventPayload::RunRetried {
                failed_run_id: RunId::new("run-a"),
                prompt_run_id: RunId::new("run-a"),
                user_seq: 2,
            }
            .to_payload_value()
            .expect("serialize retry"),
        ),
        state(10, "run-retry", None, RunState::Thinking),
        state(11, "run-retry", None, RunState::Done),
        event(
            12,
            Some("run-compact"),
            Some("branch-compact"),
            EventPayload::Item(ItemEvent::Started {
                item_id: ItemId::new("compact-intent"),
                item: compaction_item,
            }),
        ),
        state(
            13,
            "run-compact",
            Some("branch-compact"),
            RunState::Compacting,
        ),
        state(14, "run-compact", Some("branch-compact"), RunState::Done),
    ]
}

fn generated_journal(seed: u64) -> Vec<RawEnvelope> {
    let run_ids = ["run-0", "run-1", "run-2", "run-3"];
    let branch_ids = [None, Some("branch-a"), Some("branch-b"), None];
    let mut entropy = seed.wrapping_add(1);
    let mut journal = Vec::new();
    for seq in 1..=48 {
        entropy = entropy
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let run_index = usize::try_from((entropy >> 17) % 4).expect("run index");
        let run_id = run_ids[run_index];
        let branch_id = branch_ids[run_index];
        let envelope = match entropy % 10 {
            0 => user(seq, run_id, branch_id),
            1 => raw_event(
                seq,
                Some(run_id),
                branch_id,
                RunRetryEventPayload::RunRetried {
                    failed_run_id: RunId::new(format!("failed-{run_id}")),
                    prompt_run_id: RunId::new(format!("prompt-{run_id}")),
                    user_seq: seq.saturating_sub(1).max(1),
                }
                .to_payload_value()
                .expect("serialize generated retry"),
            ),
            2 => event(
                seq,
                Some(run_id),
                branch_id,
                EventPayload::Item(ItemEvent::Started {
                    item_id: ItemId::new(format!("generated-item-{seq}")),
                    item: TurnItem::Extension {
                        kind: COMPACTION_INTENT_EXTENSION_KIND.into(),
                        data: serde_json::json!({"seed": seed, "seq": seq}),
                    },
                }),
            ),
            3 => raw_event(
                seq,
                Some(run_id),
                branch_id,
                serde_json::json!({"type": "future_run_fact", "seed": seed}),
            ),
            variant => {
                let run_state = match variant {
                    4 => RunState::Queued,
                    5 => RunState::Thinking,
                    6 => RunState::Compacting,
                    7 => RunState::Cancelling,
                    8 => RunState::Cancelled,
                    _ if entropy & 1 == 0 => RunState::Done,
                    _ => RunState::Errored,
                };
                state(seq, run_id, branch_id, run_state)
            }
        };
        journal.push(envelope);
    }
    journal
}

fn insert_journal(connection: &Connection, journal: &[RawEnvelope]) {
    connection
        .execute(
            "INSERT INTO sessions(id, created_at_ms, meta_json) VALUES (?1, 1, '{}')",
            ["run-head-session"],
        )
        .expect("insert test session");
    for envelope in journal {
        connection
            .execute(
                "INSERT INTO events(
                         session_id, seq, envelope_json, event_id,
                         committed_at_ms, payload_kind
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    envelope.session_id.as_str(),
                    to_sqlite_integer(envelope.seq).expect("event seq"),
                    encode_envelope(envelope).expect("encode event"),
                    envelope.event_id.as_str(),
                    to_sqlite_integer(envelope.committed_at_ms).expect("commit time"),
                    payload_kind(envelope),
                ],
            )
            .expect("insert test event");
        write_event_scope(connection, envelope).expect("index test event scope");
    }
}

/// MUTATION CHECK: replacing the indexed admission read with the former
/// all-heads decode makes the 100-run case decode at least 100 rows.
#[test]
fn fresh_turn_admission_decodes_live_delta_not_terminal_history() {
    for (terminal_runs, live) in [(10_u64, false), (100, false), (100, true)] {
        let mut connection = Connection::open_in_memory().expect("open admission database");
        migrations::migrate(&mut connection).expect("migrate admission database");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("terminal-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        if live {
            journal.push(state(
                terminal_runs + 1,
                "active-run",
                None,
                RunState::Thinking,
            ));
        }
        insert_journal(&connection, &journal);
        backfill_run_head_projections(&mut connection).expect("project durable run heads");
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        let (states, run_count) = admission_run_states(
            &connection,
            &SessionId::new("run-head-session"),
            &RunId::new("new-run"),
        )
        .expect("fresh admission view");
        let decoded = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert_eq!(run_count, terminal_runs + u64::from(live));
        assert_eq!(states.len(), usize::from(live));
        assert_eq!(states.contains_key(&RunId::new("active-run")), live);
        assert!(
            decoded <= usize::from(live),
            "{terminal_runs} historical runs decoded {decoded} heads"
        );
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        let (collision, _) = admission_run_states(
            &connection,
            &SessionId::new("run-head-session"),
            &RunId::new("terminal-1"),
        )
        .expect("point-check proposed id");
        assert_eq!(
            collision.get(&RunId::new("terminal-1")).map(|head| &head.0),
            Some(&RunState::Done)
        );
        let point_decoded = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(point_decoded <= 1 + usize::from(live));

        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        let (live_heads, checked_count) =
            checked_live_run_heads(&connection, &SessionId::new("run-head-session"), None)
                .expect("supervisor live view");
        let live_decoded = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert_eq!(checked_count, terminal_runs + u64::from(live));
        assert_eq!(live_heads.len(), usize::from(live));
        assert!(live_decoded <= usize::from(live));
    }
}

/// MUTATION CHECK: routing same-run delivery through the legacy full walk
/// decodes all historical run heads at 100 turns.
#[test]
fn same_run_ordinal_lookup_decodes_no_terminal_history() {
    for terminal_runs in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open ordinal database");
        migrations::migrate(&mut connection).expect("migrate ordinal database");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("terminal-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        journal.push(state(
            terminal_runs + 1,
            "active-run",
            None,
            RunState::Thinking,
        ));
        insert_journal(&connection, &journal);
        backfill_run_head_projections(&mut connection).expect("project run order");
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        assert_eq!(
            indexed_turn_ordinal(
                &connection,
                &SessionId::new("run-head-session"),
                &RunId::new("active-run"),
            )
            .expect("active ordinal"),
            Some(terminal_runs + 1),
        );
        let decoded = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded <= 1,
            "{terminal_runs} old runs decoded {decoded} heads"
        );
    }
}

#[test]
fn missing_run_order_row_repairs_from_journal() {
    let mut connection = Connection::open_in_memory().expect("open ordinal database");
    migrations::migrate(&mut connection).expect("migrate ordinal database");
    insert_journal(
        &connection,
        &[
            state(1, "first-run", None, RunState::Done),
            state(2, "second-run", None, RunState::Thinking),
        ],
    );
    backfill_run_head_projections(&mut connection).expect("project run order");
    connection
        .execute(
            "DELETE FROM run_turns WHERE session_id = ?1 AND run_id = ?2",
            params!["run-head-session", "second-run"],
        )
        .expect("remove ordinal projection row");
    assert_eq!(
        indexed_turn_ordinal(
            &connection,
            &SessionId::new("run-head-session"),
            &RunId::new("second-run"),
        )
        .expect("repair missing row"),
        Some(2),
    );
}

#[test]
fn budget_continuation_decodes_only_source_run_checkpoint() {
    use haider_protocol::ids::ItemId;
    use haider_protocol::request_budget::{
        RequestBudgetContinuationV1, RequestBudgetPhaseV1, RequestBudgetStatusV1, RequestBudgetV1,
    };
    for terminal_runs in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open continuation database");
        migrations::migrate(&mut connection).expect("migrate continuation database");
        let session = SessionId::new("run-head-session");
        let source = RunId::new("source-run");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("terminal-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        journal.push(state(
            terminal_runs + 1,
            "source-run",
            None,
            RunState::Thinking,
        ));
        let status = RequestBudgetStatusV1 {
            used: 32,
            budget: RequestBudgetV1::default(),
            phase: RequestBudgetPhaseV1::SoftBound,
            continuation: RequestBudgetContinuationV1 {
                session_id: session.clone(),
                run_id: source.clone(),
                branch_id: None,
                agent_id: None,
            },
        };
        journal.push(event(
            terminal_runs + 2,
            Some("source-run"),
            None,
            EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("budget-checkpoint"),
                item: status.to_extension_item().expect("typed checkpoint"),
            }),
        ));
        journal.push(state(terminal_runs + 3, "source-run", None, RunState::Done));
        insert_journal(&connection, &journal);
        backfill_run_head_projections(&mut connection).expect("project source run");
        let command = TurnAcceptCommand {
            command_id: "continue".into(),
            request_digest: "digest".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            worker_generation: 1,
            run_id: RunId::new("continued-run"),
            agent_id: None,
            branch_id: None,
            text: "continue".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("continued-queued"),
            user_event_id: EventId::new("continued-user"),
            active_event_id: EventId::new("continued-active"),
            device_id: DeviceId::new("run-head-device"),
        };
        let (states, _) = admission_run_states(&connection, &session, &command.run_id)
            .expect("live admission view");
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        CONTINUATION_DECODE_COUNT.with(|count| count.set(0));
        validate_request_budget_continuation(&connection, &command, &source, &states)
            .expect("indexed source checkpoint");
        let heads = RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        let events = CONTINUATION_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(heads <= 1, "{terminal_runs} old runs decoded {heads} heads");
        assert!(
            events <= 2,
            "{terminal_runs} old runs decoded {events} events"
        );
    }
}

#[test]
fn headless_status_lookup_decodes_only_named_run_events() {
    for terminal_runs in [10_u64, 100] {
        let root = tempfile::tempdir().expect("status store root");
        let store = Store::open(root.path()).expect("status store");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("terminal-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        journal.push(state(terminal_runs + 1, "source-run", None, RunState::Done));
        let connection = Connection::open(store.database_path()).expect("open status database");
        insert_journal(&connection, &journal);
        drop(connection);
        HEADLESS_STATUS_DECODE_COUNT.with(|count| count.set(0));
        let events = store
            .headless_run_events(&RunId::new("source-run"))
            .expect("indexed status read");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, terminal_runs + 1);
        let decoded = HEADLESS_STATUS_DECODE_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            decoded, 1,
            "{terminal_runs} old runs decoded {decoded} rows"
        );
    }
}

#[test]
fn worker_budget_reads_decode_only_correlated_usage_and_attempts() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("budget index root");
        let store = Store::open(root.path()).expect("budget index store");
        let session = SessionId::new("run-head-session");
        let run = RunId::new("current-run");
        let mut journal = (1..=terminal_runs)
            .map(|seq| {
                raw_event(
                    seq,
                    Some(&format!("old-{seq}")),
                    None,
                    serde_json::json!({"type":"usage","input":1}),
                )
            })
            .collect::<Vec<_>>();
        let usage = |seq, envelope_run, scope_run| {
            raw_event(
                seq,
                envelope_run,
                None,
                serde_json::json!({"type":"usage","input":7,"scope":{"run":scope_run}}),
            )
        };
        journal.extend([
            usage(terminal_runs + 1, Some("current-run"), "current-run"),
            usage(terminal_runs + 2, None, "current-run"),
            usage(terminal_runs + 3, Some("other-run"), "current-run"),
            usage(terminal_runs + 4, Some("current-run"), "other-run"),
            raw_event(
                terminal_runs + 5,
                Some("current-run"),
                None,
                serde_json::json!({
                    "type":"item","event":"completed","item":{
                        "item":"extension","kind":"cache_request_attempt_v1","data":{}}
                }),
            ),
            raw_event(
                terminal_runs + 6,
                Some("current-run"),
                None,
                serde_json::json!({
                    "type":"item","event":"started","item":{
                        "item":"extension","kind":"cache_request_attempt_v1","data":{}}
                }),
            ),
            raw_event(
                terminal_runs + 7,
                Some("current-run"),
                None,
                serde_json::json!({
                    "type":"item","event":"completed","item":{
                        "item":"extension","kind":"provider_view_attempt_v1","data":{}}
                }),
            ),
        ]);
        let connection = Connection::open(store.database_path()).expect("raw budget store");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .run_budget_events(&session, &run, 0, 256)
            .expect("warm scope backfill");
        WORKER_RUN_DECODE_COUNT.with(|count| count.set(0));
        let rows = store
            .run_budget_events(&session, &run, 0, 256)
            .expect("budget facts");
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            ((terminal_runs + 1)..=(terminal_runs + 5)).collect::<Vec<_>>()
        );
        assert_eq!(
            WORKER_RUN_DECODE_COUNT.with(std::cell::Cell::get),
            5,
            "{terminal_runs} historical usage rows must not be decoded"
        );
        let page = store
            .run_budget_events(&session, &run, terminal_runs + 2, 2)
            .expect("budget cursor page");
        assert_eq!(
            page.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![terminal_runs + 3, terminal_runs + 4]
        );
        assert!(
            store
                .run_budget_events(&session, &RunId::new("absent"), 0, 256)
                .expect("absent budget run")
                .is_empty()
        );
    }
}

#[test]
fn worker_effect_reads_decode_only_target_state_effects_and_menus() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("effect index root");
        let store = Store::open(root.path()).expect("effect index store");
        let session = SessionId::new("run-head-session");
        let run = RunId::new("current-run");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("old-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        for (index, kind) in [
            "user_message",
            "run_state",
            "effect",
            "menu_opened",
            "menu_answered",
            "menu_closed",
            "item",
            "usage",
        ]
        .iter()
        .enumerate()
        {
            journal.push(raw_event(
                terminal_runs + index as u64 + 1,
                Some("current-run"),
                None,
                serde_json::json!({"type":kind}),
            ));
        }
        let connection = Connection::open(store.database_path()).expect("raw effect store");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .run_effect_events(&session, &run, 0, 512)
            .expect("warm scope backfill");
        WORKER_RUN_DECODE_COUNT.with(|count| count.set(0));
        let rows = store
            .run_effect_events(&session, &run, 0, 512)
            .expect("effect facts");
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            ((terminal_runs + 1)..=(terminal_runs + 6)).collect::<Vec<_>>()
        );
        assert_eq!(
            WORKER_RUN_DECODE_COUNT.with(std::cell::Cell::get),
            6,
            "{terminal_runs} historical effect rows must not be decoded"
        );
        let page = store
            .run_effect_events(&session, &run, terminal_runs + 4, 1)
            .expect("effect cursor page");
        assert_eq!(page[0].seq, terminal_runs + 5);
        assert!(
            store
                .run_effect_events(&session, &RunId::new("absent"), 0, 512)
                .expect("absent effect run")
                .is_empty()
        );
    }
}

fn snapshot_task_payload(task: &str, name: &str, completed: bool) -> serde_json::Value {
    if completed {
        serde_json::json!({"type":"task_completed","task":task,"name":name,
                "state":{"state":"completed","exit_code":0},"elapsed_ms":1,
                "output_bytes":0,"tail":"","truncated":false,"delivery":"delivered_queued"})
    } else {
        serde_json::json!({"type":"task_started","task":task,"name":name,
                "command":"sleep 1","pid":42,"started_at_ms":1})
    }
}

fn snapshot_footprint_payload(tokens: u64) -> serde_json::Value {
    serde_json::json!({"type":"item","event":"completed","item_id":"footprint",
            "item":{"item":"extension","kind":"context_footprint_v1",
                "data":{"input_tokens":tokens,"output_tokens":0,"cached_input_tokens":0,
                    "used_tokens":tokens,"reserved_output_tokens":0,"truth":"exact"}}})
}

/// MUTATION: a full-journal receipt lookup must grow this real decoder
/// counter, even when the selected IDs and replay semantics stay correct.
#[test]
fn delegated_message_lookup_decodes_only_requested_ids() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("delegation message root");
        let store = Store::open(root.path()).expect("delegation message store");
        let session = SessionId::new("run-head-session");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("past-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        let mut queued = user(terminal_runs + 1, "queued-message", None);
        queued.event_id = EventId::new("delegation-message-queued-user-identity");
        let mut steer = user(terminal_runs + 2, "steered-message", None);
        steer.event_id = EventId::new("delegation-message-steer-user-identity");
        let mut parent = raw_event(
            terminal_runs + 3,
            Some("parent-run"),
            None,
            serde_json::json!({"type":"item","event":"completed","item_id":"parent-fact",
                    "item":{"item":"extension","kind":"parent-message","data":{}}}),
        );
        parent.event_id = EventId::new("delegation-message-fact-identity");
        journal.extend([queued.clone(), steer.clone(), parent.clone()]);
        let connection =
            Connection::open(store.database_path()).expect("delegation message database");
        insert_journal(&connection, &journal);
        connection.execute("INSERT INTO sessions(id, created_at_ms, meta_json) VALUES ('other-session', 1, '{}')", [])
                .expect("other session");
        drop(connection);
        let verify = |selected: &Store| {
            delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
            // Reverse input order and a duplicate still return journal order.
            let events = selected
                .delegation_events_by_ids(
                    &session,
                    &[
                        steer.event_id.clone(),
                        queued.event_id.clone(),
                        steer.event_id.clone(),
                    ],
                )
                .expect("selected child messages");
            assert_eq!(events, vec![queued.clone(), steer.clone()]);
            assert_eq!(
                delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
                2,
                "{terminal_runs} terminal runs inflated delegated message ID lookup"
            );
            delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
            let facts = selected
                .delegation_events_by_ids(
                    &session,
                    &[parent.event_id.clone(), EventId::new("missing-projection")],
                )
                .expect("selected parent IDs");
            assert_eq!(facts, vec![parent.clone()]);
            assert_eq!(
                delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
                1,
                "{terminal_runs} terminal runs inflated parent projection ID lookup"
            );
            for (target, ids) in [
                (
                    session.clone(),
                    vec![EventId::new("DELEGATION-message-queued-user-identity")],
                ),
                (
                    SessionId::new("other-session"),
                    vec![queued.event_id.clone()],
                ),
                (session.clone(), vec![]),
            ] {
                delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
                assert!(
                    selected
                        .delegation_events_by_ids(&target, &ids)
                        .expect("exact identity control")
                        .is_empty()
                );
                assert_eq!(
                    delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
                    0
                );
            }
        };
        verify(&store);
        drop(store);
        verify(&Store::open(root.path()).expect("reopened delegation message store"));
    }
}

#[test]
fn delegated_message_selects_latest_live_state_without_terminal_history() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("delegation state root");
        let store = Store::open(root.path()).expect("delegation state store");
        let session = SessionId::new("run-head-session");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("past-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        journal.extend([
            user(terminal_runs + 1, "older", Some("older-branch")),
            state(
                terminal_runs + 2,
                "older",
                Some("older-branch"),
                RunState::Thinking,
            ),
            user(terminal_runs + 3, "newer", Some("newer-branch")),
            state(
                terminal_runs + 4,
                "newer",
                Some("newer-branch"),
                RunState::Queued,
            ),
            state(
                terminal_runs + 5,
                "older",
                Some("older-branch"),
                RunState::RunningTool,
            ),
            state(terminal_runs + 6, "cancelling", None, RunState::Cancelling),
            user(terminal_runs + 7, "user-without-state", None),
        ]);
        let connection =
            Connection::open(store.database_path()).expect("delegation state database");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .delegation_active_run(&session)
            .expect("warm live state projection");
        RUN_HEAD_DECODE_COUNT.with(|rows| rows.set(0));
        assert_eq!(
            store.delegation_active_run(&session).expect("latest state"),
            Some((RunId::new("older"), RunState::RunningTool))
        );
        assert_eq!(
            RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get),
            3, // Only explicit nonterminal states, including Cancelling.
            "{terminal_runs} terminal runs inflated delegated message state lookup"
        );
        RUN_HEAD_DECODE_COUNT.with(|rows| rows.set(0));
        assert_eq!(
            store
                .session_run_state(&session, &RunId::new("past-1"))
                .expect("named terminal state"),
            Some(RunState::Done)
        );
        assert_eq!(RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get), 1);
        assert_eq!(
            store
                .session_run_state(&session, &RunId::new("user-without-state"))
                .expect("no explicit state"),
            None
        );
        RUN_HEAD_DECODE_COUNT.with(|rows| rows.set(0));
        let live = store
            .session_live_run_heads(&session)
            .expect("stop polling uses checked live heads");
        assert_eq!(live.len(), 3);
        assert!(live.iter().any(|head| head.state == RunState::Cancelling));
        assert_eq!(
            RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get),
            3,
            "stop polling must not decode terminal run headers"
        );
        let mut expected_intent = legacy_run_states(&journal)
            .expect("journal stop-scope oracle")
            .into_keys()
            .collect::<Vec<_>>();
        expected_intent.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        assert_eq!(
            store
                .session_stop_run_ids(&session)
                .expect("capture stop incarnation"),
            expected_intent,
            "stop intent must retain terminal identities and exclude runs without a state"
        );
        let mut queued = [state(0, "newer", Some("newer-branch"), RunState::Queued)];
        queued[0].event_id = EventId::new("delegation-latest-queued");
        queued[0].worker_generation = store.worker_generation();
        store
            .append(&mut queued)
            .expect("queued state changed last");
        assert_eq!(
            store
                .delegation_active_run(&session)
                .expect("queued child stays steerable"),
            Some((RunId::new("newer"), RunState::Queued))
        );
        let mut finished = [
            state(0, "older", Some("older-branch"), RunState::Cancelled),
            state(0, "newer", Some("newer-branch"), RunState::Errored),
        ];
        for (index, event) in finished.iter_mut().enumerate() {
            event.event_id = EventId::new(format!("delegation-finished-{index}"));
            event.worker_generation = store.worker_generation();
        }
        store
            .append(&mut finished)
            .expect("finish all eligible states");
        assert_eq!(
            store
                .delegation_active_run(&session)
                .expect("terminal/cancelling/implicit states excluded"),
            None
        );
    }
}

#[test]
fn delegated_spawn_configuration_decodes_only_requested_run_facts() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("delegation configuration root");
        let store = Store::open(root.path()).expect("delegation configuration store");
        let session = SessionId::new("run-head-session");
        let configuration = |seq, run: &str| {
            raw_event(
                seq,
                Some(run),
                None,
                serde_json::json!({"type":"headless_run_configured","marker":run}),
            )
        };
        let mut journal = (1..=terminal_runs)
            .map(|seq| configuration(seq, &format!("past-{seq}")))
            .collect::<Vec<_>>();
        let selected = configuration(terminal_runs + 1, "parent-run");
        journal.push(selected.clone());
        journal.push(raw_event(terminal_runs + 2, Some("parent-run"), None,
                serde_json::json!({"type":"item","event":"completed","item_id":"provider-view",
                    "item":{"item":"extension","kind":"provider_view_attempt_v1","data":{"history":"x".repeat(4096)}}})));
        let connection =
            Connection::open(store.database_path()).expect("delegation configuration database");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .delegation_headless_configurations(&session, &RunId::new("parent-run"))
            .expect("warm run scopes");
        delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
        assert_eq!(
            store
                .delegation_headless_configurations(&session, &RunId::new("parent-run"))
                .expect("selected configuration"),
            vec![selected]
        );
        assert_eq!(
            delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
            1,
            "{terminal_runs} terminal runs inflated delegated spawn configuration lookup"
        );
        assert!(
            store
                .delegation_headless_configurations(&session, &RunId::new("absent-run"))
                .expect("absent configuration")
                .is_empty()
        );
    }
}

#[test]
fn delegated_parent_clock_decodes_one_selected_run_fact() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("delegation clock root");
        let store = Store::open(root.path()).expect("delegation clock store");
        let session = SessionId::new("run-head-session");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("past-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        let first = state(terminal_runs + 1, "parent-run", None, RunState::Thinking);
        let mut later = state(terminal_runs + 2, "parent-run", None, RunState::RunningTool);
        later.committed_at_ms = 2; // Preserve the old minimum-time rule.
        journal.extend([first, later]);
        let connection =
            Connection::open(store.database_path()).expect("delegation clock database");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .delegation_parent_start_ms(&session, &RunId::new("parent-run"))
            .expect("warm clock scope");
        delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
        assert_eq!(
            store
                .delegation_parent_start_ms(&session, &RunId::new("parent-run"))
                .expect("minimum committed time"),
            Some(2)
        );
        assert_eq!(
            delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
            1,
            "{terminal_runs} terminal runs inflated delegated parent clock lookup"
        );
        assert_eq!(
            store
                .delegation_parent_start_ms(&session, &RunId::new("absent-run"))
                .expect("absent parent run"),
            None
        );
    }
}

#[test]
fn delegated_collector_pages_only_selected_parent_run() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("delegation collector root");
        let store = Store::open(root.path()).expect("delegation collector store");
        let session = SessionId::new("run-head-session");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("past-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        let first = state(terminal_runs + 1, "parent-run", None, RunState::Thinking);
        let unrelated = raw_event(
            terminal_runs + 2,
            Some("other-run"),
            None,
            serde_json::json!({"type":"future_fact","history":"x".repeat(4096)}),
        );
        let second = raw_event(
            terminal_runs + 3,
            Some("parent-run"),
            None,
            serde_json::json!({"type":"future_parent_projection"}),
        );
        journal.extend([first.clone(), unrelated, second.clone()]);
        let connection = Connection::open(store.database_path()).expect("collector database");
        insert_journal(&connection, &journal);
        drop(connection);
        let verify = |selected: &Store| {
            delegation_reads::DELEGATION_EVENT_ROWS.with(|rows| rows.set(0));
            assert_eq!(
                selected
                    .delegation_run_events(&session, &RunId::new("parent-run"), 0, 1)
                    .expect("first parent page"),
                vec![first.clone()]
            );
            assert_eq!(
                selected
                    .delegation_run_events(&session, &RunId::new("parent-run"), first.seq, 1)
                    .expect("second parent page"),
                vec![second.clone()]
            );
            assert!(
                selected
                    .delegation_run_events(&session, &RunId::new("parent-run"), second.seq, 256)
                    .expect("exhausted parent page")
                    .is_empty()
            );
            for (run, limit) in [("absent-run", 256), ("parent-run", 0)] {
                assert!(
                    selected
                        .delegation_run_events(&session, &RunId::new(run), 0, limit)
                        .expect("empty parent control")
                        .is_empty()
                );
            }
            assert_eq!(
                delegation_reads::DELEGATION_EVENT_ROWS.with(std::cell::Cell::get),
                2,
                "{terminal_runs} terminal runs inflated collector parent replay"
            );
        };
        verify(&store);
        drop(store);
        verify(&Store::open(root.path()).expect("reopened collector store"));
    }
}

#[test]
fn delegated_selected_facts_validate_authority_and_run_scope() {
    let root = tempfile::tempdir().expect("delegation corruption root");
    let store = Store::open(root.path()).expect("delegation corruption store");
    let session = SessionId::new("run-head-session");
    let original = raw_event(
        1,
        Some("parent-run"),
        None,
        serde_json::json!({"type":"headless_run_configured","marker":"parent"}),
    );
    let connection =
        Connection::open(store.database_path()).expect("delegation corruption database");
    insert_journal(&connection, std::slice::from_ref(&original));
    store
        .delegation_headless_configurations(&session, &RunId::new("parent-run"))
        .expect("warm scope");
    let mut damaged = original.clone();
    damaged.seq = 99;
    connection
        .execute(
            "UPDATE events SET envelope_json = ?1 WHERE seq = 1",
            [encode_envelope(&damaged).expect("damaged authority")],
        )
        .expect("damage authority");
    assert_eq!(
        store
            .delegation_events_by_ids(&session, std::slice::from_ref(&original.event_id))
            .expect_err("invalid selected coordinate")
            .code,
        ErrorCode::StoreCorrupt
    );
    damaged.seq = original.seq;
    damaged.run_id = Some(RunId::new("other-run"));
    connection
        .execute(
            "UPDATE events SET envelope_json = ?1 WHERE seq = 1",
            [encode_envelope(&damaged).expect("damaged scope")],
        )
        .expect("damage run scope");
    // An authority update invalidates the scope projection. Rebuilding it
    // must move the fact to its new run rather than retain the old scope.
    assert!(
        store
            .delegation_headless_configurations(&session, &RunId::new("parent-run"))
            .expect("rebuild changed authority")
            .is_empty()
    );
    assert_eq!(
        store
            .delegation_headless_configurations(&session, &RunId::new("other-run"))
            .expect("rebuilt scope selects changed authority"),
        vec![damaged]
    );
    // A stale scope that claims to be ready must still be checked against
    // the selected envelope before returning a delegation fact.
    connection
        .execute(
            "UPDATE event_scopes SET run_id = 'parent-run' WHERE seq = 1",
            [],
        )
        .expect("damage ready scope");
    assert_eq!(
        store
            .delegation_headless_configurations(&session, &RunId::new("parent-run"))
            .expect_err("invalid selected run")
            .code,
        ErrorCode::StoreCorrupt
    );
    assert_eq!(
        store
            .delegation_parent_start_ms(&session, &RunId::new("parent-run"))
            .expect_err("invalid parent clock run")
            .code,
        ErrorCode::StoreCorrupt
    );
    assert_eq!(
        store
            .delegation_run_events(&session, &RunId::new("parent-run"), 0, 256)
            .expect_err("invalid collector run scope")
            .code,
        ErrorCode::StoreCorrupt
    );
}

/// MUTATION CHECK: decoding the task journal at adoption makes this
/// counter grow with terminal tasks and unrelated provider-view records.
#[test]
fn task_adoption_and_terminal_reads_decode_only_selected_facts() {
    use haider_protocol::ids::{AgentId, TaskId};
    for terminal_tasks in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("task projection root");
        let store = Store::open(root.path()).expect("task projection store");
        let session = SessionId::new("run-head-session");
        let mut journal = Vec::new();
        for id in 0..terminal_tasks {
            let task = format!("past-{id}");
            for payload in [
                snapshot_task_payload(&task, "started", false),
                snapshot_task_payload(&task, "finished", true),
                serde_json::json!({"type":"item","event":"completed","item_id":task,
                        "item":{"item":"extension","kind":"provider_view_attempt_v1",
                        "data":{"history":"x".repeat(4096)}}}),
            ] {
                journal.push(raw_event(journal.len() as u64 + 1, None, None, payload));
            }
        }
        let mut add = |task: &str, name: &str, completed| {
            let seq = journal.len() as u64 + 1;
            let mut fact = raw_event(
                seq,
                Some("task-run"),
                Some("task-branch"),
                snapshot_task_payload(task, name, completed),
            );
            fact.agent_id = Some(AgentId::new("task-agent"));
            journal.push(fact);
            seq
        };
        add("live-a", "original", false);
        let last_start = add("live-a", "last-start", false);
        let second_start = add("live-b", "second", false);
        let early_completion = add("reuse", "last-completion", true);
        let reused_start = add("reuse", "later-start", false);
        let absent_completion = add("never-started", "unknown completion", true);
        journal.push(raw_event(
            absent_completion + 1,
            None,
            None,
            serde_json::json!({"type":"task_started","task":"malformed"}),
        ));
        let connection = Connection::open(store.database_path()).expect("task database");
        insert_journal(&connection, &journal);
        drop(connection);
        let verify = |selected: &Store| {
            task_projection::TASK_FACT_ROWS.with(|count| count.set(0));
            let live = selected
                .task_adoption_facts(&session)
                .expect("live task facts");
            assert_eq!(
                live.iter().map(|fact| fact.seq).collect::<Vec<_>>(),
                vec![last_start, second_start]
            );
            assert_eq!(live[0].payload["name"], "last-start");
            assert_eq!(live[0].run_id, Some(RunId::new("task-run")));
            assert_eq!(live[0].branch_id, Some(BranchId::new("task-branch")));
            assert_eq!(live[0].agent_id, Some(AgentId::new("task-agent")));
            assert_eq!(
                task_projection::TASK_FACT_ROWS.with(std::cell::Cell::get),
                2,
                "{terminal_tasks} historical tasks must not inflate adoption"
            );
            for (task, expected_seq) in [
                ("past-0", 1),
                ("live-a", last_start),
                ("live-b", second_start),
                ("reuse", reused_start),
            ] {
                task_projection::TASK_FACT_ROWS.with(|count| count.set(0));
                let started = selected
                    .task_started_fact(&session, &TaskId::new(task))
                    .expect("named task identity")
                    .expect("durable task start");
                assert_eq!(
                    task_projection::TASK_FACT_ROWS.with(std::cell::Cell::get),
                    1,
                    "{terminal_tasks} historical tasks must not inflate named ownership"
                );
                assert_eq!(started.seq, expected_seq);
            }
            for task in ["never-started", "malformed", "absent"] {
                task_projection::TASK_FACT_ROWS.with(|count| count.set(0));
                assert!(
                    selected
                        .task_started_fact(&session, &TaskId::new(task))
                        .expect("task without a durable start")
                        .is_none()
                );
                assert_eq!(
                    task_projection::TASK_FACT_ROWS.with(std::cell::Cell::get),
                    0
                );
            }
            task_projection::TASK_FACT_ROWS.with(|count| count.set(0));
            let terminal = selected
                .task_terminal_facts(&session, &TaskId::new("past-0"))
                .expect("selected terminal task");
            assert_eq!(
                terminal.iter().map(|fact| fact.seq).collect::<Vec<_>>(),
                vec![1, 2]
            );
            assert_eq!(
                task_projection::TASK_FACT_ROWS.with(std::cell::Cell::get),
                2
            );
            let reused = selected
                .task_terminal_facts(&session, &TaskId::new("reuse"))
                .expect("completion-before-start task");
            assert_eq!(
                reused.iter().map(|fact| fact.seq).collect::<Vec<_>>(),
                vec![early_completion, reused_start]
            );
            for task in ["live-a", "never-started", "absent"] {
                assert!(
                    selected
                        .task_terminal_facts(&session, &TaskId::new(task))
                        .expect("nonterminal or unknown task")
                        .is_empty()
                );
            }
            let absent = SessionId::new("absent-session");
            assert!(
                selected
                    .task_started_fact(&absent, &TaskId::new("past-0"))
                    .expect("task from another session")
                    .is_none()
            );
            assert!(
                selected
                    .task_adoption_facts(&absent)
                    .expect("absent session adoption")
                    .is_empty()
            );
            assert!(
                selected
                    .task_terminal_facts(&absent, &TaskId::new("past-0"))
                    .expect("absent session task lookup")
                    .is_empty()
            );
        };
        verify(&store);
        drop(store);
        let reopened = Store::open(root.path()).expect("reopened task store");
        verify(&reopened);
        let mut completion = [raw_event(
            0,
            Some("task-run"),
            Some("task-branch"),
            snapshot_task_payload("live-a", "completed after read", true),
        )];
        completion[0].event_id = EventId::new("task-completion-after-read");
        completion[0].worker_generation = reopened.worker_generation();
        reopened
            .append(&mut completion)
            .expect("append live task completion");
        let live = reopened
            .task_adoption_facts(&session)
            .expect("updated live tasks");
        assert_eq!(
            live.iter().map(|fact| fact.seq).collect::<Vec<_>>(),
            vec![second_start]
        );
        assert_eq!(
            reopened
                .task_terminal_facts(&session, &TaskId::new("live-a"))
                .expect("newly terminal task")
                .len(),
            2
        );
    }
}

#[test]
fn task_projection_upgrade_repairs_indexes_and_rejects_wrong_fact_roles() {
    use haider_protocol::ids::TaskId;
    let root = tempfile::tempdir().expect("task upgrade root");
    let store = Store::open(root.path()).expect("task upgrade store");
    let session = SessionId::new("run-head-session");
    let journal = vec![
        raw_event(
            1,
            None,
            None,
            snapshot_task_payload("terminal", "first start", false),
        ),
        raw_event(
            2,
            None,
            None,
            snapshot_task_payload("terminal", "first completion", true),
        ),
        raw_event(
            3,
            None,
            None,
            snapshot_task_payload("terminal", "last start", false),
        ),
        raw_event(
            4,
            None,
            None,
            snapshot_task_payload("terminal", "last completion", true),
        ),
        raw_event(5, None, None, snapshot_task_payload("live", "live", false)),
    ];
    let path = store.database_path().to_path_buf();
    let connection = Connection::open(&path).expect("task upgrade database");
    insert_journal(&connection, &journal);
    drop(connection);
    drop(store);
    let connection = Connection::open(&path).expect("v37 database");
    connection
        .execute_batch(
            "DROP TABLE task_orphan_starts; DROP TABLE task_fact_heads;
            DROP TABLE account_catalog_updates; DELETE FROM schema_migrations WHERE version > 37; PRAGMA user_version = 37;",
        )
        .expect("v37 fixture");
    drop(connection);
    let upgraded = Store::open(root.path()).expect("task upgrade");
    assert_eq!(
        upgraded.schema_version().expect("schema"),
        migrations::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        upgraded
            .task_adoption_facts(&session)
            .expect("rebuilt live tasks")[0]
            .seq,
        5
    );
    let task = TaskId::new("terminal");
    let terminal = upgraded
        .task_terminal_facts(&session, &task)
        .expect("last task facts");
    assert_eq!(
        terminal.iter().map(|fact| fact.seq).collect::<Vec<_>>(),
        vec![3, 4]
    );
    let connection = Connection::open(&path).expect("projection damage database");
    connection
        .execute(
            "UPDATE task_fact_heads SET start_seq = 4 WHERE task_id = 'terminal'",
            [],
        )
        .expect("wrong start role");
    assert_eq!(
        upgraded
            .task_terminal_facts(&session, &task)
            .expect_err("wrong role")
            .code,
        ErrorCode::StoreCorrupt
    );
    assert_eq!(
        upgraded
            .task_started_fact(&session, &task)
            .expect_err("task ownership must validate the start role")
            .code,
        ErrorCode::StoreCorrupt
    );
    connection
        .execute_batch("DELETE FROM event_scopes_ready;")
        .expect("invalidate indexes");
    assert_eq!(
        upgraded
            .task_terminal_facts(&session, &task)
            .expect("repaired task")[0]
            .seq,
        3
    );
    connection
        .execute(
            "UPDATE task_orphan_starts SET start_seq = 3 WHERE task_id = 'live'",
            [],
        )
        .expect("wrong live task");
    assert_eq!(
        upgraded
            .task_adoption_facts(&session)
            .expect_err("wrong live fact")
            .code,
        ErrorCode::StoreCorrupt
    );
    connection
        .execute_batch("DELETE FROM event_scopes_ready;")
        .expect("invalidate live index");
    assert_eq!(
        upgraded
            .task_adoption_facts(&session)
            .expect("repaired live task")[0]
            .seq,
        5
    );
    // Deliberately damage derived references through the raw fixture seam.
    connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .expect("corruption fixture");
    connection
        .execute(
            "UPDATE task_fact_heads SET start_seq = 99999 WHERE task_id = 'terminal'",
            [],
        )
        .expect("missing terminal authority");
    assert_eq!(
        upgraded
            .task_terminal_facts(&session, &task)
            .expect_err("missing terminal fact")
            .code,
        ErrorCode::StoreCorrupt
    );
    connection
        .execute_batch("DELETE FROM event_scopes_ready;")
        .expect("invalidate missing terminal fact");
    assert_eq!(
        upgraded
            .task_terminal_facts(&session, &task)
            .expect("repair missing terminal fact")[0]
            .seq,
        3
    );
    connection
        .execute(
            "UPDATE task_orphan_starts SET start_seq = 99999 WHERE task_id = 'live'",
            [],
        )
        .expect("missing live authority");
    assert_eq!(
        upgraded
            .task_adoption_facts(&session)
            .expect_err("missing live fact")
            .code,
        ErrorCode::StoreCorrupt
    );
    connection
        .execute_batch("DELETE FROM event_scopes_ready;")
        .expect("invalidate missing live fact");
    assert_eq!(
        upgraded
            .task_adoption_facts(&session)
            .expect("repair missing live fact")[0]
            .seq,
        5
    );
}

#[test]
fn task_active_run_selects_latest_live_state_without_terminal_history() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("task steering root");
        let store = Store::open(root.path()).expect("task steering store");
        let session = SessionId::new("run-head-session");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("past-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        // Newer acceptance differs from the most recently changed state.
        journal.extend([
            user(terminal_runs + 1, "older", Some("older-branch")),
            state(
                terminal_runs + 2,
                "older",
                Some("older-branch"),
                RunState::Thinking,
            ),
            user(terminal_runs + 3, "newer", Some("newer-branch")),
            state(
                terminal_runs + 4,
                "newer",
                Some("newer-branch"),
                RunState::Thinking,
            ),
            state(
                terminal_runs + 5,
                "older",
                Some("older-branch"),
                RunState::RunningTool,
            ),
            state(terminal_runs + 6, "queued", None, RunState::Queued),
            state(terminal_runs + 7, "cancelling", None, RunState::Cancelling),
            state(terminal_runs + 8, "done", None, RunState::Done),
        ]);
        let connection = Connection::open(store.database_path()).expect("task steering database");
        insert_journal(&connection, &journal);
        drop(connection);
        assert_eq!(
            store
                .task_active_run(&SessionId::new("absent-session"))
                .expect("absent session has no active run"),
            None
        );
        store.task_active_run(&session).expect("warm live heads");
        RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
        assert_eq!(
            store.task_active_run(&session).expect("active run"),
            Some((RunId::new("older"), Some(BranchId::new("older-branch"))))
        );
        assert_eq!(
            RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get),
            4,
            "{terminal_runs} terminal runs must not inflate task steering"
        );
        use haider_protocol::state::{VerifyStep, WaitReason};
        for (index, status) in [
            RunState::Streaming,
            RunState::Waiting {
                reason: WaitReason::ProviderBackoff,
            },
            RunState::Retrying {
                attempt: 2,
                max: 3,
                delay_ms: 1,
                reason: WaitReason::ProviderBackoff,
            },
            RunState::InputRequired {
                menu: MenuId::new("task-input"),
            },
            RunState::PermissionRequired {
                menu: MenuId::new("task-permission"),
            },
            RunState::Compacting,
            RunState::Verifying {
                step: VerifyStep::Check,
            },
            RunState::Concluding,
            RunState::EffectOutcomeUnknown,
        ]
        .into_iter()
        .enumerate()
        {
            let mut change = [state(0, "older", Some("older-branch"), status)];
            change[0].event_id = EventId::new(format!("task-steering-state-{index}"));
            change[0].worker_generation = store.worker_generation();
            store
                .append(&mut change)
                .expect("change live task steering state");
            RUN_HEAD_DECODE_COUNT.with(|count| count.set(0));
            assert_eq!(
                store
                    .task_active_run(&session)
                    .expect("all steerable states"),
                Some((RunId::new("older"), Some(BranchId::new("older-branch"))))
            );
            assert_eq!(RUN_HEAD_DECODE_COUNT.with(std::cell::Cell::get), 4);
        }
        let mut terminal = [
            state(0, "older", Some("older-branch"), RunState::Errored),
            state(0, "newer", Some("newer-branch"), RunState::Cancelled),
        ];
        for (index, fact) in terminal.iter_mut().enumerate() {
            fact.event_id = EventId::new(format!("task-steering-terminal-{index}"));
            fact.worker_generation = store.worker_generation();
        }
        store.append(&mut terminal).expect("finish steerable runs");
        assert_eq!(
            store.task_active_run(&session).expect("no steerable run"),
            None
        );
    }
}

#[test]
fn session_read_snapshot_reads_only_live_facts_after_reopen() {
    for terminal_tasks in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("snapshot root");
        let store = Store::open(root.path()).expect("snapshot store");
        let session = SessionId::new("run-head-session");
        let mut journal = Vec::new();
        let mut add = |payload| {
            journal.push(raw_event(journal.len() as u64 + 1, None, None, payload));
        };
        for id in 0..terminal_tasks {
            let task = format!("past-{id}");
            add(snapshot_task_payload(&task, "finished", false));
            add(snapshot_task_payload(&task, "finished", true));
        }
        add(snapshot_footprint_payload(12_000));
        add(snapshot_task_payload("live-b", "second", false));
        add(snapshot_task_payload("live-a", "first", false));
        add(snapshot_task_payload(
            "live-a",
            "duplicate must not rename",
            false,
        ));
        add(snapshot_task_payload("absent", "unknown completion", true));
        add(serde_json::json!({"type":"task_started","task":"malformed"}));
        add(
            serde_json::json!({"type":"item","event":"completed","item_id":"large",
                "item":{"item":"extension","kind":"provider_view_attempt_v1",
                    "data":{"history":"x".repeat(terminal_tasks as usize * 1024)}}}),
        );
        add(snapshot_footprint_payload(18_000));
        let head = journal.len() as u64;
        let connection = Connection::open(store.database_path()).expect("snapshot database");
        insert_journal(&connection, &journal);
        drop(connection);
        let verify = |selected: &Store| {
            session_read_snapshot::SNAPSHOT_FACT_ROWS.with(|rows| rows.set(0));
            let snapshot = selected
                .session_read_snapshot(&session)
                .expect("snapshot")
                .expect("session");
            assert_eq!(snapshot.head_seq, head);
            assert_eq!(
                snapshot.running_tasks.len(),
                2,
                "{terminal_tasks} completed tasks leaked into live snapshot"
            );
            assert_eq!(
                snapshot.running_tasks,
                vec![
                    ("live-a".to_owned(), "first".to_owned()),
                    ("live-b".to_owned(), "second".to_owned())
                ]
            );
            assert_eq!(
                snapshot
                    .latest_context_footprint
                    .expect("footprint")
                    .used_tokens,
                18_000
            );
            assert_eq!(
                session_read_snapshot::SNAPSHOT_FACT_ROWS.with(std::cell::Cell::get),
                3,
                "{terminal_tasks} completed tasks inflated snapshot reads"
            );
            assert!(
                selected
                    .session_read_snapshot(&SessionId::new("absent"))
                    .expect("absent snapshot")
                    .is_none()
            );
        };
        verify(&store);
        drop(store);
        let reopened = Store::open(root.path()).expect("reopen snapshot");
        verify(&reopened);
    }
}

#[test]
fn v36_snapshot_upgrade_rebuilds_live_facts_and_reports_corrupt_footprint() {
    let root = tempfile::tempdir().expect("snapshot upgrade root");
    let store = Store::open(root.path()).expect("snapshot upgrade store");
    let session = SessionId::new("run-head-session");
    let journal = vec![
        raw_event(
            1,
            None,
            None,
            snapshot_task_payload("old", "finished", false),
        ),
        raw_event(
            2,
            None,
            None,
            snapshot_task_payload("old", "finished", true),
        ),
        raw_event(
            3,
            None,
            None,
            snapshot_task_payload("live", "running", false),
        ),
        raw_event(4, None, None, snapshot_footprint_payload(42)),
    ];
    let path = store.database_path().to_path_buf();
    let connection = Connection::open(&path).expect("snapshot upgrade database");
    insert_journal(&connection, &journal);
    drop(connection);
    drop(store);
    let connection = Connection::open(&path).expect("v36 database");
    connection
        .execute_batch(
            "DROP TABLE task_orphan_starts; DROP TABLE task_fact_heads;
            DROP TABLE session_read_live_tasks; DROP TABLE session_read_footprints;
            DROP TABLE account_catalog_updates; DELETE FROM schema_migrations WHERE version > 36; PRAGMA user_version = 36;",
        )
        .expect("v36 schema");
    drop(connection);
    let upgraded = Store::open(root.path()).expect("snapshot upgrade");
    assert_eq!(
        upgraded.schema_version().expect("schema"),
        migrations::CURRENT_SCHEMA_VERSION
    );
    let snapshot = upgraded
        .session_read_snapshot(&session)
        .expect("rebuilt snapshot")
        .expect("session");
    assert_eq!(
        snapshot.running_tasks,
        vec![("live".to_owned(), "running".to_owned())]
    );
    assert_eq!(
        snapshot
            .latest_context_footprint
            .expect("footprint")
            .used_tokens,
        42
    );
    let connection = Connection::open(&path).expect("corrupt projection database");
    connection
        .execute(
            "UPDATE session_read_footprints SET footprint_json = 'invalid'",
            [],
        )
        .expect("damage footprint");
    assert_eq!(
        upgraded
            .session_read_snapshot(&session)
            .expect_err("corrupt projection")
            .code,
        ErrorCode::StoreCorrupt
    );
    connection
        .execute("DELETE FROM event_scopes_ready", [])
        .expect("invalidate projection");
    let repaired = upgraded
        .session_read_snapshot(&session)
        .expect("repaired snapshot")
        .expect("session");
    assert_eq!(
        repaired
            .latest_context_footprint
            .expect("repaired footprint")
            .used_tokens,
        42
    );
}

#[test]
fn worker_command_reads_decode_only_target_provenance_items() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("command index root");
        let store = Store::open(root.path()).expect("command index store");
        let session = SessionId::new("run-head-session");
        let run = RunId::new("current-run");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("old-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        for (index, (event, item)) in [
            ("started", serde_json::json!({"item":"command_execution"})),
            (
                "completed",
                serde_json::json!({"item":"extension","kind":"user_command_origin_v1","data":{}}),
            ),
            (
                "started",
                serde_json::json!({"item":"extension","kind":"user_command_origin_v1"}),
            ),
            ("completed", serde_json::json!({"item":"command_execution"})),
            ("delta", serde_json::json!({"item":"command_execution"})),
            (
                "completed",
                serde_json::json!({"item":"extension","kind":"provider_view_attempt_v1"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            journal.push(raw_event(
                terminal_runs + index as u64 + 1,
                Some("current-run"),
                None,
                serde_json::json!({"type":"item","event":event,"item":item}),
            ));
        }
        journal.push(raw_event(terminal_runs + 7, Some("another-run"), None,
                serde_json::json!({"type":"item","event":"started","item":{"item":"command_execution"}})));
        journal.push(raw_event(terminal_runs + 8, None, None,
                serde_json::json!({"type":"item","event":"started","item":{"item":"command_execution"}})));
        let connection = Connection::open(store.database_path()).expect("raw command store");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .run_user_command_events(&session, &run, 0, 256)
            .expect("warm scope backfill");
        WORKER_RUN_DECODE_COUNT.with(|count| count.set(0));
        let rows = store
            .run_user_command_events(&session, &run, 0, 256)
            .expect("command facts");
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![terminal_runs + 1, terminal_runs + 2]
        );
        assert_eq!(WORKER_RUN_DECODE_COUNT.with(std::cell::Cell::get), 2);
        assert_eq!(
            store
                .run_user_command_events(&session, &run, terminal_runs + 1, 1)
                .expect("command cursor page")[0]
                .seq,
            terminal_runs + 2
        );
        assert!(
            store
                .run_user_command_events(&session, &RunId::new("absent"), 0, 256)
                .expect("absent command run")
                .is_empty()
        );
        assert!(
            store
                .run_user_command_events(&session, &run, 0, 0)
                .expect("zero command limit")
                .is_empty()
        );
    }
}

#[test]
fn worker_queue_reads_decode_only_target_delivery_changes() {
    for terminal_runs in [10_u64, 100, 1000] {
        let root = tempfile::tempdir().expect("queue fact root");
        let store = Store::open(root.path()).expect("queue fact store");
        let session = SessionId::new("run-head-session");
        let run = RunId::new("queued-run");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("old-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        for (index, (run, kind)) in [
            (Some("queued-run"), "queue_changed"),
            (Some("queued-run"), "user_message"),
            (Some("queued-run"), "queue_changed"),
            (Some("another-run"), "queue_changed"),
            (None, "queue_changed"),
        ]
        .into_iter()
        .enumerate()
        {
            journal.push(raw_event(
                terminal_runs + index as u64 + 1,
                run,
                None,
                serde_json::json!({"type":kind}),
            ));
        }
        let connection = Connection::open(store.database_path()).expect("raw queue facts");
        insert_journal(&connection, &journal);
        drop(connection);
        store
            .run_queue_events(&session, &run, 0, 256)
            .expect("warm queue scope");
        WORKER_RUN_DECODE_COUNT.with(|count| count.set(0));
        let rows = store
            .run_queue_events(&session, &run, 0, 256)
            .expect("queue delivery facts");
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![terminal_runs + 1, terminal_runs + 3]
        );
        assert_eq!(WORKER_RUN_DECODE_COUNT.with(std::cell::Cell::get), 2);
        assert_eq!(
            store
                .run_queue_events(&session, &run, terminal_runs + 1, 1)
                .expect("queue cursor page")[0]
                .seq,
            terminal_runs + 3
        );
        assert!(
            store
                .run_queue_events(&session, &RunId::new("absent"), 0, 256)
                .expect("absent queue run")
                .is_empty()
        );
    }
}

#[test]
fn v35_scope_upgrade_backfills_command_item_markers() {
    let root = tempfile::tempdir().expect("old command profile");
    let store = Store::open(root.path()).expect("current command profile");
    let mut marker = raw_event(
        1,
        Some("command-run"),
        None,
        serde_json::json!({"type":"item","event":"completed",
                "item":{"item":"extension","kind":"user_command_origin_v1","data":{}}}),
    );
    marker.worker_generation = store.worker_generation();
    store.append(&mut [marker]).expect("append command marker");
    let path = store.database_path().to_path_buf();
    drop(store);
    let connection = Connection::open(path).expect("previous command schema");
    connection
            .execute_batch(
                "DROP TABLE task_orphan_starts; DROP TABLE task_fact_heads;
            ALTER TABLE event_scopes DROP COLUMN user_command;
            DROP TABLE session_read_live_tasks; DROP TABLE session_read_footprints; DROP TABLE account_catalog_updates; DELETE FROM schema_migrations WHERE version >= 36; PRAGMA user_version = 35;",
            )
            .expect("restore v35 schema");
    drop(connection);
    let upgraded = Store::open(root.path()).expect("upgrade command scope");
    assert_eq!(
        upgraded.schema_version().expect("command schema"),
        migrations::CURRENT_SCHEMA_VERSION
    );
    let rows = upgraded
        .run_user_command_events(
            &SessionId::new("run-head-session"),
            &RunId::new("command-run"),
            0,
            256,
        )
        .expect("backfilled command marker");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 1);
}

#[test]
fn v34_scope_upgrade_backfills_legacy_usage_run_correlations() {
    let root = tempfile::tempdir().expect("old scope profile");
    let store = Store::open(root.path()).expect("current scope profile");
    let session = SessionId::new("run-head-session");
    let mut usage = raw_event(
        1,
        None,
        None,
        serde_json::json!({"type":"usage","input":7,"scope":{"run":"legacy-run"}}),
    );
    usage.worker_generation = store.worker_generation();
    store
        .append(&mut [usage])
        .expect("append legacy-scoped usage");
    let path = store.database_path().to_path_buf();
    drop(store);
    let connection = Connection::open(&path).expect("old scope database");
    connection
        .execute_batch(
            "DROP TABLE task_orphan_starts; DROP TABLE task_fact_heads;
            DROP INDEX event_scopes_usage_run;
            ALTER TABLE event_scopes DROP COLUMN usage_run_id;
            ALTER TABLE event_scopes DROP COLUMN budget_attempt;
            ALTER TABLE event_scopes DROP COLUMN user_command;
            DROP TABLE session_read_live_tasks; DROP TABLE session_read_footprints;
            DROP TABLE account_catalog_updates; DELETE FROM schema_migrations WHERE version >= 35;
            PRAGMA user_version = 34;",
        )
        .expect("restore previous candidate schema");
    drop(connection);
    let upgraded = Store::open(root.path()).expect("upgrade v34 scope profile");
    assert_eq!(
        upgraded.schema_version().expect("upgraded version"),
        migrations::CURRENT_SCHEMA_VERSION
    );
    let facts = upgraded
        .run_budget_events(&session, &RunId::new("legacy-run"), 0, 256)
        .expect("backfilled legacy usage correlation");
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].seq, 1);
}

#[test]
fn messagepack_scope_backfill_restores_run_and_tree_indexes() {
    let root = tempfile::tempdir().expect("scope store root");
    let store = Store::open(root.path()).expect("scope store");
    let session = SessionId::new("run-head-session");
    let mut journal = vec![
        state(1, "source-run", None, RunState::Done),
        event(
            2,
            Some("source-run"),
            None,
            EventPayload::NodeCommitted(TreeNode {
                node: NodeId::new("source-node"),
                parent: None,
                kind: NodeKind::UserTurn {
                    text: "source".into(),
                    attachments: Vec::new(),
                },
            }),
        ),
    ];
    for envelope in &mut journal {
        envelope.worker_generation = store.worker_generation();
    }
    store
        .append(&mut journal)
        .expect("append MessagePack journal");
    let path = store.database_path().to_path_buf();
    drop(store);
    let connection = Connection::open(&path).expect("open raw scope database");
    let storage: String = connection
        .query_row(
            "SELECT typeof(envelope_json) FROM events WHERE session_id = ?1 AND seq = 1",
            [session.as_str()],
            |row| row.get(0),
        )
        .expect("stored envelope type");
    assert_eq!(storage, "blob");
    connection
        .execute_batch("DELETE FROM event_scopes_ready; DELETE FROM event_scopes;")
        .expect("simulate interrupted scope backfill");
    drop(connection);
    let reopened = Store::open(root.path()).expect("reopen and backfill scopes");
    assert_eq!(
        reopened
            .headless_run_events(&RunId::new("source-run"))
            .expect("indexed run facts")
            .len(),
        2
    );
    let connection = reopened.connection().expect("store connection");
    assert_eq!(
        latest_tree_head(&connection, &session, None, None).expect("indexed tree head"),
        Some(NodeId::new("source-node"))
    );
}

#[test]
fn corrupt_scope_backfill_preserves_open_and_refuses_scoped_read() {
    let root = tempfile::tempdir().expect("scope store root");
    let store = Store::open(root.path()).expect("scope store");
    let session = SessionId::new("run-head-session");
    let run = RunId::new("source-run");
    let mut journal = vec![
        state(1, "source-run", None, RunState::Thinking),
        state(2, "source-run", None, RunState::Done),
    ];
    for envelope in &mut journal {
        envelope.worker_generation = store.worker_generation();
    }
    store.append(&mut journal).expect("append scope journal");
    let path = store.database_path().to_path_buf();
    drop(store);
    let raw = Connection::open(&path).expect("open raw scope database");
    raw.execute(
        "UPDATE events SET envelope_json = X'C1' WHERE session_id = ?1 AND seq = 2",
        [session.as_str()],
    )
    .expect("corrupt later envelope");
    drop(raw);

    let reopened = Store::open(root.path()).expect("corrupt suffix does not prevent open");
    let connection = reopened.connection().expect("reopened connection");
    let ready: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_scopes_ready", [], |row| {
            row.get(0)
        })
        .expect("scope readiness");
    assert_eq!(ready, 0, "failed backfill must remain unready");
    drop(connection);
    assert_eq!(
        reopened
            .headless_run_events(&run)
            .expect_err("scoped read must refuse damaged authority")
            .code,
        ErrorCode::StoreCorrupt
    );
}

#[test]
fn direct_insert_before_append_repairs_scope_index() {
    let mut connection = Connection::open_in_memory().expect("open scope database");
    migrations::migrate(&mut connection).expect("migrate scope database");
    connection
        .execute(
            "INSERT INTO sessions(id, created_at_ms, meta_json) VALUES (?1, 1, '{}')",
            ["run-head-session"],
        )
        .expect("insert session");
    let first = state(1, "first-run", None, RunState::Done);
    connection
            .execute(
                "INSERT INTO events(session_id, seq, envelope_json, event_id, committed_at_ms, payload_kind)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5)",
                params![
                    first.session_id.as_str(),
                    encode_envelope(&first).expect("encode first"),
                    first.event_id.as_str(),
                    to_sqlite_integer(first.committed_at_ms).expect("commit time"),
                    payload_kind(&first),
                ],
            )
            .expect("direct first insert");
    let second = state(2, "second-run", None, RunState::Done);
    insert_encoded_event(&connection, &second).expect("normal second append");
    let indexed: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_scopes", [], |row| row.get(0))
        .expect("indexed rows");
    assert_eq!(indexed, 2);
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM event_scopes_ready", [], |row| row
                .get::<_, i64>(0))
            .expect("ready marker"),
        1
    );
}

#[test]
fn headless_terminal_facts_decode_only_current_run() {
    for terminal_runs in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open facts database");
        migrations::migrate(&mut connection).expect("migrate facts database");
        let mut journal = (1..=terminal_runs)
            .map(|seq| state(seq, &format!("terminal-{seq}"), None, RunState::Done))
            .collect::<Vec<_>>();
        journal.push(state(terminal_runs + 1, "source-run", None, RunState::Done));
        insert_journal(&connection, &journal);
        HEADLESS_FACT_DECODE_COUNT.with(|count| count.set(0));
        durable_headless_run_facts(
            &connection,
            &SessionId::new("run-head-session"),
            &RunId::new("source-run"),
        )
        .expect("source facts");
        let decoded = HEADLESS_FACT_DECODE_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            decoded, 1,
            "{terminal_runs} old runs decoded {decoded} facts"
        );
    }
}

#[test]
fn tree_head_lookup_decodes_only_requested_branch_with_other_branch_history() {
    for other_nodes in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open tree database");
        migrations::migrate(&mut connection).expect("migrate tree database");
        let node = |seq: u64, branch: Option<&str>| {
            event(
                seq,
                Some(&format!("tree-run-{seq}")),
                branch,
                EventPayload::NodeCommitted(TreeNode {
                    node: NodeId::new(format!("tree-node-{seq}")),
                    parent: None,
                    kind: NodeKind::UserTurn {
                        text: format!("turn-{seq}"),
                        attachments: Vec::new(),
                    },
                }),
            )
        };
        let mut journal = vec![node(1, None)];
        journal.extend((2..=other_nodes + 1).map(|seq| node(seq, Some("other-branch"))));
        insert_journal(&connection, &journal);
        TREE_HEAD_DECODE_COUNT.with(|count| count.set(0));
        assert_eq!(
            latest_tree_head(&connection, &SessionId::new("run-head-session"), None, None)
                .expect("main tree head"),
            Some(NodeId::new("tree-node-1"))
        );
        let decoded = TREE_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded <= 1,
            "{other_nodes} other-branch nodes decoded {decoded} rows"
        );
        assert_eq!(
            latest_tree_head(
                &connection,
                &SessionId::new("run-head-session"),
                Some(&BranchId::new("other-branch")),
                None
            )
            .expect("branch tree head"),
            Some(NodeId::new(format!("tree-node-{}", other_nodes + 1)))
        );
    }
}

#[test]
fn delegated_tree_head_lookup_decodes_only_requested_agent() {
    for other_nodes in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open agent tree database");
        migrations::migrate(&mut connection).expect("migrate agent tree database");
        let node = |seq: u64, agent: &str| {
            let mut envelope = event(
                seq,
                Some(&format!("agent-run-{seq}")),
                None,
                EventPayload::NodeCommitted(TreeNode {
                    node: NodeId::new(format!("agent-node-{seq}")),
                    parent: None,
                    kind: NodeKind::UserTurn {
                        text: format!("agent-turn-{seq}"),
                        attachments: Vec::new(),
                    },
                }),
            );
            envelope.agent_id = Some(AgentId::new(agent));
            envelope
        };
        let mut journal = vec![node(1, "requested-agent")];
        journal.extend((2..=other_nodes + 1).map(|seq| node(seq, "other-agent")));
        insert_journal(&connection, &journal);
        TREE_HEAD_DECODE_COUNT.with(|count| count.set(0));
        assert_eq!(
            latest_tree_head(
                &connection,
                &SessionId::new("run-head-session"),
                None,
                Some(&AgentId::new("requested-agent")),
            )
            .expect("delegated tree head"),
            Some(NodeId::new("agent-node-1")),
        );
        let decoded = TREE_HEAD_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded <= 1,
            "{other_nodes} other agent nodes decoded {decoded} rows"
        );
    }
}

#[test]
fn queued_submit_reads_only_live_queue_delta() {
    for terminal_runs in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open queue database");
        migrations::migrate(&mut connection).expect("migrate queue database");
        let mut journal = Vec::new();
        let mut seq = 0_u64;
        for index in 1..=terminal_runs + 1 {
            let run_id = if index == 1 {
                "queued-run".to_owned()
            } else {
                format!("terminal-{index}")
            };
            seq += 1;
            journal.push(state(
                seq,
                &run_id,
                None,
                if index == 1 {
                    RunState::Queued
                } else {
                    RunState::Done
                },
            ));
            seq += 1;
            let user_id = EventId::new(format!("run-head-event-{seq}"));
            journal.push(user(seq, &run_id, None));
            seq += 1;
            journal.push(event(
                seq,
                Some(&run_id),
                None,
                EventPayload::QueueChanged(QueueDelta {
                    revision: if index == terminal_runs + 1 {
                        seq + 9
                    } else {
                        seq
                    },
                    change: QueueChange::Enqueued {
                        row: QueueRow {
                            id: user_id,
                            text: "queued".into(),
                            mode: DeliveryMode::Queue,
                            ordinal: 1,
                            created_at_ms: seq,
                        },
                    },
                }),
            ));
        }
        insert_journal(&connection, &journal);
        backfill_run_head_projections(&mut connection).expect("project queued run");
        QUEUE_DECODE_COUNT.with(|count| count.set(0));
        let (revision, entries) = queue_entries(&connection, &SessionId::new("run-head-session"))
            .expect("live queue view");
        assert_eq!(revision, seq + 9);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].run_id, RunId::new("queued-run"));
        let decoded = QUEUE_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded <= 2,
            "{terminal_runs} old turns decoded {decoded} queue rows"
        );
    }
}

#[test]
fn retry_source_lookup_decodes_only_latest_main_turn() {
    for terminal_runs in [10_u64, 100] {
        let mut connection = Connection::open_in_memory().expect("open retry database");
        migrations::migrate(&mut connection).expect("migrate retry database");
        let mut journal = Vec::new();
        let mut seq = 0_u64;
        for index in 1..=terminal_runs {
            let run_id = format!("terminal-{index}");
            seq += 1;
            journal.push(user(seq, &run_id, None));
            seq += 1;
            journal.push(state(seq, &run_id, None, RunState::Done));
        }
        seq += 1;
        let user_seq = seq;
        journal.push(user(seq, "latest-failed", None));
        seq += 1;
        journal.push(event(
            seq,
            Some("latest-failed"),
            None,
            EventPayload::RunFailed {
                code: ErrorCode::ProviderError,
                message: "provider failed".into(),
                retryable: false,
                presentation: None,
            },
        ));
        seq += 1;
        journal.push(state(seq, "latest-failed", None, RunState::Errored));
        insert_journal(&connection, &journal);
        backfill_run_head_projections(&mut connection).expect("project failed run");
        PROMPT_SOURCE_DECODE_COUNT.with(|count| count.set(0));
        assert_eq!(
            main_timeline_run_prompt_source(
                &connection,
                &SessionId::new("run-head-session"),
                &RunId::new("latest-failed"),
            )
            .expect("indexed prompt source"),
            Some((RunId::new("latest-failed"), user_seq)),
        );
        let prompt_decoded = PROMPT_SOURCE_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            prompt_decoded <= 1,
            "{terminal_runs} old turns decoded {prompt_decoded} prompt rows"
        );
        RETRY_DECODE_COUNT.with(|count| count.set(0));
        let selected = indexed_latest_main_timeline_failed_turn(
            &connection,
            &SessionId::new("run-head-session"),
        )
        .expect("indexed retry source");
        assert_eq!(
            selected,
            Some((
                RunId::new("latest-failed"),
                RunId::new("latest-failed"),
                user_seq,
            ))
        );
        let decoded = RETRY_DECODE_COUNT.with(std::cell::Cell::get);
        assert!(
            decoded <= 3,
            "{terminal_runs} old turns decoded {decoded} retry rows"
        );
    }
}

#[test]
fn projection_matches_both_full_reducers_for_prefixes_branches_retries_and_compaction() {
    let journal = representative_journal();
    for prefix in 0..=journal.len() {
        assert_projection_equivalent(&journal[..prefix]);
    }

    let mut forked = journal;
    for envelope in &mut forked {
        envelope.session_id = SessionId::new("forked-session");
        envelope.branch_id = None;
    }
    assert_projection_equivalent(&forked);

    for seed in 0..64 {
        let generated = generated_journal(seed);
        for prefix in 0..=generated.len() {
            assert_projection_equivalent(&generated[..prefix]);
        }
    }
}

#[test]
fn committed_append_batches_incrementally_match_full_recomputation() {
    let mut connection = Connection::open_in_memory().expect("open in-memory database");
    migrations::migrate(&mut connection).expect("migrate database");
    connection
        .execute(
            "INSERT INTO sessions(id, created_at_ms, meta_json) VALUES (?1, 1, '{}')",
            ["run-head-session"],
        )
        .expect("insert append-test session");
    let session_id = SessionId::new("run-head-session");
    let source = generated_journal(17);
    let mut journal = Vec::new();
    let mut offset = 0;
    for batch_len in [1, 5, 2, 9, 3, 11, 7, 10] {
        let mut batch = source[offset..offset + batch_len].to_vec();
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("begin append transaction");
        append_transaction_envelopes(&transaction, &session_id, 99, &mut batch)
            .expect("append projected batch");
        transaction.commit().expect("commit projected batch");
        journal.extend(batch);
        offset += batch_len;
        assert_eq!(
            load_projected_run_heads(&connection, &session_id)
                .expect("load incremental projection"),
            legacy_durable_runs(&journal).expect("recompute appended journal")
        );
    }
    assert_eq!(offset, source.len());
}

#[test]
fn terminal_failure_batch_matches_the_legacy_full_scan() {
    let mut connection = Connection::open_in_memory().expect("open in-memory database");
    migrations::migrate(&mut connection).expect("migrate database");
    connection
        .execute(
            "INSERT INTO sessions(id, created_at_ms, meta_json) VALUES (?1, 1, '{}')",
            ["run-head-session"],
        )
        .expect("insert terminal-test session");
    let session_id = SessionId::new("run-head-session");
    let run_id = RunId::new("load-stalled-run");

    let mut active = vec![state(1, run_id.as_str(), None, RunState::Thinking)];
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin active append");
    append_transaction_envelopes(&transaction, &session_id, 99, &mut active)
        .expect("append active state");
    transaction.commit().expect("commit active state");

    let mut terminal = vec![
        event(
            2,
            Some(run_id.as_str()),
            None,
            EventPayload::RunFailed {
                code: ErrorCode::ProviderError,
                message: "process start failed".into(),
                retryable: true,
                presentation: None,
            },
        ),
        state(3, run_id.as_str(), None, RunState::Errored),
        event(
            4,
            None,
            None,
            EventPayload::SessionState(SessionState::Idle { interrupted: false }),
        ),
    ];
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin terminal append");
    append_transaction_envelopes(&transaction, &session_id, 100, &mut terminal)
        .expect("append adjacent terminal facts");
    transaction
        .commit()
        .expect("commit adjacent terminal facts");

    let journal = active.into_iter().chain(terminal).collect::<Vec<_>>();
    let legacy = legacy_run_states(&journal).expect("legacy full-scan state");
    let projected = latest_run_state(&connection, &session_id, &run_id)
        .expect("projected state query")
        .expect("projected run exists");
    assert_eq!(legacy.get(&run_id), Some(&projected));
    assert_eq!(projected.0, RunState::Errored);
    assert!(projected.0.is_terminal());
}

#[test]
fn stateful_nonterminal_lookup_ignores_user_and_retry_only_heads() {
    let mut connection = Connection::open_in_memory().expect("open in-memory database");
    migrations::migrate(&mut connection).expect("migrate database");
    let user_only = [user(1, "run-user-only", None)];
    insert_journal(&connection, &user_only);
    let session_id = SessionId::new("run-head-session");
    backfill_run_head_projections(&mut connection).expect("backfill user-only journal");

    assert!(!has_nonterminal_run(&connection, &session_id).expect("query user-only head"));
    let user_head = projected_run_head(&connection, &session_id, &RunId::new("run-user-only"))
        .expect("load user-only head")
        .expect("user-only head exists for daemon reduction");
    assert_eq!(user_head.state, RunState::Queued);
    assert_eq!(user_head.state_seq, None);

    let mut retry_only = [raw_event(
        0,
        Some("run-retry-only"),
        None,
        RunRetryEventPayload::RunRetried {
            failed_run_id: RunId::new("run-user-only"),
            prompt_run_id: RunId::new("run-user-only"),
            user_seq: 1,
        }
        .to_payload_value()
        .expect("serialize retry-only head"),
    )];
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin retry-only append");
    append_transaction_envelopes(&transaction, &session_id, 99, &mut retry_only)
        .expect("append retry-only head");
    transaction.commit().expect("commit retry-only head");
    assert!(!has_nonterminal_run(&connection, &session_id).expect("query retry-only head"));

    let mut stateful = [state(2, "run-user-only", None, RunState::Queued)];
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin stateful append");
    append_transaction_envelopes(&transaction, &session_id, 100, &mut stateful)
        .expect("append stateful head");
    transaction.commit().expect("commit stateful head");
    assert!(has_nonterminal_run(&connection, &session_id).expect("query stateful head"));

    let mut terminal = [state(99, "run-user-only", None, RunState::Done)];
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin terminal append");
    append_transaction_envelopes(&transaction, &session_id, 101, &mut terminal)
        .expect("append terminal head");
    transaction.commit().expect("commit terminal head");
    assert!(!has_nonterminal_run(&connection, &session_id).expect("query terminal head"));
}

#[test]
fn group_commit_updates_and_rolls_back_stateful_projections_with_the_journal() {
    let root = tempfile::tempdir().expect("profile");
    let store = Store::open(root.path()).expect("open store");
    let session_a = SessionId::new("run-head-group-a");
    let session_b = SessionId::new("run-head-group-b");
    let mut envelope_a = state(0, "run-a", None, RunState::Queued);
    envelope_a.session_id = session_a.clone();
    envelope_a.event_id = EventId::new("run-head-group-event-a");
    let mut envelope_b = state(0, "run-b", None, RunState::Thinking);
    envelope_b.session_id = session_b.clone();
    envelope_b.event_id = EventId::new("run-head-group-event-b");
    let mut batches = vec![
        JournalAppendBatch {
            envelopes: vec![envelope_a],
            validate_worker_transitions: false,
        },
        JournalAppendBatch {
            envelopes: vec![envelope_b],
            validate_worker_transitions: false,
        },
    ];
    let reject_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reject = std::sync::Arc::clone(&reject_once);
    store
        .connection()
        .expect("journal connection")
        .commit_hook(Some(move || {
            reject.swap(false, std::sync::atomic::Ordering::SeqCst)
        }))
        .expect("install rejecting commit hook");

    store
        .append_group(&mut batches)
        .expect_err("reject stateful outer commit");
    {
        let connection = store
            .connection()
            .expect("journal connection after rollback");
        let event_count = connection
            .query_row("SELECT COUNT(*) FROM events", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count rolled-back events");
        let projection_count = connection
            .query_row("SELECT COUNT(*) FROM run_heads", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count rolled-back projections");
        assert_eq!((event_count, projection_count), (0, 0));
    }

    let outcomes = store
        .append_group(&mut batches)
        .expect("retry stateful group commit");
    assert!(outcomes.iter().all(Result::is_ok));
    let connection = store.connection().expect("journal connection after commit");
    assert_eq!(
        latest_run_state(&connection, &session_a, &RunId::new("run-a"))
            .expect("load committed run a")
            .map(|(state, _, _)| state),
        Some(RunState::Queued)
    );
    assert_eq!(
        latest_run_state(&connection, &session_b, &RunId::new("run-b"))
            .expect("load committed run b")
            .map(|(state, _, _)| state),
        Some(RunState::Thinking)
    );
}

/// MUTATION CHECK: remove one projected run from `expected` or change its
/// state. Expected runtime failure on both passes: exact equality proves
/// v23's run-head backfill remains untouched through v33 and reopen.
#[test]
fn store_open_migrates_and_backfills_a_v22_journal_idempotently() {
    let root = tempfile::tempdir().expect("profile");
    let database_path;
    let mut journal = representative_journal();
    let expected = legacy_durable_runs(&journal).expect("reduce v22 fixture");
    {
        let store = Store::open(root.path()).expect("open current store");
        database_path = store.database_path().to_path_buf();
        store
            .append(&mut journal)
            .expect("append v22 fixture journal");
    }
    let raw = Connection::open(&database_path).expect("open raw v22 fixture");
    raw.execute_batch(
        "DROP TRIGGER events_authority_inserted;
             DROP TRIGGER events_authority_updated;
             DROP TRIGGER events_authority_deleted;
             DROP TRIGGER sessions_authority_advanced;
             DROP TABLE event_authority_keys;
             ALTER TABLE sessions DROP COLUMN journal_event_seq_high_water;
             ALTER TABLE sessions DROP COLUMN journal_mutation_generation;
             DROP TABLE workspace_unavailable_runs;
             ALTER TABLE hook_dispatch_outbox DROP COLUMN workspace_unavailable;
             ALTER TABLE hook_dispatch_outbox DROP COLUMN run_id;
             DROP TABLE checkpoints;
             DROP TABLE loom_registry_events;
             DROP TABLE loom_agent_type_revisions;
             ALTER TABLE loom_agent_types DROP COLUMN archived;
             ALTER TABLE loom_workflows DROP COLUMN archived;
             ALTER TABLE loom_cli_install_jobs DROP COLUMN cancelled;
             ALTER TABLE loom_cli_install_events DROP COLUMN cancelled;
             DROP TABLE workflow_node_states;
             DROP TABLE workflow_graph_instances;
             ALTER TABLE profile_meta DROP COLUMN boot_publication_pending;
             ALTER TABLE profile_meta DROP COLUMN workflow_graph_backfill_version;
             DROP TABLE provider_view_request_history;
             DROP TABLE provider_view_history_blocks;
             DROP TABLE provider_view_history_segments;
             DROP TABLE provider_view_gc;
             DROP TABLE provider_view_blocks;
             DROP TABLE provider_view_requests;
             DROP TABLE provider_view_session_cursors;
             DROP TABLE run_turns;
             DROP INDEX run_heads_branch_state;
             DROP TRIGGER event_scopes_authority_updated;
             DROP TRIGGER event_scopes_authority_inserted;
             DROP TRIGGER event_scopes_authority_deleted;
             DROP TABLE event_scopes_ready;
             DROP TABLE task_orphan_starts;
             DROP TABLE task_fact_heads;
             DROP TABLE session_read_live_tasks;
             DROP TABLE session_read_footprints;
             DROP TABLE event_scopes;
             DROP TABLE run_heads;
             DROP TABLE run_head_sessions;
         DROP TABLE account_catalog_updates;
             DELETE FROM schema_migrations WHERE version >= 23;
             PRAGMA user_version = 22;",
    )
    .expect("rewind fixture to v22");
    drop(raw);

    for pass in 0..2 {
        let store = Store::open(root.path()).expect("migrate v22 store");
        assert_eq!(
            store.schema_version().expect("schema version"),
            migrations::CURRENT_SCHEMA_VERSION
        );
        let connection = store.connection().expect("migrated journal connection");
        assert_eq!(
            load_projected_run_heads(&connection, &SessionId::new("run-head-session"))
                .expect("load migrated projection"),
            expected,
            "migration pass {pass}"
        );
    }
}

#[test]
fn projection_backfill_is_resumable_and_corruption_rebuilds_transactionally() {
    let mut connection = Connection::open_in_memory().expect("open in-memory database");
    migrations::migrate(&mut connection).expect("migrate database");
    let mut journal = representative_journal();
    insert_journal(&connection, &journal);
    let session_id = SessionId::new("run-head-session");
    let expected = legacy_durable_runs(&journal).expect("legacy reduction");

    backfill_run_head_projections(&mut connection).expect("initial resumable backfill");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id).expect("load backfill"),
        expected
    );
    backfill_run_head_projections(&mut connection).expect("idempotent backfill");

    connection
        .execute(
            "DELETE FROM run_heads WHERE session_id = ?1 AND run_id = 'run-b'",
            [session_id.as_str()],
        )
        .expect("delete projected row");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id).expect("rebuild missing row"),
        expected
    );

    connection
        .execute(
            "UPDATE run_heads SET checksum = zeroblob(32)
                 WHERE session_id = ?1 AND run_id = 'run-a'",
            [session_id.as_str()],
        )
        .expect("corrupt projected row");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id).expect("rebuild corrupt row"),
        expected
    );

    connection
        .execute(
            "UPDATE run_heads SET checksum = printf('%032d', 0)
                 WHERE session_id = ?1 AND run_id = 'run-b'",
            [session_id.as_str()],
        )
        .expect("replace projected checksum with wrong SQLite storage class");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id)
            .expect("rebuild malformed row storage class"),
        expected
    );

    connection
        .execute(
            "UPDATE run_head_sessions SET through_seq = 'corrupt'
                 WHERE session_id = ?1",
            [session_id.as_str()],
        )
        .expect("replace projection watermark with wrong SQLite storage class");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id)
            .expect("rebuild malformed metadata storage class"),
        expected
    );

    connection
        .execute(
            "UPDATE run_heads SET run_id = 'damaged-run-a'
                 WHERE session_id = ?1 AND run_id = 'run-a'",
            [session_id.as_str()],
        )
        .expect("damage projected primary-key identity");
    assert_eq!(
        projected_run_head(&connection, &session_id, &RunId::new("run-a"))
            .expect("rebuild missing targeted head"),
        expected.get(&RunId::new("run-a")).cloned()
    );

    let next_seq = u64::try_from(journal.len()).expect("journal length") + 1;
    let new_head = state(next_seq, "run-new", None, RunState::Queued);
    connection
        .execute(
            "INSERT INTO events(
                     session_id, seq, envelope_json, event_id,
                     committed_at_ms, payload_kind
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session_id.as_str(),
                to_sqlite_integer(next_seq).expect("new seq"),
                encode_envelope(&new_head).expect("encode new head"),
                new_head.event_id.as_str(),
                to_sqlite_integer(new_head.committed_at_ms).expect("new commit time"),
                payload_kind(&new_head),
            ],
        )
        .expect("insert crash-truncated journal suffix");
    journal.push(new_head);
    let expected_after_suffix = legacy_durable_runs(&journal).expect("legacy suffix reduction");
    assert_eq!(
        load_projected_run_heads(&connection, &session_id).expect("rebuild stale watermark"),
        expected_after_suffix
    );

    let before_seq = journal_latest_seq(&connection, &session_id).expect("journal head");
    let mut rolled_back = [state(0, "rolled-back-run", None, RunState::Queued)];
    {
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("begin append transaction");
        append_transaction_envelopes(&transaction, &session_id, 99, &mut rolled_back)
            .expect("append inside uncommitted transaction");
    }
    assert_eq!(
        journal_latest_seq(&connection, &session_id).expect("journal head after rollback"),
        before_seq
    );
    assert_eq!(
        load_projected_run_heads(&connection, &session_id).expect("projection after rollback"),
        expected_after_suffix
    );

    let checkpoint = run_heads_projection_checkpoint(&connection, &session_id).expect("checkpoint");
    let payload = rmp_serde::from_slice::<RunHeadsCheckpointPayload>(&checkpoint.payload)
        .expect("decode checkpoint");
    assert_eq!(payload.version, RUN_HEADS_PAYLOAD_VERSION);
    assert_eq!(payload.heads.len(), expected_after_suffix.len());
    let nonterminal_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
                 SELECT run_id, state_json, state_seq, terminal, accepted_seq,
                        branch_id, prompt_run_id, checksum
                 FROM run_heads
                 WHERE session_id = ?1 AND terminal = 0 AND state_seq IS NOT NULL
                 ORDER BY state_seq DESC LIMIT 1",
        )
        .and_then(|mut statement| {
            statement
                .query_map([session_id.as_str()], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .expect("explain nonterminal lookup");
    assert!(
        nonterminal_plan
            .iter()
            .any(|detail| detail.contains("run_heads_nonterminal")),
        "nonterminal lookup plan: {nonterminal_plan:?}"
    );
    let cancellation_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
                 SELECT run_id, state_json, state_seq, terminal, accepted_seq,
                        branch_id, prompt_run_id, checksum
                 FROM run_heads WHERE session_id = ?1 AND run_id = ?2",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![session_id.as_str(), "run-a"], |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .expect("explain targeted cancellation lookup");
    assert!(
        cancellation_plan
            .iter()
            .any(|detail| detail.contains("sqlite_autoindex_run_heads_1")),
        "targeted cancellation plan: {cancellation_plan:?}"
    );
}
