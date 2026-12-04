#![allow(clippy::expect_used)]
use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
use super::quota_wait_choice_tests::{park, resume};
use super::tests::RecordingRebindFactory;
use super::*;
use haider_protocol::session::QuotaWaitChoiceV1;

fn command(
    sid: &SessionId,
    generation: u64,
    owner: Option<QuotaWaitChoiceV1>,
    provider: &str,
    model: &str,
    ceiling: u64,
) -> haider_store::SessionSelectModelCommand {
    haider_store::SessionSelectModelCommand {
        quota_wait: owner,
        command_id: "delayed-choice".into(),
        request_digest: "delayed-choice".into(),
        request_json: "{}".into(),
        session_id: sid.clone(),
        worker_generation: generation,
        provider: provider.into(),
        model: model.into(),
        model_catalog_key: Some("next-catalog".into()),
        expected_pair: None,
        automatic_run: None,
        account_alias: Some("next-served".into()),
        output_budget: Some(
            haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                requested: ceiling,
            }
            .apply(ceiling, ceiling),
        ),
        event_id: EventId::new("delayed-choice"),
        device_id: DeviceId::new("choice-admission"),
    }
}

// These timing tests inject public catalog facts. Keep their opaque coordinates
// explicit so the stored active/next keys have a real admission authority.
fn install_models(hub: &SessionHub, fake_catalog: &str) {
    let profiles = ["fake", "fake-next", "fallback-provider"].into_iter().map(|provider| {
        serde_json::from_value(serde_json::json!({
            "provider": provider, "api_family":"openai_chat_completions",
            "availability":"available", "enabled":true, "trust":"full",
            "inventory":{"state":"static"},
            "models":["initial-model", "PUBLIC_ALIAS", "next-model", "claude-opus-4", "claude-sonnet-4", "small-model", "fallback-model"],
            "default_model":"initial-model",
            "catalog_scope": match provider {
                "fake" => Some(serde_json::json!({"key":fake_catalog})),
                "fake-next" => Some(serde_json::json!({"key":"next-catalog"})),
                _ => None,
            },
            "model_details":(["initial-model", "PUBLIC_ALIAS", "next-model", "claude-opus-4", "claude-sonnet-4", "small-model", "fallback-model"].into_iter().map(|model| serde_json::json!({
                "name":model,"max_output_tokens":if model=="small-model" {2000} else {32768},
                "max_output_tokens_source":"declared","context_window":1048576
            })).collect::<Vec<_>>())
        })).expect("catalog")
    }).collect();
    hub.install_accounts(crate::accounts::AccountsFacade {
        login: None,
        oauth: None,
        snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
        management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
            1,
            Vec::new(),
            profiles,
        ),
        vault_supported: false,
        discovery_disabled: true,
        device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
        sources: Arc::new(std::sync::Mutex::new(Vec::new())),
        vault: None,
    })
    .expect("accounts");
    hub.install_creatable_providers(
        ["fake", "fake-next", "fallback-provider"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
    .expect("providers");
}

#[tokio::test]
async fn quota_choice_admission_survives_every_completion_order_and_restart() {
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            for timing in [
                "before-wait",
                "between-waits",
                "earlier-wait",
                "fallback",
                "unbound",
                "this-wait",
            ] {
                for (provider, model, window, ceiling) in [
                    ("fake-next", "next-model", "weekly", 24000),
                    ("fake", "claude-opus-4", "weekly_opus", 24000),
                    ("fake", "claude-sonnet-4", "weekly_opus", 24000),
                    ("fake", "small-model", "weekly", 2000),
                ] {
                    let root = tempfile::tempdir().expect("profile");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("hub");
                    let fake_catalog = if timing == "this-wait" {
                        "next-catalog"
                    } else {
                        "active-catalog"
                    };
                    install_models(&hub, fake_catalog);
                    let sid = SessionId::new("delayed-choice");
                    let run = RunId::new("rebind-test-run");
                    create_choice_session(&hub, &sid, root.path()).await;
                    start_alias_run(&hub, &sid, store.worker_generation(), mode).await;
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let initial = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    lease
                        .commit_turn_resolved_route(&run, &initial, Some("active-served"))
                        .await
                        .expect("served alias");
                    if matches!(timing, "between-waits" | "earlier-wait") {
                        park(&lease, "initial-model", window, 1).await;
                        if timing == "between-waits" {
                            resume(&lease).await;
                        }
                    }
                    if matches!(timing, "unbound" | "this-wait") {
                        park(&lease, "initial-model", window, 2).await;
                    }
                    // This snapshot is taken before any asynchronous work. The
                    // command carries it unchanged through an actual task await.
                    let owner = if timing == "unbound" {
                        None
                    } else {
                        hub.capture_quota_wait_choice(&sid).await.expect("admit")
                    };
                    assert_eq!(
                        owner.is_some(),
                        matches!(timing, "earlier-wait" | "this-wait")
                    );
                    let pending = command(
                        &sid,
                        store.worker_generation(),
                        owner.clone(),
                        provider,
                        model,
                        ceiling,
                    );
                    let (release, ready) = tokio::sync::oneshot::channel();
                    let delayed_hub = hub.clone();
                    let delayed = tokio::spawn(async move {
                        ready.await.expect("complete asynchronous validation");
                        delayed_hub.select_session_model(pending).await
                    });
                    if timing == "earlier-wait" {
                        resume(&lease).await;
                    }
                    if timing == "fallback" {
                        let metadata = lease
                            .session_metadata()
                            .await
                            .expect("metadata")
                            .expect("typed");
                        let committer = DaemonProviderPairSwitchCommitter {
                            store: lease.clone(),
                            branch_id: None,
                            device_id: DeviceId::new("fallback"),
                            event_ids: Arc::new(EventIdGenerator::new("fallback")),
                            turn_selection: Arc::new(tokio::sync::Mutex::new(metadata)),
                        };
                        haider_core::ProviderPairSwitchCommitter::commit(
                            &committer,
                            &haider_core::ProviderPairSwitch {
                                run_id: run.clone(),
                                switch_ordinal: 0,
                                source_rebind_seq: 0,
                                target_account: "fallback-served".into(),
                                from_provider: "fake".into(),
                                from_model: "initial-model".into(),
                                to_provider: "fallback-provider".into(),
                                to_model: "fallback-model".into(),
                                model_catalog_key: None,
                                output_budget: None,
                                cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                            },
                        )
                        .await
                        .expect("automatic fallback");
                    }
                    if !matches!(timing, "unbound" | "this-wait") {
                        park(&lease, "initial-model", window, 3).await;
                    }
                    release.send(()).expect("release completion");
                    let outcome = delayed.await.expect("task").expect("commit");
                    let haider_store::SessionSelectModelOutcome::Committed { envelope, .. } =
                        outcome
                    else {
                        panic!("new choice");
                    };
                    assert_eq!(
                        envelope.payload.get("quota_wait"),
                        Some(&serde_json::json!(owner)),
                        "admission tag persisted"
                    );
                    drop(lease);
                    let (store, hub) = if restart {
                        hub.shutdown().await.expect("shutdown");
                        store.close().await.expect("close");
                        crate::session_hub::open_retention_test_hub(root.path())
                            .await
                            .expect("restart")
                    } else {
                        (store, hub)
                    };
                    if restart {
                        install_models(&hub, fake_catalog);
                        bind_active_choice(&hub, &sid);
                    }
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let mut metadata = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    budget_recovered_quota_selection(&lease, &run, &mut metadata)
                        .await
                        .expect("restore choice");
                    let expected = if timing == "this-wait" {
                        (
                            provider,
                            model,
                            Some("next-catalog"),
                            "next-served",
                            ceiling.min(4096),
                        )
                    } else if timing == "fallback" {
                        (
                            "fallback-provider",
                            "fallback-model",
                            None,
                            "fallback-served",
                            4096,
                        )
                    } else {
                        (
                            "fake",
                            "PUBLIC_ALIAS",
                            Some("active-catalog"),
                            "active-served",
                            4096,
                        )
                    };
                    assert_eq!(
                        (
                            metadata.provider.as_str(),
                            metadata.model.as_str(),
                            metadata.model_catalog_key.as_deref(),
                            metadata.max_tokens
                        ),
                        (expected.0, expected.1, expected.2, 4096),
                        "{mode:?}/{restart}/{timing}/{provider}/{model}"
                    );
                    if timing != "this-wait" && timing != "fallback" {
                        assert_eq!(
                            metadata.model_coordinate(),
                            "initial-model",
                            "public alias keeps its served model"
                        );
                    }
                    {
                        let selection = (
                            expected.0.into(),
                            expected.3.into(),
                            Some(metadata.model_coordinate().into()),
                            window.into(),
                            false,
                        );
                        let factory = RecordingRebindFactory {
                            alternate: Some(expected.3.into()),
                            ..Default::default()
                        };
                        crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
                            &lease, &run, &selection, &factory,
                        )
                        .await
                        .expect("actual quota admission");
                        let pair = hub
                            .run_output_pair(&sid, &run)
                            .await
                            .expect("pair")
                            .expect("active");
                        let mut actual = lease
                            .session_metadata()
                            .await
                            .expect("metadata")
                            .expect("typed");
                        pair.restore_metadata(&mut actual).expect("durable route");
                        assert_eq!(
                            actual.resolved_route_alias.as_deref(),
                            Some(expected.3),
                            "durable served alias"
                        );
                        assert_eq!(
                            actual.max_tokens, 4096,
                            "durable admission retains the original ceiling"
                        );
                        assert_eq!(
                            hub.quota_dispatch_budget(
                                &actual,
                                actual.resolved_route_alias.as_deref(),
                                pair.budget_ceiling(),
                                0
                            )
                            .await
                            .expect("current dispatch budget"),
                            expected.4,
                            "current model limits still bound dispatch"
                        );
                    }
                    if timing == "before-wait" && provider == "fake-next" {
                        assert_implicit_child(&hub, &store, &lease, &run).await;
                    }
                    let next = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    assert_eq!(
                        (next.provider.as_str(), next.model.as_str(), next.max_tokens),
                        (provider, model, ceiling)
                    );
                    rows += 1;
                    drop(lease);
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                }
            }
        }
    }
    assert_eq!(rows, 144);
    println!("QUOTA-CHOICE-ADMISSION rows={rows}");
}

#[tokio::test]
async fn quota_choice_pending_admission_is_immutable_after_restart_or_a_later_wait() {
    for admitted_while_parked in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let sid = SessionId::new("pending-choice");
        let run = RunId::new("rebind-test-run");
        create_choice_session(&hub, &sid, root.path()).await;
        start_alias_run(&hub, &sid, store.worker_generation(), BoundaryMode::Native).await;
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        if admitted_while_parked {
            park(&lease, "initial-model", "weekly", 1).await;
        }
        let owner = hub
            .capture_quota_wait_choice(&sid)
            .await
            .expect("admission");
        let owner = store
            .admit_session_model_choice(
                "pending-choice".into(),
                "pending-choice".into(),
                "{}".into(),
                sid.clone(),
                store.worker_generation(),
                owner,
            )
            .await
            .expect("persist first admission");
        if admitted_while_parked {
            resume(&lease).await;
        }
        park(&lease, "initial-model", "weekly", 2).await;
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("restart");
        let later = hub
            .capture_quota_wait_choice(&sid)
            .await
            .expect("later wait");
        assert_ne!(owner, later, "a later park has its own identity");
        let restored = store
            .admit_session_model_choice(
                "pending-choice".into(),
                "pending-choice".into(),
                "{}".into(),
                sid.clone(),
                store.worker_generation(),
                later,
            )
            .await
            .expect("retry pending admission");
        assert_eq!(restored, owner, "restart must retain the first admission");
        let mut selected = command(
            &sid,
            store.worker_generation(),
            restored,
            "fake-next",
            "next-model",
            24000,
        );
        selected.command_id = "pending-choice".into();
        selected.request_digest = "pending-choice".into();
        hub.select_session_model(selected)
            .await
            .expect("finish pending choice");
        let mut active = hub
            .session_metadata(&sid)
            .await
            .expect("metadata")
            .expect("typed");
        hub.restore_quota_wait_choice(&sid, &run, &mut active)
            .await
            .expect("restore quota wait");
        assert_eq!(
            (
                active.provider.as_str(),
                active.model_coordinate(),
                active.max_tokens
            ),
            ("fake", "initial-model", 4096),
            "earlier completion cannot belong to the new wait"
        );
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

async fn assert_implicit_child(
    hub: &SessionHub,
    store: &haider_core::SqliteStoreHandle,
    lease: &HubStoreHandle,
    run: &RunId,
) {
    let metadata = lease
        .session_metadata()
        .await
        .expect("metadata")
        .expect("typed");
    assert_eq!(
        metadata.provider, "fake-next",
        "dispatcher starts with next-turn metadata"
    );
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(RecordingRebindFactory {
                provider: Some(Arc::new(haider_provider::FakeProvider::new(vec![
                    haider_provider::FakeStep::Finish {
                        reason: haider_protocol::provider::FinishReason::EndTurn,
                    },
                ]))),
                ..Default::default()
            }),
            tool_factory: Arc::new(BrokerToolFactory),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("manager");
    let dispatcher = TurnToolFactory::create(
        &BrokerToolFactory,
        WorkerToolContext {
            lockdown: None,
            diagnostics: None,
            metadata,
            store: lease.clone(),
            run_id: run.clone(),
            turn_ordinal: 1,
            provider_request_ordinals: haider_provider::ProviderRequestOrdinal::new(0),
            turn_trace: None,
            run_deadline: None,
            branch_id: None,
            device_id: DeviceId::new("delayed-choice-child"),
            event_ids: Arc::new(EventIdGenerator::new("delayed-choice-child")),
            delegation: crate::delegation::DelegationHandle::new(hub.clone()),
            tasks: crate::tasks::TaskFacade::new(hub.clone()),
            agent_id: None,
            session_context_tail: String::new(),
            grant: None,
            mobile_use_active: false,
            cli_scope: None,
            typed_workflow_execution: None,
            loom_provider_fenced: false,
            orchestration_child_tools: Vec::new(),
            web_search: None,
        },
    )
    .await
    .expect("production dispatcher")
    .expect("dispatcher");
    let result = dispatcher
        .execute(
            run,
            &haider_protocol::ids::ItemId::new("delayed-choice-child"),
            "delayed-choice-child",
            "spawn_subagent",
            serde_json::json!({"task":"ownership check","prompt":"finish","background":true}),
            &haider_core::CancelToken::new(),
        )
        .await
        .expect("production child dispatch");
    let haider_core::ToolDispatchResult::Deferred(ticket) = result else {
        panic!("child ticket");
    };
    let record = hub
        .delegation(ticket.manifest.agent)
        .await
        .expect("child row")
        .expect("child");
    let child = store
        .session_metadata(&record.child_session_id)
        .await
        .expect("child metadata")
        .expect("typed");
    assert_eq!(
        (
            child.provider.as_str(),
            child.model.as_str(),
            child.model_coordinate(),
            child.model_catalog_key.as_deref(),
            child.max_tokens
        ),
        (
            "fake",
            "PUBLIC_ALIAS",
            "initial-model",
            Some("active-catalog"),
            4096
        ),
        "implicit child inherits this run, including after delayed selection and restart"
    );
    drop(dispatcher);
    manager.shutdown().await.expect("manager shutdown");
}

pub(crate) async fn create_choice_session(
    hub: &SessionHub,
    sid: &SessionId,
    root: &std::path::Path,
) {
    let root = std::fs::canonicalize(root).expect("canonical workspace");
    hub.create_internal_session(haider_core::SessionCreateCommand {
        resolved_model: Some("initial-model".into()),
        model_catalog_key: Some("active-catalog".into()),
        command_id: "create-choice".into(),
        request_digest: "create-choice".into(),
        request_json: "{}".into(),
        session_id: sid.clone(),
        cwd: root.to_str().expect("workspace").into(),
        provider: "fake".into(),
        model: "PUBLIC_ALIAS".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: "test".into(),
        event_id: EventId::new("create-choice"),
        device_id: DeviceId::new("choice"),
    })
    .await
    .expect("session");
    bind_active_choice(hub, sid);
}

fn bind_active_choice(hub: &SessionHub, sid: &SessionId) {
    let run = RunId::new("rebind-test-run");
    hub.bind_lockdown_turn(
        sid,
        &run,
        "fake",
        crate::auto_hermetic::ProviderLockdownPolicy::Full,
    )
    .expect("frozen policy");
    hub.activate_lockdown_turn(sid, &run)
        .expect("active policy");
}

pub(crate) async fn start_alias_run(
    hub: &SessionHub,
    sid: &SessionId,
    generation: u64,
    mode: BoundaryMode,
) {
    if !matches!(mode, BoundaryMode::Headless) {
        start_ordering_run(hub, sid, generation, mode).await;
        return;
    }
    let spec = serde_json::json!({"provider":"fake", "model":"PUBLIC_ALIAS", "resolved_model":"initial-model", "model_catalog_key":"active-catalog", "max_output_tokens":4096, "permission_overrides":{}, "budget":{}});
    hub.accept_internal_turn(haider_core::TurnAcceptCommand {
        command_id: "accept-choice".into(),
        request_digest: "accept-choice".into(),
        request_json: serde_json::json!({"headless":spec}).to_string(),
        session_id: sid.clone(),
        worker_generation: generation,
        run_id: RunId::new("rebind-test-run"),
        agent_id: None,
        branch_id: None,
        text: "choice ownership".into(),
        attachments: Vec::new(),
        mode: haider_protocol::DeliveryMode::Queue,
        queued_event_id: EventId::new("queued-choice"),
        user_event_id: EventId::new("user-choice"),
        active_event_id: EventId::new("active-choice"),
        device_id: DeviceId::new("choice"),
    })
    .await
    .expect("headless admission");
    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
    append_payloads(
        &lease,
        &DeviceId::new("choice"),
        &RunId::new("rebind-test-run"),
        None,
        &EventIdGenerator::new("thinking-choice"),
        vec![EventPayload::RunState(RunState::Thinking)],
    )
    .await
    .expect("headless start");
}

pub(crate) async fn fallback_pending_choice(lease: &HubStoreHandle, run: &RunId) {
    let metadata = lease
        .session_metadata()
        .await
        .expect("metadata")
        .expect("typed");
    let committer = DaemonProviderPairSwitchCommitter {
        store: lease.clone(),
        branch_id: None,
        device_id: DeviceId::new("pending-fallback"),
        event_ids: Arc::new(EventIdGenerator::new("pending-fallback")),
        turn_selection: Arc::new(tokio::sync::Mutex::new(metadata)),
    };
    haider_core::ProviderPairSwitchCommitter::commit(
        &committer,
        &haider_core::ProviderPairSwitch {
            run_id: run.clone(),
            switch_ordinal: 0,
            source_rebind_seq: 0,
            target_account: "fallback-served".into(),
            from_provider: "fake".into(),
            from_model: "initial-model".into(),
            to_provider: "fallback-provider".into(),
            to_model: "initial-model".into(),
            model_catalog_key: None,
            output_budget: None,
            cause: haider_core::ProviderPairSwitchCause::FallbackChain,
        },
    )
    .await
    .expect("fallback while pending");
}

pub(crate) async fn recover_pending_choice_budget(
    lease: &HubStoreHandle,
    run: &RunId,
    metadata: &mut haider_protocol::session::SessionMetadataV1,
) {
    budget_recovered_quota_selection(lease, run, metadata)
        .await
        .expect("recover pending choice budget");
}

pub(crate) async fn park_newer_pending_run(
    hub: &SessionHub,
    sid: &SessionId,
    generation: u64,
) -> RunId {
    let run = RunId::new("newer-pending-run");
    hub.accept_internal_turn(haider_core::TurnAcceptCommand {
        command_id: "accept-newer-pending".into(),
        request_digest: "accept-newer-pending".into(),
        request_json: "{}".into(),
        session_id: sid.clone(),
        worker_generation: generation,
        run_id: run.clone(),
        agent_id: None,
        branch_id: None,
        text: "newer task".into(),
        attachments: Vec::new(),
        mode: haider_protocol::DeliveryMode::Queue,
        queued_event_id: EventId::new("queued-newer-pending"),
        user_event_id: EventId::new("user-newer-pending"),
        active_event_id: EventId::new("active-newer-pending"),
        device_id: DeviceId::new("pending-choice"),
    })
    .await
    .expect("newer run");
    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
    let parked = haider_protocol::state::RunParkedV1 {
        until_ms: Some(0),
        window: "weekly".into(),
        provider: "fake".into(),
        account: "active-account".into(),
        model: Some("initial-model".into()),
        source: haider_protocol::state::LimitResetSource::BodyTyped,
        credit_offer: false,
    };
    append_payloads(
        &lease,
        &DeviceId::new("pending-choice"),
        &run,
        None,
        &EventIdGenerator::new("newer-pending"),
        vec![
            EventPayload::RunState(RunState::Thinking),
            EventPayload::RunParked(parked.clone()),
            EventPayload::RunState(RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit {
                    until_ms: parked.until_ms,
                    window: parked.window,
                    provider: parked.provider,
                    account: parked.account,
                    source: parked.source,
                    credit_offer: false,
                },
            }),
        ],
    )
    .await
    .expect("newer run quota wait");
    run
}

#[tokio::test]
async fn quota_choice_admission_does_not_bind_an_older_runs_wait() {
    let root = tempfile::tempdir().expect("profile");
    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
        .await
        .expect("hub");
    let sid = SessionId::new("active-choice");
    create_choice_session(&hub, &sid, root.path()).await;
    start_alias_run(&hub, &sid, store.worker_generation(), BoundaryMode::Native).await;
    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
    park(&lease, "initial-model", "weekly", 1).await;
    let original = hub
        .capture_quota_wait_choice(&sid)
        .await
        .expect("parked admission");
    assert!(original.is_some());
    let newer = RunId::new("newer-thinking-run");
    let events = EventIdGenerator::new("newer-run");
    hub.accept_internal_turn(haider_core::TurnAcceptCommand {
        command_id: "accept-newer".into(),
        request_digest: "accept-newer".into(),
        request_json: "{}".into(),
        session_id: sid.clone(),
        worker_generation: store.worker_generation(),
        run_id: newer.clone(),
        agent_id: None,
        branch_id: None,
        text: "newer active run".into(),
        attachments: Vec::new(),
        mode: haider_protocol::DeliveryMode::Queue,
        queued_event_id: EventId::new("queued-newer"),
        user_event_id: EventId::new("user-newer"),
        active_event_id: EventId::new("active-newer"),
        device_id: DeviceId::new("choice"),
    })
    .await
    .expect("accept newer run");
    append_payloads(
        &lease,
        &DeviceId::new("choice"),
        &newer,
        None,
        &events,
        vec![EventPayload::RunState(RunState::Thinking)],
    )
    .await
    .expect("newer active run");
    assert!(
        hub.capture_quota_wait_choice(&sid)
            .await
            .expect("thinking admission")
            .is_none()
    );
    append_payloads(
        &lease,
        &DeviceId::new("choice"),
        &newer,
        None,
        &events,
        vec![EventPayload::RunState(RunState::Done)],
    )
    .await
    .expect("newer run ended");
    assert_eq!(
        hub.capture_quota_wait_choice(&sid)
            .await
            .expect("older wait active again"),
        original
    );
    drop(lease);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn quota_choice_delayed_completion_cannot_replace_a_newer_explicit_provider_switch() {
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            for timing in [
                "before-switch",
                "after-switch",
                "new-wait",
                "unbound-after-switch",
            ] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                install_models(&hub, "active-catalog");
                let sid = SessionId::new("delayed-explicit-switch");
                let run = RunId::new("rebind-test-run");
                create_choice_session(&hub, &sid, root.path()).await;
                start_alias_run(&hub, &sid, store.worker_generation(), mode).await;
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                park(&lease, "initial-model", "weekly", 1).await;
                let before = hub
                    .capture_quota_wait_choice(&sid)
                    .await
                    .expect("admit for first wait");
                assert!(before.is_some());
                // This real asynchronous route change finishes while the
                // earlier model choice is still awaiting its completion.
                super::automatic_switch_rebind_tests::ordering_rebind(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    1,
                    "fallback-provider",
                    "endpoint",
                )
                .await;
                let switched = hub
                    .run_output_pair(&sid, &run)
                    .await
                    .expect("switched pair")
                    .expect("active");
                assert_eq!(switched.provider, "fallback-provider");
                let switched_budget = switched.max_tokens;
                if timing == "new-wait" {
                    resume(&lease).await;
                    let parked = haider_protocol::state::RunParkedV1 {
                        until_ms: Some(0),
                        window: "weekly".into(),
                        provider: "fallback-provider".into(),
                        account: "explicit-route".into(),
                        model: Some("initial-model".into()),
                        source: haider_protocol::state::LimitResetSource::BodyTyped,
                        credit_offer: false,
                    };
                    append_payloads(
                        &lease,
                        &DeviceId::new("choice"),
                        &run,
                        None,
                        &EventIdGenerator::new("park-after-switch"),
                        vec![
                            EventPayload::RunParked(parked.clone()),
                            EventPayload::RunState(RunState::Waiting {
                                reason: haider_protocol::state::WaitReason::UsageLimit {
                                    until_ms: parked.until_ms,
                                    window: parked.window,
                                    provider: parked.provider,
                                    account: parked.account,
                                    source: parked.source,
                                    credit_offer: false,
                                },
                            }),
                        ],
                    )
                    .await
                    .expect("new wait after explicit switch");
                }
                let owner = if timing == "before-switch" {
                    before
                } else if timing == "unbound-after-switch" {
                    None
                } else {
                    hub.capture_quota_wait_choice(&sid)
                        .await
                        .expect("admission after switch")
                };
                assert_eq!(
                    owner.is_some(),
                    timing != "unbound-after-switch",
                    "newly bound choices remain eligible after a switch"
                );
                hub.select_session_model(command(
                    &sid,
                    store.worker_generation(),
                    owner,
                    "fake-next",
                    "next-model",
                    24000,
                ))
                .await
                .expect("complete delayed choice");
                drop(lease);
                let (store, hub) = if restart {
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("restart");
                    install_models(&hub, "active-catalog");
                    (store, hub)
                } else {
                    (store, hub)
                };
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let mut active = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                budget_recovered_quota_selection(&lease, &run, &mut active)
                    .await
                    .expect("restore current wait");
                let expected = if matches!(timing, "new-wait" | "after-switch") {
                    ("fake-next", "next-model")
                } else {
                    ("fallback-provider", "initial-model")
                };
                assert_eq!(
                    (
                        active.provider.as_str(),
                        active.model_coordinate(),
                        active.max_tokens
                    ),
                    (expected.0, expected.1, switched_budget),
                    "{mode:?}/{restart}/{timing}: choice must respect the admitted provider-switch generation"
                );
                let next = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                assert_eq!(
                    (next.provider.as_str(), next.model.as_str(), next.max_tokens),
                    ("fake-next", "next-model", 24000)
                );
                rows += 1;
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
    assert_eq!(rows, 24);
    println!("QUOTA-EXPLICIT-SWITCH rows={rows}");
}

pub(crate) async fn astra_check_quota_budget(
    lease: &HubStoreHandle,
    run: &RunId,
    metadata: &mut haider_protocol::session::SessionMetadataV1,
) -> Result<(u64, u64), HaiderError> {
    let admitted = budget_recovered_quota_selection(lease, run, metadata).await?;
    let actual_alias = metadata.account_alias.clone().or_else(|| {
        let view = lease.hub().accounts().ok().flatten()?.management.read()?;
        view.providers.iter().find(|provider| {
            provider.provider == metadata.provider && provider.catalog_is_account_scoped()
        })?;
        view.descriptors
            .iter()
            .find(|row| row.provider == metadata.provider && row.active)
            .map(|row| row.alias.as_str().to_owned())
    });
    metadata.max_tokens = lease
        .hub()
        .quota_dispatch_budget(metadata, actual_alias.as_deref(), admitted.1, 0)
        .await?;
    Ok(admitted)
}

pub(crate) async fn astra_park_owned(
    lease: &HubStoreHandle,
    provider: &str,
    model: &str,
    account: &str,
) {
    use haider_protocol::state::{LimitResetSource, RunParkedV1, WaitReason};
    let parked = RunParkedV1 {
        until_ms: Some(0),
        window: "weekly".into(),
        provider: provider.into(),
        account: account.into(),
        model: Some(model.into()),
        source: LimitResetSource::BodyTyped,
        credit_offer: false,
    };
    append_payloads(
        lease,
        &DeviceId::new("astra-catalog-quota"),
        &RunId::new("rebind-test-run"),
        None,
        &EventIdGenerator::new("astra-owned-park"),
        vec![
            EventPayload::RunParked(parked.clone()),
            EventPayload::RunState(RunState::Waiting {
                reason: WaitReason::UsageLimit {
                    until_ms: parked.until_ms,
                    window: parked.window,
                    provider: parked.provider,
                    account: parked.account,
                    source: parked.source,
                    credit_offer: false,
                },
            }),
        ],
    )
    .await
    .expect("owned quota wait");
}

pub(crate) async fn astra_start_owned(
    hub: &SessionHub,
    sid: &SessionId,
    generation: u64,
    mode: BoundaryMode,
) {
    if matches!(mode, BoundaryMode::Headless) {
        let metadata = hub
            .session_metadata(sid)
            .await
            .expect("headless metadata")
            .expect("typed");
        let run = RunId::new("rebind-test-run");
        let spec = serde_json::json!({
            "provider": metadata.provider, "model": metadata.model,
            "max_output_tokens": 4096, "effort": "high", "fast": true,
            "permission_overrides": {}, "budget": {}
        });
        hub.accept_internal_turn(haider_core::TurnAcceptCommand {
            command_id: format!("accept-{sid}"),
            request_digest: format!("accept-{sid}"),
            request_json: serde_json::json!({"headless":spec}).to_string(),
            session_id: sid.clone(),
            worker_generation: generation,
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: "catalog-owned headless turn".into(),
            attachments: Vec::new(),
            mode: haider_protocol::DeliveryMode::Queue,
            queued_event_id: EventId::new(format!("queued-{sid}")),
            user_event_id: EventId::new(format!("user-{sid}")),
            active_event_id: EventId::new(format!("active-{sid}")),
            device_id: DeviceId::new("catalog-owned-headless"),
        })
        .await
        .expect("headless admission with matching route");
        let lease = hub
            .acquire_worker_lease(sid.clone())
            .await
            .expect("headless lease");
        append_payloads(
            &lease,
            &DeviceId::new("catalog-owned-headless"),
            &run,
            None,
            &EventIdGenerator::new("catalog-headless-start"),
            vec![EventPayload::RunState(RunState::Thinking)],
        )
        .await
        .expect("headless start");
    } else {
        start_ordering_run(hub, sid, generation, mode).await;
    }
    let metadata = hub
        .session_metadata(sid)
        .await
        .expect("metadata")
        .expect("typed");
    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
    let run = RunId::new("rebind-test-run");
    let pin = haider_protocol::session::RunOutputPairPinnedV1 {
        resolved_model: metadata.resolved_model.clone(),
        model_catalog_key: metadata.model_catalog_key.clone(),
        provider: metadata.provider.clone(),
        model: metadata.model.clone(),
        max_tokens: metadata.max_tokens,
        source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
            metadata.max_tokens_source,
            metadata.max_tokens,
        ),
        provider_route: haider_protocol::session::RunOutputProviderRouteV1::capture(&metadata),
        route_snapshot: Some(haider_protocol::session::RunOutputRouteSnapshotV1::capture(
            &metadata,
        )),
    };
    append_payloads(
        &lease,
        &DeviceId::new("astra-owned-start"),
        &run,
        None,
        &EventIdGenerator::new("astra-owned-pin"),
        vec![pin.to_event(&run).expect("pin")],
    )
    .await
    .expect("native pin preserves actual source");
}

pub(crate) async fn astra_check_quota_resume(
    lease: &HubStoreHandle,
    run: &RunId,
    initial: &SessionMetadataV1,
    recovered: &mut SessionMetadataV1,
    restart: bool,
) -> Result<(u64, u64), HaiderError> {
    use haider_core::ProviderRebindResolver as _;
    let factory = Arc::new(RecordingRebindFactory {
        alternate: Some("b".into()),
        ..Default::default()
    });
    if restart {
        let selection = (
            initial.provider.clone(),
            "b".into(),
            Some(initial.model.clone()),
            "weekly".into(),
            false,
        );
        let resumed = crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
            lease,
            run,
            &selection,
            factory.as_ref(),
        )
        .await?;
        assert!(resumed, "resume accepted");
    } else {
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            factory.clone(),
            initial.clone(),
            WebCapabilityDegrade::default(),
        );
        let _ = resolver
            .parked_selection_changed(
                &initial.model,
                Some(&haider_protocol::ids::CredentialAlias::new("b")),
                "weekly",
            )
            .await?;
        resolver.revalidate_resume().await?;
        let target = resolver
            .refresh(&initial.model, "{}")
            .await?
            .expect("live dispatch target");
        assert_eq!(target.model.as_deref(), Some("account-owned-model"));
        let pair = lease
            .hub()
            .run_output_pair(lease.session_id(), run)
            .await?
            .expect("live pair");
        assert_eq!(
            target.max_tokens, pair.max_tokens,
            "route carries the original ceiling"
        );
    }
    let pair = lease
        .hub()
        .run_output_pair(lease.session_id(), run)
        .await?
        .expect("adopted pair");
    assert!(pair.quota_budget_owned, "durable quota ownership");
    pair.restore_metadata(recovered)?;
    assert_eq!(recovered.model, "account-owned-model");
    assert_eq!(recovered.resolved_route_alias.as_deref(), Some("b"));
    let budget = quota_pair_dispatch(lease, initial).await?;
    recovered.max_tokens = budget;
    Ok((pair.latest_rebind_seq, budget))
}

#[tokio::test]
async fn quota_choice_retired_catalog_refuses_before_durable_adoption() {
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        install_models(&hub, "active-catalog");
        let sid = SessionId::new("retired-quota-catalog");
        let run = RunId::new("rebind-test-run");
        create_choice_session(&hub, &sid, root.path()).await;
        start_alias_run(&hub, &sid, store.worker_generation(), BoundaryMode::Native).await;
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        park(&lease, "initial-model", "weekly", 1).await;
        let owner = hub.capture_quota_wait_choice(&sid).await.expect("owner");
        let mut choice = command(
            &sid,
            store.worker_generation(),
            owner,
            "fake-next",
            "next-model",
            24000,
        );
        choice.model_catalog_key = Some("retired-catalog".into());
        hub.select_session_model(choice)
            .await
            .expect("durable admitted choice");
        drop(lease);
        let (store, hub) = if restart {
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("reopen");
            install_models(&hub, "active-catalog");
            (store, hub)
        } else {
            (store, hub)
        };
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        let mut metadata = lease
            .session_metadata()
            .await
            .expect("read")
            .expect("metadata");
        let error = budget_recovered_quota_selection(&lease, &run, &mut metadata)
            .await
            .expect_err("retired catalog must refuse");
        assert!(
            error.message.contains("account catalog changed"),
            "{error:?}"
        );
        let pair = hub
            .run_output_pair(&sid, &run)
            .await
            .expect("read pair")
            .expect("pair");
        assert_eq!(pair.provider, "fake");
        assert_eq!(pair.model_catalog_key.as_deref(), Some("active-catalog"));
        assert!(!pair.quota_budget_owned);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

pub(crate) async fn astra_r13_resume_paused(
    lease: HubStoreHandle,
    initial: SessionMetadataV1,
    restart: bool,
    resolving: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
) -> Result<u64, HaiderError> {
    use haider_core::ProviderRebindResolver as _;
    let run = RunId::new("rebind-test-run");
    let factory = Arc::new(RecordingRebindFactory {
        alternate: Some("b".into()),
        resolving: Some(resolving),
        release: Some(release),
        ..Default::default()
    });
    if restart {
        let selection = (
            initial.provider.clone(),
            "b".into(),
            Some(initial.model.clone()),
            "weekly".into(),
            false,
        );
        let resumed = crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
            &lease,
            &run,
            &selection,
            factory.as_ref(),
        )
        .await?;
        assert!(resumed);
    } else {
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            factory,
            initial.clone(),
            WebCapabilityDegrade::default(),
        );
        let _ = resolver
            .parked_selection_changed(
                &initial.model,
                Some(&haider_protocol::ids::CredentialAlias::new("b")),
                "weekly",
            )
            .await?;
        resolver.revalidate_resume().await?;
        let target = resolver
            .refresh(&initial.model, "{}")
            .await?
            .expect("dispatch target");
        let pair = lease
            .hub()
            .run_output_pair(lease.session_id(), &run)
            .await?
            .expect("pair");
        assert_eq!(target.max_tokens, pair.max_tokens);
    }
    let pair = lease
        .hub()
        .run_output_pair(lease.session_id(), &run)
        .await?
        .expect("pair");
    assert!(pair.quota_budget_owned);
    quota_pair_dispatch(&lease, &initial).await
}

pub(crate) async fn quota_catalog_resolver(
    lease: HubStoreHandle,
    initial: SessionMetadataV1,
    pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    alternate: bool,
) -> DaemonProviderRebindResolver {
    use haider_core::ProviderRebindResolver as _;
    let (resolving, release) = pause.map_or((None, None), |(a, b)| (Some(a), Some(b)));
    let resolver = DaemonProviderRebindResolver::new(
        lease,
        RunId::new("rebind-test-run"),
        Arc::new(RecordingRebindFactory {
            alternate: Some("b".into()),
            resolving,
            release,
            ..Default::default()
        }),
        initial.clone(),
        WebCapabilityDegrade::default(),
    );
    resolver
        .parked_selection_changed(
            &initial.model,
            Some(&haider_protocol::ids::CredentialAlias::new("b")),
            "weekly",
        )
        .await
        .expect("quota choice");
    if alternate {
        *resolver.parked_limit.lock().expect("parked limit") = Some(ParkedUsageAccount {
            account: haider_protocol::ids::CredentialAlias::new("a"),
            limit: haider_provider::UsageLimitInfo {
                window: "weekly".into(),
                resets_at_ms: None,
                source: haider_protocol::state::LimitResetSource::Unknown,
                credit_offer: false,
            },
            health_at_park: None,
        });
        resolver
            .parked_alternate_pending
            .store(true, Ordering::Release);
    }
    resolver
}

/// Exercise the same request-building budget seam as core, independently of
/// whether a cached resolver, a second resolver or a restarted worker owns it.
pub(crate) async fn quota_pair_dispatch(
    lease: &HubStoreHandle,
    initial: &SessionMetadataV1,
) -> Result<u64, HaiderError> {
    use haider_core::ProviderRebindResolver as _;
    let run = RunId::new("rebind-test-run");
    let pair = lease
        .hub()
        .run_output_pair(lease.session_id(), &run)
        .await?
        .expect("active pair");
    assert_eq!(
        pair.max_tokens,
        pair.budget_ceiling(),
        "durable admission stores only the original ceiling"
    );
    let mut metadata = initial.clone();
    pair.restore_metadata(&mut metadata)?;
    let alias = metadata
        .resolved_route_alias
        .clone()
        .or_else(|| metadata.account_alias.clone());
    let resolver = DaemonProviderRebindResolver::new(
        lease.clone(),
        run,
        Arc::new(RecordingRebindFactory::default()),
        metadata,
        WebCapabilityDegrade::default(),
    );
    resolver
        .dispatch_budget(
            &pair.provider,
            pair.model_coordinate(),
            alias
                .as_deref()
                .map(haider_protocol::ids::CredentialAlias::new)
                .as_ref(),
            pair.max_tokens,
            0,
        )
        .await
}

/// Old records carried a final clamp but no original ceiling. Replay must use
/// the preceding admission, even when the old clamp is smaller than current facts.
pub(crate) async fn append_legacy_quota_clamp(lease: &HubStoreHandle, initial: &SessionMetadataV1) {
    let run = RunId::new("rebind-test-run");
    let pair = lease
        .hub()
        .run_output_pair(lease.session_id(), &run)
        .await
        .expect("read")
        .expect("pair");
    let mut metadata = initial.clone();
    pair.restore_metadata(&mut metadata).expect("route");
    let mut data = serde_json::to_value(
        haider_protocol::session::RunOutputRouteSnapshotV1::capture(&metadata),
    )
    .expect("snapshot");
    data["provider"] = serde_json::json!(&pair.provider);
    data["model"] = serde_json::json!(&pair.model);
    data["quota_selection"] = serde_json::json!({
        "max_tokens":1,"source":{"kind":"derived"},"source_rebind_seq":pair.latest_rebind_seq,
        "resolved_model":&pair.resolved_model,"model_catalog_key":&pair.model_catalog_key
    });
    append_payloads(
        lease,
        &DeviceId::new("legacy-quota-clamp"),
        &run,
        None,
        &EventIdGenerator::new("legacy-quota-clamp"),
        vec![EventPayload::Item(ItemEvent::Completed {
            item_id: haider_protocol::ids::ItemId::new("legacy-quota-clamp"),
            item: TurnItem::Extension {
                kind: haider_protocol::session::RunOutputRouteSnapshotV1::RESOLVED_KIND.into(),
                data,
            },
        })],
    )
    .await
    .expect("legacy record");
    let replay = lease
        .hub()
        .run_output_pair(lease.session_id(), &run)
        .await
        .expect("read")
        .expect("replay");
    assert_eq!(
        replay.budget_ceiling(),
        pair.budget_ceiling(),
        "a legacy saved clamp is not the original ceiling"
    );
    assert_eq!(
        replay.source, pair.source,
        "legacy replay retains original budget intent"
    );
}

#[tokio::test]
async fn dispatch_reuses_checkpoint_state_but_reads_current_run_and_catalog_facts() {
    use haider_core::ProviderRebindResolver as _;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            install_models(&hub, "active-catalog");
            let sid = SessionId::new("owned-selection-reader");
            let run = RunId::new("rebind-test-run");
            create_choice_session(&hub, &sid, root.path()).await;
            start_alias_run(&hub, &sid, store.worker_generation(), mode).await;
            let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
            let initial = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            let resolver = DaemonProviderRebindResolver::new(
                lease.clone(),
                run.clone(),
                Arc::new(RecordingRebindFactory::default()),
                initial.clone(),
                WebCapabilityDegrade::default(),
            );
            resolver
                .refresh("initial-model", "{}")
                .await
                .expect("initial boundary");
            let checkpoint_io = hub.selection_checkpoint_io_counts();
            for ordinal in 0..2 {
                append_payloads(
                    &lease,
                    &DeviceId::new("owned-reader"),
                    &run,
                    None,
                    &EventIdGenerator::new(format!("owned-reader-{ordinal}")),
                    vec![EventPayload::RunState(RunState::Thinking)],
                )
                .await
                .expect("ordinary turn suffix");
                assert_eq!(
                    resolver
                        .dispatch_budget("fake", "initial-model", None, 4096, 0)
                        .await
                        .expect("ordinary dispatch"),
                    4096
                );
                assert_eq!(
                    hub.selection_checkpoint_io_counts(),
                    checkpoint_io,
                    "ordinary dispatch must reuse validated checkpoint state"
                );
            }
            for batch in 0..2 {
                append_payloads(
                    &lease,
                    &DeviceId::new("owned-reader"),
                    &run,
                    None,
                    &EventIdGenerator::new(format!("owned-checkpoint-{batch}")),
                    vec![EventPayload::RunState(RunState::Thinking); 150],
                )
                .await
                .expect("long turn suffix");
            }
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "initial-model", None, 4096, 0)
                    .await
                    .expect("long turn dispatch"),
                4096
            );
            let after_checkpoint = hub.selection_checkpoint_io_counts();
            assert_eq!(
                after_checkpoint,
                (checkpoint_io.0, checkpoint_io.1 + 1),
                "long turns must retain a bounded recovery suffix"
            );
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "initial-model", None, 4096, 0)
                    .await
                    .expect("warm long turn dispatch"),
                4096
            );
            assert_eq!(
                hub.selection_checkpoint_io_counts(),
                after_checkpoint,
                "a warm read must not rewrite the periodic checkpoint"
            );
            // This resolver has seen an ordinary route. Another owner now
            // adopts quota; the new journal suffix must replace that state.
            super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
            let mut adopted = initial.clone();
            adopted.model = "small-model".into();
            adopted.resolved_model = None;
            lease
                .commit_quota_resolved_route(&run, &adopted, None, 0, 4096)
                .await
                .expect("external quota adoption");
            let before = hub.selection_checkpoint_io_counts();
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "small-model", None, 4096, 0)
                    .await
                    .expect("fresh quota dispatch"),
                2000,
                "external quota adoption must be visible to cached dispatch"
            );
            assert_eq!(
                hub.selection_checkpoint_io_counts(),
                before,
                "quota dispatch must not save or reload a selection checkpoint"
            );
            let (store, hub, lease, resolver) = if restart {
                drop(resolver);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("reopen");
                install_models(&hub, "active-catalog");
                let lease = hub
                    .acquire_worker_lease(sid.clone())
                    .await
                    .expect("reopened lease");
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    initial.clone(),
                    WebCapabilityDegrade::default(),
                );
                resolver
                    .refresh("small-model", "{}")
                    .await
                    .expect("reopened boundary");
                assert_eq!(
                    hub.selection_checkpoint_io_counts().1,
                    0,
                    "restart must reuse the recent durable checkpoint"
                );
                (store, hub, lease, resolver)
            } else {
                (store, hub, lease, resolver)
            };
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "small-model", None, 4096, 0)
                    .await
                    .expect("retained quota dispatch"),
                2000
            );
            let before = hub.selection_checkpoint_io_counts();
            let management = hub
                .accounts()
                .expect("accounts slot")
                .expect("installed accounts")
                .management;
            let mut catalog_change = RecordingRebindFactory::default()
                .resolve_for_turn(&adopted)
                .await
                .expect("synthetic catalog coordinate");
            catalog_change.model_catalog_key = Some("retired-catalog".into());
            management.scope_declared_catalog(&catalog_change);
            let error = resolver
                .dispatch_budget("fake", "small-model", None, 4096, 0)
                .await
                .expect_err("current catalog must refuse");
            assert!(error.message.contains("catalog changed"), "{error:?}");
            catalog_change.model_catalog_key = Some("active-catalog".into());
            management.scope_declared_catalog(&catalog_change);
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "small-model", None, 4096, 0)
                    .await
                    .expect("restored catalog"),
                2000
            );
            assert_eq!(
                hub.selection_checkpoint_io_counts(),
                before,
                "current catalog facts must not require selection checkpoint I/O"
            );
            println!(
                "OWNED-READER mode={mode:?} restart={restart} ordinary=4096 adoption=2000 catalog=refused/restored checkpoint_io=unchanged"
            );
            drop(resolver);
            drop(lease);
            hub.shutdown().await.expect("shutdown final");
            store.close().await.expect("close final");
        }
    }
}

#[tokio::test]
async fn turn_setup_selection_state_reaches_the_first_request_with_fresh_facts() {
    use haider_core::ProviderRebindResolver as _;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            for adopt_before_refresh in [false, true] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                install_models(&hub, "active-catalog");
                let sid = SessionId::new("setup-selection-reader");
                let run = RunId::new("rebind-test-run");
                create_choice_session(&hub, &sid, root.path()).await;
                start_alias_run(&hub, &sid, store.worker_generation(), mode).await;
                let (store, hub) = if restart {
                    hub.shutdown().await.expect("shutdown before restart");
                    store.close().await.expect("close before restart");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("reopen");
                    install_models(&hub, "active-catalog");
                    (store, hub)
                } else {
                    (store, hub)
                };
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let initial = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                let (pair, reader) = hub
                    .open_run_output_pair_reader(&sid, &run)
                    .await
                    .expect("setup selection read");
                assert!(!pair.expect("setup pair").quota_budget_owned);
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    initial.clone(),
                    WebCapabilityDegrade::default(),
                )
                .with_run_pair_reader(reader)
                .expect("reader belongs to this run");
                if !restart && !adopt_before_refresh && matches!(mode, BoundaryMode::Native) {
                    let before = hub.selection_checkpoint_io_counts();
                    for (wrong_session, wrong_run) in [
                        (SessionId::new("another-session"), run.clone()),
                        (sid.clone(), RunId::new("another-run")),
                    ] {
                        let error = DaemonProviderRebindResolver::new(
                            lease.clone(),
                            run.clone(),
                            Arc::new(RecordingRebindFactory::default()),
                            initial.clone(),
                            WebCapabilityDegrade::default(),
                        )
                        .with_run_pair_reader(crate::session_hub::RunOutputPairReader::new(
                            wrong_session,
                            wrong_run,
                        ))
                        .expect_err("a different owner must be refused");
                        assert_eq!(error.code, ErrorCode::Internal);
                        assert!(error.message.contains("different session or run"));
                    }
                    assert_eq!(hub.selection_checkpoint_io_counts(), before);
                }
                append_payloads(
                    &lease,
                    &DeviceId::new("setup-reader"),
                    &run,
                    None,
                    &EventIdGenerator::new("setup-reader"),
                    vec![EventPayload::RunState(RunState::Thinking)],
                )
                .await
                .expect("suffix after setup");
                if adopt_before_refresh {
                    super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1)
                        .await;
                    let mut adopted = initial.clone();
                    adopted.model = "small-model".into();
                    adopted.resolved_model = None;
                    lease
                        .commit_quota_resolved_route(&run, &adopted, None, 0, 4096)
                        .await
                        .expect("quota adoption after setup");
                }
                let before = hub.selection_checkpoint_io_counts();
                resolver
                    .refresh("initial-model", "{}")
                    .await
                    .expect("first request boundary");
                let model = if adopt_before_refresh {
                    "small-model"
                } else {
                    "initial-model"
                };
                let expected = if adopt_before_refresh { 2000 } else { 4096 };
                assert_eq!(
                    resolver
                        .dispatch_budget("fake", model, None, 4096, 0)
                        .await
                        .expect("first dispatch budget"),
                    expected,
                    "first dispatch must observe quota adoption after the setup snapshot"
                );
                assert_eq!(
                    hub.selection_checkpoint_io_counts(),
                    before,
                    "turn setup state must survive the first request without a checkpoint reload"
                );
                println!(
                    "SETUP-READER mode={mode:?} restart={restart} adoption={adopt_before_refresh} budget={expected} checkpoint_io=unchanged"
                );
                drop(resolver);
                drop(lease);
                hub.shutdown().await.expect("shutdown final");
                store.close().await.expect("close final");
            }
        }
    }
}

#[tokio::test]
async fn dispatch_estimates_input_only_for_the_current_quota_route() {
    use haider_core::ProviderRebindResolver as _;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            install_models(&hub, "active-catalog");
            let sid = SessionId::new("lazy-dispatch-input");
            let run = RunId::new("rebind-test-run");
            create_choice_session(&hub, &sid, root.path()).await;
            start_alias_run(&hub, &sid, store.worker_generation(), mode).await;
            let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
            let initial = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            let resolver = DaemonProviderRebindResolver::new(
                lease.clone(),
                run.clone(),
                Arc::new(RecordingRebindFactory::default()),
                initial.clone(),
                WebCapabilityDegrade::default(),
            );
            let estimates = AtomicU64::new(0);
            let estimate = || {
                estimates.fetch_add(1, Ordering::SeqCst);
                1_048_000
            };
            assert_eq!(
                resolver
                    .dispatch_budget_for_request("fake", "initial-model", None, 4096, &estimate)
                    .await
                    .expect("ordinary dispatch"),
                4096
            );
            assert_eq!(
                estimates.load(Ordering::SeqCst),
                0,
                "ordinary dispatch must not serialize unused input"
            );
            assert!(!resolver.dispatch_budget_owned());
            super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
            lease
                .commit_quota_resolved_route(&run, &initial, None, 0, 4096)
                .await
                .expect("durable quota adoption");
            let (store, hub, lease, resolver) = if restart {
                drop(resolver);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("restart");
                install_models(&hub, "active-catalog");
                let lease = hub
                    .acquire_worker_lease(sid.clone())
                    .await
                    .expect("reopened lease");
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    initial.clone(),
                    WebCapabilityDegrade::default(),
                );
                (store, hub, lease, resolver)
            } else {
                (store, hub, lease, resolver)
            };
            assert!(
                !resolver.dispatch_budget_owned(),
                "the local flag is still false"
            );
            assert_eq!(
                resolver
                    .dispatch_budget_for_request("fake", "initial-model", None, 4096, &estimate)
                    .await
                    .expect("quota dispatch"),
                575,
                "current quota route must reserve the assembled input plus one token"
            );
            assert_eq!(
                estimates.load(Ordering::SeqCst),
                1,
                "quota dispatch must estimate exactly once"
            );
            assert_eq!(
                resolver
                    .dispatch_budget("fake", "initial-model", None, 4096, 1_048_000)
                    .await
                    .expect("numeric compatibility"),
                575
            );
            let error = resolver
                .dispatch_budget_for_request("fake", "wrong-model", None, 4096, &estimate)
                .await
                .expect_err("mismatched route");
            assert_eq!(error.code, ErrorCode::RunNotActive);
            assert_eq!(estimates.load(Ordering::SeqCst), 1);
            let management = hub
                .accounts()
                .expect("accounts slot")
                .expect("installed accounts")
                .management;
            let mut catalog_change = RecordingRebindFactory::default()
                .resolve_for_turn(&initial)
                .await
                .expect("synthetic catalog coordinate");
            catalog_change.model_catalog_key = Some("retired-catalog".into());
            management.scope_declared_catalog(&catalog_change);
            let error = resolver
                .dispatch_budget_for_request("fake", "initial-model", None, 4096, &estimate)
                .await
                .expect_err("current catalog must still be checked");
            assert!(error.message.contains("catalog changed"), "{error:?}");
            catalog_change.model_catalog_key = Some("active-catalog".into());
            management.scope_declared_catalog(&catalog_change);
            assert_eq!(
                resolver
                    .dispatch_budget_for_request("fake", "initial-model", None, 4096, &estimate)
                    .await
                    .expect("restored catalog"),
                575
            );
            assert_eq!(estimates.load(Ordering::SeqCst), 3);
            let inactive = DaemonProviderRebindResolver::new(
                lease.clone(),
                RunId::new("unknown-run"),
                Arc::new(RecordingRebindFactory::default()),
                initial.clone(),
                WebCapabilityDegrade::default(),
            );
            assert_eq!(
                inactive
                    .dispatch_budget_for_request("fake", "initial-model", None, 4096, &estimate)
                    .await
                    .expect_err("missing run")
                    .code,
                ErrorCode::RunNotActive
            );
            assert_eq!(estimates.load(Ordering::SeqCst), 3);
            println!(
                "DISPATCH-INPUT mode={mode:?} restart={restart} ordinary=0 quota=1 budget=575 catalog=refused/restored inactive=refused"
            );
            drop(inactive);
            drop(resolver);
            drop(lease);
            hub.shutdown().await.expect("shutdown final");
            store.close().await.expect("close final");
        }
    }
}
