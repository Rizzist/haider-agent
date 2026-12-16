#![allow(clippy::expect_used)]

use super::*;

#[tokio::test]
async fn usage_limit_checkpoint_keeps_only_the_current_partial_suffix() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let session = SessionId::new("parked-partial-session");
    let run = RunId::new("parked-partial-run");
    let item = ItemId::new("incomplete-before-park");
    let partial = ReplyText::from("already committed");
    let mut facts = vec![
        fact(
            &store,
            &session,
            &run,
            "partial",
            EventPayload::Item(ItemEvent::Completed {
                item_id: item.clone(),
                item: TurnItem::IncompleteAgentMessage {
                    text: partial.clone(),
                    interruption: ErrorPresentation::new(
                        "rate-limited",
                        "Interrupted",
                        "Provider limit",
                        ErrorScope::Turn,
                        [ErrorAction::Wait],
                    ),
                },
            }),
        ),
        fact(
            &store,
            &session,
            &run,
            "park",
            EventPayload::RunParked(haider_protocol::state::RunParkedV1 {
                until_ms: Some(1_700_000_001_000),
                window: "session_5h".to_owned(),
                provider: "anthropic".to_owned(),
                account: "work".to_owned(),
                model: None,
                source: haider_protocol::state::LimitResetSource::Header,
                credit_offer: false,
            }),
        ),
    ];
    StoreHandle::append(&store, &mut facts)
        .await
        .expect("append");
    let mut reductions = HashMap::new();
    for envelope in &facts {
        reduce(&mut reductions, envelope);
    }
    let reduction = reductions.get(&run).expect("run reduction");
    assert_eq!(reduction.parked_partial_item.as_ref(), Some(&item));
    assert_eq!(reduction.incomplete_items.get(&item), Some(&partial));
    let resumed = fact(
        &store,
        &session,
        &run,
        "resumed",
        EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
            cause: haider_protocol::state::RunResumeCauseV1::Reset,
            until_ms: Some(1_700_000_001_000),
            window: "session_5h".to_owned(),
            source: haider_protocol::state::LimitResetSource::Header,
            provider: "anthropic".to_owned(),
            account: "work".to_owned(),
        }),
    );
    reduce(&mut reductions, &resumed);
    let reduction = reductions.get(&run).expect("run");
    assert!(reduction.resumed_limit_pending);
    assert_eq!(reduction.parked_partial_item.as_ref(), Some(&item));
    assert_eq!(
        reduction
            .parked_event
            .as_ref()
            .and_then(|parked| parked.until_ms),
        Some(1_700_000_001_000)
    );
}

#[tokio::test]
async fn restart_rearms_park_and_replays_resume_before_next_request() {
    assert_restart_rearms_park_and_replays_resume(None).await;
}

#[tokio::test]
async fn old_parent_v10_checkpoint_replays_a_quota_wait() {
    assert_restart_rearms_park_and_replays_resume(Some("startup-turn-recovery-v10")).await;
}

async fn assert_restart_rearms_park_and_replays_resume(old_version: Option<&'static str>) {
    let root = tempfile::tempdir().expect("profile");
    let first = SqliteStoreHandle::open(root.path())
        .await
        .expect("first store");
    let session = SessionId::new("limit-restart-session");
    let run = RunId::new("limit-restart-run");
    let device = DeviceId::new("limit-restart-device");
    first
        .create_session(haider_core::SessionCreateCommand {
            model_catalog_key: None,
            resolved_model: None,
            command_id: "limit-restart-create".into(),
            request_digest: "limit-restart-digest".into(),
            request_json: r#"{"session":"limit-restart"}"#.into(),
            session_id: session.clone(),
            cwd: std::env::current_dir()
                .expect("cwd")
                .to_string_lossy()
                .into_owned(),
            provider: "fake".into(),
            model: "fake-model".into(),
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new("limit-restart-create-event"),
            device_id: device.clone(),
        })
        .await
        .expect("create session");
    let parked = haider_protocol::state::RunParkedV1 {
        until_ms: Some(1_700_000_100_000),
        window: "weekly_opus".to_owned(),
        provider: "fake".to_owned(),
        account: "local-alias".to_owned(),
        model: Some("claude-opus-4".to_owned()),
        source: haider_protocol::state::LimitResetSource::BodyTyped,
        credit_offer: true,
    };
    let waiting = RunState::Waiting {
        reason: WaitReason::UsageLimit {
            until_ms: parked.until_ms,
            window: parked.window.clone(),
            provider: parked.provider.clone(),
            account: parked.account.clone(),
            source: parked.source,
            credit_offer: parked.credit_offer,
        },
    };
    let mut events = vec![
        fact(
            &first,
            &session,
            &run,
            "limit-restart-user",
            EventPayload::UserMessage {
                text: "continue after reset".into(),
                attachments: Vec::new(),
                mode: haider_protocol::DeliveryMode::Steer,
            },
        ),
        fact(
            &first,
            &session,
            &run,
            "limit-restart-park",
            EventPayload::RunParked(parked.clone()),
        ),
        fact(
            &first,
            &session,
            &run,
            "limit-restart-wait",
            EventPayload::RunState(waiting),
        ),
    ];
    StoreHandle::append(&first, &mut events)
        .await
        .expect("append park");
    if let Some(old_version) = old_version {
        let boundary = events.last().expect("waiting boundary");
        let reductions = HashMap::new();
        // Both parent lanes called their different reducers v10. A cache
        // produced without quota support can omit this parked run entirely.
        let payload = rmp_serde::to_vec_named(&DurableTurnRecoveryCheckpointRef {
            shape_version: CHECKPOINT_SHAPE_VERSION,
            reducer_version: old_version,
            through_seq: boundary.seq,
            reductions: &reductions,
        })
        .expect("old checkpoint");
        first
            .put_projection_checkpoint(SessionProjectionCheckpoint {
                session_id: session.clone(),
                projection: CHECKPOINT_PROJECTION.into(),
                timeline_key: CHECKPOINT_TIMELINE.into(),
                through_seq: boundary.seq,
                boundary_event_id: boundary.event_id.clone(),
                payload,
            })
            .await
            .expect("install parent v10 checkpoint");
    }
    first.close().await.expect("stop first daemon store");
    let second = SqliteStoreHandle::open(root.path())
        .await
        .expect("second store");
    if old_version.is_some() {
        let (_, cursor) = load_recovery_checkpoint(&second, &session)
            .await
            .expect("old parent cache is readable but incompatible");
        assert_eq!(
            cursor, 0,
            "the merged reducer must replay either parent's v10"
        );
    }
    let recovered = recover_interrupted_turns(&second, &device)
        .await
        .expect("recover park");
    let [RecoveredWork::LimitWait(recovered)] = recovered.as_slice() else {
        panic!("park must remain live across restart");
    };
    assert!(!recovered.resumed_already);
    assert_eq!(recovered.until_ms, parked.until_ms);
    assert_eq!(recovered.window, "weekly_opus");
    let mut resumed = vec![
        fact(
            &second,
            &session,
            &run,
            "limit-restart-resumed",
            EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                cause: haider_protocol::state::RunResumeCauseV1::Reset,
                until_ms: parked.until_ms,
                window: parked.window.clone(),
                source: parked.source,
                provider: parked.provider.clone(),
                account: parked.account.clone(),
            }),
        ),
        fact(
            &second,
            &session,
            &run,
            "limit-restart-thinking",
            EventPayload::RunState(RunState::Thinking),
        ),
    ];
    StoreHandle::append(&second, &mut resumed)
        .await
        .expect("append resume");
    second.close().await.expect("stop second daemon store");
    let third = SqliteStoreHandle::open(root.path())
        .await
        .expect("third store");
    let recovered = recover_interrupted_turns(&third, &device)
        .await
        .expect("recover resume gap");
    let [RecoveredWork::LimitWait(recovered)] = recovered.as_slice() else {
        panic!("resume gap must replay the same accepted turn");
    };
    assert!(recovered.resumed_already);
    assert_eq!(recovered.account, "local-alias");
    assert_eq!(recovered.provider_request_ordinal, 0);
}

#[derive(Default)]
struct RecordingVisitor {
    active_session: Option<SessionId>,
    counts: HashMap<SessionId, usize>,
    pages: usize,
}

#[async_trait::async_trait]
impl StartupJournalVisitor for RecordingVisitor {
    async fn start_session(&mut self, session_id: &SessionId) -> Result<u64, HaiderError> {
        assert!(self.active_session.replace(session_id.clone()).is_none());
        Ok(0)
    }

    async fn visit_page(
        &mut self,
        session_id: &SessionId,
        page: &[RawEnvelope],
    ) -> Result<(), HaiderError> {
        assert_eq!(self.active_session.as_ref(), Some(session_id));
        *self.counts.entry(session_id.clone()).or_default() += page.len();
        self.pages += 1;
        Ok(())
    }

    async fn finish_session(
        &mut self,
        _store: &SqliteStoreHandle,
        session_id: &SessionId,
    ) -> Result<(), HaiderError> {
        assert_eq!(self.active_session.take().as_ref(), Some(session_id));
        Ok(())
    }
}

#[test]
fn provider_attempt_after_workflow_deferral_remains_fail_closed() {
    assert!(provider_request_precedes_deferral(Some(20), 21));
    assert!(
        !provider_request_precedes_deferral(Some(22), 21),
        "a later attempt marker means provider delivery may have begun"
    );
    assert!(
        !provider_request_precedes_deferral(Some(21), 21),
        "an equal coordinate is not a committed-before relationship"
    );
    assert!(
        !provider_request_precedes_deferral(None, 21),
        "a deferral without a durable provider attempt is corrupt/ambiguous"
    );
}

fn fact(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    run_id: &RunId,
    event_id: &str,
    payload: EventPayload,
) -> RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(event_id),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(run_id.clone()),
        agent_id: None,
        device_id: DeviceId::new("turn-checkpoint-test"),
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
        payload: serde_json::to_value(payload)
            .expect("encode recovery fact")
            .into(),
    }
}

fn extension_fact(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    run_id: &RunId,
    event_id: &str,
    kind: &str,
    data: serde_json::Value,
) -> RawEnvelope {
    fact(
        store,
        session_id,
        run_id,
        event_id,
        EventPayload::Item(ItemEvent::Completed {
            item_id: ItemId::new(format!("{event_id}-item")),
            item: TurnItem::Extension {
                kind: kind.into(),
                data,
            },
        }),
    )
}

#[tokio::test]
async fn daemon_restart_preserves_route_wait_with_partial_and_completed_tool_effects() {
    let root = tempfile::tempdir().expect("profile");
    let first = SqliteStoreHandle::open(root.path())
        .await
        .expect("first store");
    let session_id = SessionId::new("route-wait-restart");
    let run_id = RunId::new("route-wait-run");
    let item_id = ItemId::new("route-wait-message");
    let tool_item_id = ItemId::new("route-wait-tool");
    let completed_tool_item_id = ItemId::new("route-wait-completed-tool");
    let device_id = DeviceId::new("route-wait-device");
    first
        .create_session(haider_core::SessionCreateCommand {
            resolved_model: None,
            command_id: "create-route-wait".into(),
            request_digest: "create-route-wait-digest".into(),
            request_json: r#"{"session":"route-wait"}"#.into(),
            session_id: session_id.clone(),
            cwd: std::env::current_dir()
                .expect("cwd")
                .to_string_lossy()
                .into_owned(),
            provider: "fake".into(),
            model_catalog_key: None,
            model: "fake-model".into(),
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new("create-route-wait-event"),
            device_id: device_id.clone(),
        })
        .await
        .expect("create session");
    let completed_args = serde_json::json!({"path":"completed.rs"});
    let completed_result = haider_protocol::tool::BoundedResult {
        preview: "completed once".into(),
        truncated: false,
        truncation: None,
        effects: Vec::new(),
        data: None,
        artifact: None,
        images: Vec::new(),
        cursor: None,
        status: haider_protocol::tool::ToolResultStatus::Completed,
        reason: None,
        presentation: None,
        orchestration: None,
    };
    let request_attempt = CacheRequestAttemptV1 {
        ordinal: 11,
        correlation: None,
        diagnostic: haider_protocol::provider::CacheRequestDiagnosticV1 {
            history_message_count: 1,
            stable_prefix_tokens: 8,
            breakpoint_hashes: Default::default(),
            cache_domain_hash: Some("route-wait-domain".into()),
            cache_domain_changed: None,
            previous_breakpoint: None,
            prefix_match: haider_protocol::provider::CachePrefixMatchV1::Unavailable,
            control: haider_protocol::provider::CacheControlObservationV1::NotRequired,
            cacheable_minimum_tokens: None,
            reuse_gap_ms: None,
            rewarm: None,
            classification: None,
        },
    }
    .extension_item()
    .expect("cache request attempt");
    let mut interrupted = vec![
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-user",
            EventPayload::UserMessage {
                text: "keep going after reconnect".into(),
                attachments: Vec::new(),
                mode: haider_protocol::DeliveryMode::Steer,
            },
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-request-attempt",
            EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("route-wait-request-attempt-item"),
                item: request_attempt,
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-item-started",
            EventPayload::Item(ItemEvent::Started {
                item_id: item_id.clone(),
                item: TurnItem::AgentMessage {
                    text: String::new().into(),
                },
            }),
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-attempt",
            ROUTE_REPLAY_ATTEMPT_EXTENSION_KIND,
            serde_json::json!({"response_epoch": 7}),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-item-delta",
            EventPayload::Item(ItemEvent::Delta {
                item_id: item_id.clone(),
                delta: ItemDelta::Text {
                    text: "durable ".into(),
                },
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-item-second-delta",
            EventPayload::Item(ItemEvent::Delta {
                item_id: item_id.clone(),
                delta: ItemDelta::Text {
                    text: "prefix".into(),
                },
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-item-completed-before-tool",
            EventPayload::Item(ItemEvent::Completed {
                item_id,
                item: TurnItem::AgentMessage {
                    text: "durable prefix".into(),
                },
            }),
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-partial-start",
            ROUTE_REPLAY_EVENT_EXTENSION_KIND,
            serde_json::json!({
                "response_epoch": 7,
                "stream_event": StreamEvent::ToolCallStart {
                    call_id: "route-tool-call".into(),
                    name: "inspect".into(),
                }
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-tool-started",
            EventPayload::Item(ItemEvent::Started {
                item_id: tool_item_id.clone(),
                item: TurnItem::ToolCall {
                    call_id: "route-tool-call".into(),
                    name: "inspect".into(),
                    args: serde_json::json!({}),
                    status: ToolStatus::InProgress,
                    activity: None,
                },
            }),
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-partial-args",
            ROUTE_REPLAY_EVENT_EXTENSION_KIND,
            serde_json::json!({
                "response_epoch": 7,
                "stream_event": StreamEvent::ToolCallArgsDelta {
                    call_id: "route-tool-call".into(),
                    args_fragment: r#"{"path":"src"#.into(),
                }
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-completed-tool-started",
            EventPayload::Item(ItemEvent::Started {
                item_id: completed_tool_item_id.clone(),
                item: TurnItem::ToolCall {
                    call_id: "completed-before-restart".into(),
                    name: "inspect".into(),
                    args: serde_json::json!({}),
                    status: ToolStatus::InProgress,
                    activity: None,
                },
            }),
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-completed-start",
            ROUTE_REPLAY_EVENT_EXTENSION_KIND,
            serde_json::json!({
                "response_epoch": 7,
                "stream_event": StreamEvent::ToolCallStart {
                    call_id: "completed-before-restart".into(),
                    name: "inspect".into(),
                }
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-completed-tool-delta",
            EventPayload::Item(ItemEvent::Delta {
                item_id: completed_tool_item_id.clone(),
                delta: ItemDelta::ToolArgs {
                    fragment: completed_args.to_string(),
                },
            }),
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-completed-args",
            ROUTE_REPLAY_EVENT_EXTENSION_KIND,
            serde_json::json!({
                "response_epoch": 7,
                "stream_event": StreamEvent::ToolCallArgsDelta {
                    call_id: "completed-before-restart".into(),
                    args_fragment: completed_args.to_string(),
                }
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-completed-tool-closed",
            EventPayload::Item(ItemEvent::Completed {
                item_id: completed_tool_item_id,
                item: TurnItem::ToolCall {
                    call_id: "completed-before-restart".into(),
                    name: "inspect".into(),
                    args: completed_args.clone(),
                    status: ToolStatus::Completed,
                    activity: None,
                },
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-completed-tool-result",
            EventPayload::ToolResult {
                call_id: "completed-before-restart".into(),
                result: completed_result.clone(),
            },
        ),
        extension_fact(
            &first,
            &session_id,
            &run_id,
            "route-replay-completed-end",
            ROUTE_REPLAY_EVENT_EXTENSION_KIND,
            serde_json::json!({
                "response_epoch": 7,
                "stream_event": StreamEvent::ToolCallEnd {
                    call_id: "completed-before-restart".into(),
                }
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-tool-delta",
            EventPayload::Item(ItemEvent::Delta {
                item_id: tool_item_id.clone(),
                delta: ItemDelta::ToolArgs {
                    fragment: r#"{"path":"src"#.into(),
                },
            }),
        ),
        fact(
            &first,
            &session_id,
            &run_id,
            "route-wait-state",
            EventPayload::RunState(RunState::Waiting {
                reason: WaitReason::NetworkUnavailable,
            }),
        ),
    ];
    StoreHandle::append(&first, &mut interrupted)
        .await
        .expect("append interrupted wait");
    first.close().await.expect("close first generation");

    let recovered_store = SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen store");
    let recovered = recover_interrupted_turns(&recovered_store, &device_id)
        .await
        .expect("recover route wait");
    let [RecoveredWork::RouteWait(recovered)] = recovered.as_slice() else {
        panic!("expected exactly one route-wait recovery");
    };
    assert_eq!(recovered.accepted.run_id, run_id);
    assert_eq!(recovered.provider_requests_consumed, 8);
    assert_eq!(recovered.provider_request_ordinal, 11);
    assert_eq!(recovered.checkpoint.message, None);
    assert_eq!(recovered.checkpoint.response_epoch, 7);
    assert_eq!(recovered.checkpoint.structured_events.len(), 7);
    assert_eq!(
        recovered.checkpoint.completed_tools,
        [RouteWaitCompletedToolCheckpoint {
            call_id: "completed-before-restart".into(),
            name: "inspect".into(),
            args: completed_args,
            result: Some(completed_result),
        }]
    );
    assert_eq!(
        recovered.checkpoint.tools,
        [RouteWaitToolCheckpoint {
            item_id: tool_item_id,
            call_id: "route-tool-call".into(),
            name: "inspect".into(),
            args: r#"{"path":"src"#.into(),
        }]
    );
    let events = StoreHandle::read(&recovered_store, &session_id, 0, 128)
        .await
        .expect("read recovered journal");
    assert!(events.iter().any(|event| matches!(
        event.payload.decode_event(),
        Ok(EventPayload::RunState(RunState::Waiting {
            reason: WaitReason::NetworkUnavailable
        }))
    )));
    assert!(!events.iter().any(|event| matches!(
        event.payload.decode_event(),
        Ok(EventPayload::RunFailed { .. } | EventPayload::RunState(RunState::Errored))
    )));
}

#[tokio::test]
async fn turn_recovery_checkpoint_resumes_at_its_journal_high_water() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let session_id = SessionId::new("turn-checkpoint-resume");
    let run_id = RunId::new("turn-checkpoint-run");
    let mut prefix = [
        fact(
            &store,
            &session_id,
            &run_id,
            "turn-checkpoint-user",
            EventPayload::UserMessage {
                text: "hello".into(),
                attachments: Vec::new(),
                mode: haider_protocol::DeliveryMode::Steer,
            },
        ),
        fact(
            &store,
            &session_id,
            &run_id,
            "turn-checkpoint-thinking",
            EventPayload::RunState(RunState::Thinking),
        ),
    ];
    StoreHandle::append(&store, &mut prefix)
        .await
        .expect("append prefix");
    let mut reductions = HashMap::new();
    for envelope in &prefix {
        reduce(&mut reductions, envelope);
    }
    let boundary = prefix.last().expect("prefix boundary");
    put_recovery_checkpoint(
        &store,
        &session_id,
        boundary.seq,
        boundary.event_id.clone(),
        &reductions,
    )
    .await
    .expect("persist checkpoint");
    let mut suffix = [fact(
        &store,
        &session_id,
        &run_id,
        "turn-checkpoint-streaming",
        EventPayload::RunState(RunState::Streaming),
    )];
    StoreHandle::append(&store, &mut suffix)
        .await
        .expect("append suffix");

    let (resumed, cursor) = load_recovery_checkpoint(&store, &session_id)
        .await
        .expect("load checkpoint");
    assert_eq!(cursor, 2, "only the suffix remains to fold");
    let resumed_bytes = rmp_serde::to_vec_named(&DurableTurnRecoveryCheckpointRef {
        shape_version: CHECKPOINT_SHAPE_VERSION,
        reducer_version: CHECKPOINT_REDUCER_VERSION,
        through_seq: cursor,
        reductions: &resumed,
    })
    .expect("encode resumed state");
    let checkpoint = store
        .projection_checkpoint(
            &session_id,
            CHECKPOINT_PROJECTION.to_owned(),
            CHECKPOINT_TIMELINE.to_owned(),
        )
        .await
        .expect("read checkpoint")
        .expect("checkpoint exists");
    assert_eq!(resumed_bytes, checkpoint.payload);

    let recovered =
        recover_interrupted_turns(&store, &DeviceId::new("turn-checkpoint-resume-device"))
            .await
            .expect("fold checkpoint suffix");
    assert!(recovered.is_empty());
    let (resumed, cursor) = load_recovery_checkpoint(&store, &session_id)
        .await
        .expect("load advanced checkpoint");
    assert_eq!(cursor, 3);
    let reduction = resumed.get(&run_id).expect("resumed run reduction");
    assert_eq!(reduction.user_seq, Some(1));
    assert_eq!(
        reduction.state.as_ref().map(|(state, _)| state),
        Some(&RunState::Streaming)
    );
}

#[tokio::test]
async fn corrupt_turn_recovery_checkpoint_falls_back_to_streaming_from_zero() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let session_id = SessionId::new("turn-checkpoint-corrupt");
    let run_id = RunId::new("turn-checkpoint-corrupt-run");
    let mut envelope = [fact(
        &store,
        &session_id,
        &run_id,
        "turn-checkpoint-corrupt-fact",
        EventPayload::RunState(RunState::Thinking),
    )];
    StoreHandle::append(&store, &mut envelope)
        .await
        .expect("append journal fact");
    store
        .put_projection_checkpoint(SessionProjectionCheckpoint {
            session_id: session_id.clone(),
            projection: CHECKPOINT_PROJECTION.to_owned(),
            timeline_key: CHECKPOINT_TIMELINE.to_owned(),
            through_seq: envelope[0].seq,
            boundary_event_id: envelope[0].event_id.clone(),
            payload: b"not a turn reducer checkpoint".to_vec(),
        })
        .await
        .expect("install corrupt checkpoint payload");

    let (reductions, cursor) = load_recovery_checkpoint(&store, &session_id)
        .await
        .expect("corrupt checkpoint is a cache miss");
    assert_eq!(cursor, 0);
    assert!(reductions.is_empty());

    recover_interrupted_turns(&store, &DeviceId::new("turn-checkpoint-corrupt-device"))
        .await
        .expect("full streaming fallback repairs checkpoint");
    let (reductions, cursor) = load_recovery_checkpoint(&store, &session_id)
        .await
        .expect("load repaired checkpoint");
    assert_eq!(cursor, 1);
    assert_eq!(
        reductions
            .get(&run_id)
            .and_then(|reduction| reduction.state.as_ref())
            .map(|(state, _)| state),
        Some(&RunState::Thinking)
    );
}

#[tokio::test]
async fn shared_visitor_receives_each_multi_session_page_once() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let mut expected = HashMap::new();
    for name in ["shared-stream-alpha", "shared-stream-beta"] {
        let session_id = SessionId::new(name);
        let first_run_id = RunId::new(format!("{name}-run-0"));
        let mut envelopes = (0..=PAGE_SIZE)
            .map(|index| {
                let run_id = RunId::new(format!("{name}-run-{index}"));
                fact(
                    &store,
                    &session_id,
                    &run_id,
                    &format!("{name}-{index}"),
                    EventPayload::RunState(RunState::Done),
                )
            })
            .collect::<Vec<_>>();
        let mut post_terminal_hook = fact(
            &store,
            &session_id,
            &first_run_id,
            &format!("{name}-post-terminal-hook"),
            EventPayload::RunState(RunState::Done),
        );
        *post_terminal_hook.payload = haider_protocol::hook::HookEventPayload::HookNotice(
            haider_protocol::hook::HookNotice {
                hook: Some("post-terminal".into()),
                digest: None,
                source: "startup-test".into(),
                reason: "valid asynchronous suffix".into(),
            },
        )
        .to_payload_value()
        .expect("encode hook suffix");
        envelopes.push(post_terminal_hook);
        let selected_envelopes = envelopes.len() - 1;
        StoreHandle::append(&store, &mut envelopes)
            .await
            .expect("append page-crossing recovery journal");
        expected.insert(session_id, selected_envelopes);
    }

    let mut visitor = RecordingVisitor::default();
    let recovery = recover_interrupted_turns_report_with_visitor(
        &store,
        &DeviceId::new("shared-stream-device"),
        &mut visitor,
    )
    .await
    .expect("shared startup scan");
    assert!(recovery.work.is_empty());
    assert_eq!(visitor.counts, expected);
    assert!(
        visitor.pages >= 4,
        "each session must cross a page boundary"
    );
    assert!(visitor.active_session.is_none());
}
