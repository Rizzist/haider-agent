#![allow(clippy::expect_used)]

use super::tests::{RecordingRebindFactory, create_rebind_test_session};
use super::*;

#[tokio::test]
async fn coordinate_consumer_child_uses_the_adopted_catalog_fields() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};

    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for owner in [None, Some("quota-owner")] {
            for coordinate in [None, Some("quota-canonical")] {
                let root = tempfile::tempdir().expect("profile");
                let workspace = std::fs::canonicalize(root.path()).expect("canonical workspace");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                let session = SessionId::new("quota-catalog-owner");
                let run = RunId::new("rebind-test-run");
                coordinate_consumer_create_session(
                    &hub,
                    &session,
                    "prior-public",
                    Some("prior-coordinate"),
                    Some("prior-owner"),
                    workspace.to_str().expect("workspace"),
                )
                .await;
                start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("lease");
                let mut metadata = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                metadata.model_catalog_key = Some("prior-owner".into());
                metadata.resolved_model = Some("prior-coordinate".into());
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("prior-account"), 0, 4096)
                    .await
                    .expect("initial quota owner");
                let stale_metadata = metadata.clone();
                let initial = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                assert_eq!(initial.model_catalog_key.as_deref(), Some("prior-owner"));
                assert_eq!(initial.model_coordinate(), "prior-coordinate");

                append_payloads(
                    &lease,
                    &DeviceId::new("quota-catalog"),
                    &run,
                    None,
                    &EventIdGenerator::new("quota-catalog-wait"),
                    vec![EventPayload::RunParked(
                        haider_protocol::state::RunParkedV1 {
                            until_ms: Some(60000),
                            window: "weekly".into(),
                            provider: "fake".into(),
                            account: "prior-account".into(),
                            model: Some("initial-model".into()),
                            source: haider_protocol::state::LimitResetSource::Header,
                            credit_offer: false,
                        },
                    )],
                )
                .await
                .expect("park before quota adoption");

                metadata.provider = "fake-next".into();
                metadata.model = "quota-public".into();
                metadata.model_catalog_key = owner.map(str::to_owned);
                metadata.resolved_model = coordinate.map(str::to_owned);
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("quota-account"), 0, 4096)
                    .await
                    .expect("adopt quota coordinates");
                hub.select_session_model(haider_store::SessionSelectModelCommand {
                    command_id: "next-choice".into(),
                    request_digest: "next-choice".into(),
                    request_json: "{}".into(),
                    session_id: session.clone(),
                    worker_generation: store.worker_generation(),
                    provider: "next-provider".into(),
                    model: "next-model".into(),
                    model_catalog_key: Some("next-owner".into()),
                    expected_pair: None,
                    quota_wait: None,
                    automatic_run: None,
                    account_alias: None,
                    output_budget: Some(
                        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                            requested: 16384,
                        }
                        .apply(16384, 16384),
                    ),
                    event_id: EventId::new("next-choice"),
                    device_id: DeviceId::new("quota-catalog"),
                })
                .await
                .expect("ordinary next-turn choice");

                append_payloads(
                    &lease,
                    &DeviceId::new("coordinate-child"),
                    &run,
                    None,
                    &EventIdGenerator::new("coordinate-child-resume"),
                    vec![
                        EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                            cause: haider_protocol::state::RunResumeCauseV1::Switch,
                            until_ms: Some(60000),
                            window: "weekly".into(),
                            source: haider_protocol::state::LimitResetSource::Header,
                            provider: "fake-next".into(),
                            account: "quota-account".into(),
                        }),
                        EventPayload::RunState(haider_protocol::state::RunState::Thinking),
                    ],
                )
                .await
                .expect("resume before child dispatch");
                let factory = Arc::new(RecordingRebindFactory {
                    provider: Some(Arc::new(haider_provider::FakeProvider::new(vec![
                        haider_provider::FakeStep::EmitText {
                            text: "child done".into(),
                        },
                        haider_provider::FakeStep::Finish {
                            reason: haider_protocol::provider::FinishReason::EndTurn,
                        },
                    ]))),
                    ..Default::default()
                });
                let manager = crate::worker::WorkerManager::start(
                    hub.clone(),
                    crate::worker::WorkerDependencies {
                        diagnostics: None,
                        provider_factory: factory,
                        tool_factory: Arc::new(crate::worker::BrokerToolFactory),
                        delegation: None,
                        web_search: None,
                    },
                    false,
                );
                hub.install_worker_manager(manager.handle())
                    .expect("manager");
                let dispatcher = crate::worker::TurnToolFactory::create(
                    &crate::worker::BrokerToolFactory,
                    crate::worker::WorkerToolContext {
                        lockdown: None,
                        diagnostics: None,
                        metadata: stale_metadata,
                        store: lease.clone(),
                        run_id: run.clone(),
                        turn_ordinal: 1,
                        provider_request_ordinals: haider_provider::ProviderRequestOrdinal::new(0),
                        turn_trace: None,
                        run_deadline: None,
                        branch_id: None,
                        device_id: DeviceId::new("coordinate-child"),
                        event_ids: Arc::new(EventIdGenerator::new("coordinate-child-tool")),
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
                let result = dispatcher.execute(
                    &run, &haider_protocol::ids::ItemId::new("coordinate-child-item"),
                    "coordinate-child-call", "spawn_subagent",
                    serde_json::json!({"task":"coordinate check","prompt":"finish","background":true}),
                    &haider_core::CancelToken::new(),
                ).await.expect("production child tool");
                let agent = match &result {
                    haider_core::ToolDispatchResult::Deferred(ticket) => {
                        ticket.manifest.agent.clone()
                    }
                    other => {
                        panic!("production child dispatch must return its real ticket: {other:?}")
                    }
                };
                let record = hub
                    .delegation(agent)
                    .await
                    .expect("child row")
                    .expect("child");
                let child = store
                    .session_metadata(&record.child_session_id)
                    .await
                    .expect("child metadata")
                    .expect("typed child");
                let next = lease
                    .session_metadata()
                    .await
                    .expect("next metadata")
                    .expect("typed");
                drop(dispatcher);
                drop(lease);
                manager.shutdown().await.expect("manager shutdown");
                hub.shutdown().await.expect("hub shutdown");
                store.close().await.expect("store close");
                assert!(matches!(
                    result,
                    haider_core::ToolDispatchResult::Deferred(_)
                ));
                assert_eq!(
                    (
                        child.provider.as_str(),
                        child.model.as_str(),
                        child.resolved_model.as_deref(),
                        child.model_catalog_key.as_deref(),
                        child.max_tokens
                    ),
                    ("fake-next", "quota-public", coordinate, owner, 4096),
                    "actual implicit child must inherit the admitted catalog fields: {mode:?}",
                );
                assert_eq!(next.model, "next-model");
                assert_eq!(next.model_catalog_key.as_deref(), Some("next-owner"));
                assert_eq!(next.max_tokens, 16384);
                println!(
                    "COORDINATE-CHILD mode={mode:?} owner={owner:?} coordinate={coordinate:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn coordinate_consumer_legacy_rebind_replays_the_admitted_model_coordinate() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};

    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for budget_source in [
            haider_protocol::output_budget::SessionOutputBudgetSourceV1::Derived,
            haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                requested: 4096,
            },
        ] {
            for public_model in ["wide", "W_I.D-E"] {
                let owner: Option<&str> = None;
                let coordinate = Some("wide");
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                let session = SessionId::new("quota-catalog-owner");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &session).await;
                start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("lease");
                let mut metadata = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                metadata.max_tokens_source = Some(budget_source);
                metadata.model_catalog_key = Some("prior-owner".into());
                metadata.resolved_model = Some("prior-coordinate".into());
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("prior-account"), 0, 4096)
                    .await
                    .expect("initial quota owner");
                let initial = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                assert_eq!(initial.model_catalog_key.as_deref(), Some("prior-owner"));
                assert_eq!(initial.model_coordinate(), "prior-coordinate");

                append_payloads(
                    &lease,
                    &DeviceId::new("quota-catalog"),
                    &run,
                    None,
                    &EventIdGenerator::new("quota-catalog-wait"),
                    vec![EventPayload::RunParked(
                        haider_protocol::state::RunParkedV1 {
                            until_ms: Some(60000),
                            window: "weekly".into(),
                            provider: "fake".into(),
                            account: "prior-account".into(),
                            model: Some("initial-model".into()),
                            source: haider_protocol::state::LimitResetSource::Header,
                            credit_offer: false,
                        },
                    )],
                )
                .await
                .expect("park before quota adoption");

                metadata.provider = "fake-next".into();
                metadata.model = public_model.into();
                metadata.model_catalog_key = owner.map(str::to_owned);
                metadata.resolved_model = coordinate.map(str::to_owned);
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("quota-account"), 0, 4096)
                    .await
                    .expect("adopt quota coordinates");
                hub.select_session_model(haider_store::SessionSelectModelCommand {
                    command_id: "next-choice".into(),
                    request_digest: "next-choice".into(),
                    request_json: "{}".into(),
                    session_id: session.clone(),
                    worker_generation: store.worker_generation(),
                    provider: "next-provider".into(),
                    model: "next-model".into(),
                    model_catalog_key: Some("next-owner".into()),
                    expected_pair: None,
                    quota_wait: None,
                    automatic_run: None,
                    account_alias: None,
                    output_budget: Some(
                        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                            requested: 16384,
                        }
                        .apply(16384, 16384),
                    ),
                    event_id: EventId::new("next-choice"),
                    device_id: DeviceId::new("quota-catalog"),
                })
                .await
                .expect("ordinary next-turn choice");

                hub.install_creatable_providers(std::collections::BTreeSet::from([
                    "fake".into(),
                    "fake-next".into(),
                ]))
                .expect("providers");
                let profiles = ["fake", "fake-next"].into_iter().map(|provider| {
                    let row = serde_json::from_value::<haider_rpc::ProviderSummaryWire>(serde_json::json!({
                        "provider":provider, "api_family":"openai_responses", "availability":"available",
                        "enabled":true, "trust":"full", "inventory":{"state":"static"},
                        "models":["wide","w_i_d_e","next-model"],
                        "model_details":[{"name":"wide","max_output_tokens":32768,
                            "max_output_tokens_source":"declared","context_window":1048576}]
                    })).expect("profile");
                    assert!(row.model_is_selectable("wide"));
                    assert_eq!(row.canonical_model_selector("W_I.D-E"), "W_I.D-E");
                    assert_eq!(row.model_inventory_status("W_I.D-E"), haider_rpc::ModelInventoryStatusWire::Unlisted);
                    row
                }).collect();
                hub.install_accounts(crate::accounts::AccountsFacade {
                    login: None,
                    oauth: None,
                    snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
                    management: crate::accounts::ManagementSnapshot::new(1, Vec::new(), profiles),
                    vault_supported: false,
                    discovery_disabled: true,
                    device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
                    vault: None,
                    sources: Arc::new(std::sync::Mutex::new(Vec::new())),
                })
                .expect("accounts");
                hub.rebind_session_provider(haider_store::SessionProviderRebindCommand {
                    command_id: "legacy-coordinate-rebind".into(),
                    request_digest: "legacy-coordinate-rebind".into(),
                    request_json: "{}".into(),
                    session_id: session.clone(),
                    worker_generation: store.worker_generation(),
                    provider: "fake".into(),
                    base_url: Some("http://127.0.0.1:31701/v1".into()),
                    account: Some("selected-account".into()),
                    max_tokens: 16384,
                    max_tokens_source:
                        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                            requested: 16384,
                        },
                    clamped: None,
                    active_output_budget: None,
                    event_id: EventId::new("legacy-coordinate-rebound"),
                    device_id: DeviceId::new("legacy-coordinate"),
                })
                .await
                .expect("commit older rebind shape");
                let pair = hub.run_output_pair(&session, &run).await;
                let next = lease
                    .session_metadata()
                    .await
                    .expect("next metadata")
                    .expect("typed");
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                assert!(
                    pair.is_ok(),
                    "legacy active coordinate replay failed: {:?}",
                    pair.as_ref().err()
                );
                let pair = pair.expect("replay").expect("active pair");
                assert_eq!(pair.model, public_model);
                assert_eq!(pair.model_coordinate(), "wide");
                assert_eq!(pair.model_catalog_key, None);
                assert_eq!(pair.max_tokens, 4096);
                assert_eq!(pair.source, Some(budget_source));
                assert_eq!(next.model, "next-model");
                assert_eq!(next.max_tokens, 16384);
                println!(
                    "COORDINATE-LEGACY mode={mode:?} source={budget_source:?} public={public_model}"
                );
            }
        }
    }
}

async fn coordinate_consumer_create_session(
    hub: &SessionHub,
    session_id: &SessionId,
    model: &str,
    resolved_model: Option<&str>,
    catalog_key: Option<&str>,
    cwd: &str,
) {
    hub.create_internal_session(haider_core::SessionCreateCommand {
        resolved_model: resolved_model.map(str::to_owned),
        command_id: format!("create-{session_id}"),
        request_digest: format!("create-digest-{session_id}"),
        request_json: "{}".into(),
        session_id: session_id.clone(),
        cwd: cwd.into(),
        provider: "fake".into(),
        model_catalog_key: catalog_key.map(str::to_owned),
        model: model.into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: Some("low".into()),
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: "test-system".into(),
        event_id: EventId::new(format!("created-{session_id}")),
        device_id: DeviceId::new("rebind-test-device"),
    })
    .await
    .expect("create session");
    let run_id = RunId::new(format!("active-{session_id}"));
    hub.bind_lockdown_turn(
        session_id,
        &run_id,
        "fake",
        crate::auto_hermetic::ProviderLockdownPolicy::Full,
    )
    .expect("bind active Full policy");
    hub.activate_lockdown_turn(session_id, &run_id)
        .expect("activate frozen policy");
}
