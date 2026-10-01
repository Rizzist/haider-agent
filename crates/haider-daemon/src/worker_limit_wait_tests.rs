#![allow(clippy::expect_used)]

use super::*;
use crate::session_hub::SessionHubConfig;
use haider_core::{SessionCreateCommand, SqliteStoreHandle};
use haider_provider::{FakeProvider, FakeStep};

struct LimitFactory(Arc<FakeProvider>, bool);

#[async_trait]
impl ProviderFactory for LimitFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        Ok(ResolvedTurnProvider {
            provider: self.0.clone(),
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: None,
            account_alias: None,
            account_incarnation: None,
            active_no_auth: self.1,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}

fn manager(hub: &SessionHub, provider: &Arc<FakeProvider>) -> WorkerManager {
    manager_with_policy(hub, provider, false)
}

fn manager_with_policy(
    hub: &SessionHub,
    provider: &Arc<FakeProvider>,
    no_auth: bool,
) -> WorkerManager {
    manager_with_factory(hub, Arc::new(LimitFactory(provider.clone(), no_auth)))
}

fn manager_with_factory(hub: &SessionHub, factory: Arc<dyn ProviderFactory>) -> WorkerManager {
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: factory,
            tool_factory: DaemonDependencies::default().tool_factory,
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    manager
}

struct UnknownPreflightFactory {
    provider: Arc<FakeProvider>,
    limited: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ProviderFactory for UnknownPreflightFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let mut resolved = LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some("unknown-reset-account".into());
        Ok(resolved)
    }

    fn limited_usage_limit(
        &self,
        _provider: &str,
        _alias: &str,
        _model: &str,
    ) -> Option<haider_provider::UsageLimitInfo> {
        self.limited
            .load(Ordering::Acquire)
            .then(|| haider_provider::UsageLimitInfo {
                window: "unknown".into(),
                resets_at_ms: None,
                source: haider_provider::UsageLimitSource::Unknown,
                credit_offer: false,
            })
    }
}

#[tokio::test]
async fn recovered_unknown_reset_resume_gap_probes_instead_of_reparking_preflight() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::ReplayHttpError {
            family: "openai".into(),
            status: 429,
            body: serde_json::json!({"error":{"code":"usage_limit_reached"}}).to_string(),
        },
        FakeStep::EmitText {
            text: "probed after recovery".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let factory = Arc::new(UnknownPreflightFactory {
        provider: provider.clone(),
        limited: std::sync::atomic::AtomicBool::new(false),
    });
    let first = manager_with_factory(&hub, factory.clone());
    let (session, run) = start(&hub, &first, root.path()).await;
    state(&store, &session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { until_ms: None, .. }
            }
        )
    })
    .await;
    first.shutdown().await.expect("shutdown");
    factory.limited.store(true, Ordering::Release);
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("lease");
    // Model the real crash window after the durable wake but before transport.
    append_payloads(
        &lease,
        &DeviceId::new("resume-gap"),
        &run,
        None,
        &EventIdGenerator::new("resume-gap"),
        vec![
            EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                cause: haider_protocol::state::RunResumeCauseV1::Reprobe,
                until_ms: None,
                window: "unknown".into(),
                source: haider_protocol::state::LimitResetSource::Unknown,
                provider: "fake".into(),
                account: "unknown-reset-account".into(),
            }),
            EventPayload::RunState(RunState::Thinking),
        ],
    )
    .await
    .expect("durable wake");
    assert!(
        hub.daemon_has_live_limit_wait_runs()
            .await
            .expect("quota ownership through recovered wake")
    );
    lease
        .unregister_worker()
        .await
        .expect("release crash-window lease");
    hub.shutdown().await.expect("crash-window hub shutdown");
    store.close().await.expect("crash-window store close");
    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen after wake");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("recovered hub");
    let second = manager_with_factory(&hub, factory);
    recover(&store, &second).await;
    state(&store, &session, |state| *state == RunState::Done).await;
    let events = payloads(&store, &session).await;
    assert_eq!(provider.requests().len(), 2, "one recovered probe");
    assert_eq!(
        events
            .iter()
            .filter(|p| matches!(p, EventPayload::RunParked(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|p| matches!(p, EventPayload::RunResumed(_)))
            .count(),
        1
    );
    second.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

#[test]
fn recovered_probe_preserves_changed_selection_and_known_reset_preflight() {
    let resolved = ResolvedTurnProvider {
        provider: provider(1),
        provider_name: "fake".into(),
        model: "fake-model".into(),
        context_window: None,
        account_alias: Some("limited-account".into()),
        account_incarnation: None,
        active_no_auth: false,
        initial_rotation: None,
        rotation_budget_consumed: false,
        attempt_resolver: None,
        compaction_promotion: None,
    };
    let selection = (
        "fake".into(),
        "limited-account".into(),
        Some("fake-model".into()),
        "unknown".into(),
        true,
    );
    let limit = haider_provider::UsageLimitInfo {
        window: "unknown".into(),
        resets_at_ms: None,
        source: haider_provider::UsageLimitSource::Unknown,
        credit_offer: false,
    };
    assert!(
        recovered_probe_preflight_limit(Some(&selection), &resolved, Some(limit.clone())).is_none()
    );
    assert!(recovered_probe_preflight_limit(None, &resolved, Some(limit.clone())).is_some());
    let mut known = limit.clone();
    known.resets_at_ms = Some(u64::MAX);
    assert!(recovered_probe_preflight_limit(Some(&selection), &resolved, Some(known)).is_some());
    let mut other_window = limit.clone();
    other_window.window = "weekly".into();
    assert!(
        recovered_probe_preflight_limit(Some(&selection), &resolved, Some(other_window)).is_some()
    );
    let mut other_account = selection.clone();
    other_account.1 = "other-account".into();
    assert!(
        recovered_probe_preflight_limit(Some(&other_account), &resolved, Some(limit.clone()))
            .is_some()
    );
    let mut other_provider = selection;
    other_provider.0 = "other-provider".into();
    assert!(
        recovered_probe_preflight_limit(Some(&other_provider), &resolved, Some(limit)).is_some()
    );
}

async fn start(
    hub: &SessionHub,
    manager: &WorkerManager,
    cwd: &std::path::Path,
) -> (SessionId, RunId) {
    let cwd = std::fs::canonicalize(cwd).expect("canonical workspace");
    let session = SessionId::new("limit-recovery-live");
    let run = RunId::new("limit-recovery-live-run");
    hub.create_internal_session(SessionCreateCommand {
        command_id: "limit-create".into(),
        request_digest: "create-digest".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        provider: "fake".into(),
        model: "fake-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: SystemPromptBuilder::VERSION.into(),
        event_id: EventId::new("created"),
        device_id: DeviceId::new("limit-device"),
    })
    .await
    .expect("create");
    let accepted = hub
        .accept_internal_turn(haider_core::TurnAcceptCommand {
            command_id: "limit-accept".into(),
            request_digest: "accept-digest".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            worker_generation: hub.worker_generation(),
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: "finish after reset".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Steer,
            queued_event_id: EventId::new("queued"),
            user_event_id: EventId::new("user"),
            active_event_id: EventId::new("active"),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("accept");
    manager.handle().submit(accepted).await.expect("submit");
    (session, run)
}

async fn payloads(store: &SqliteStoreHandle, session: &SessionId) -> Vec<EventPayload> {
    store
        .read(session, 0, 1024)
        .await
        .expect("journal")
        .into_iter()
        .filter_map(|event| {
            if event.payload.type_tag() == Some("response_started") {
                // Streaming starts are opaque retraction markers, not EventPayload variants.
                None
            } else {
                Some(event.payload.decode_event().expect("typed event"))
            }
        })
        .collect()
}

async fn state(
    store: &SqliteStoreHandle,
    session: &SessionId,
    expected: impl Fn(&RunState) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let last = payloads(store, session)
                .await
                .into_iter()
                .filter_map(|payload| {
                    if let EventPayload::RunState(state) = payload {
                        Some(state)
                    } else {
                        None
                    }
                })
                .last();
            if last.as_ref().is_some_and(&expected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected durable state");
}

fn provider(reset_seconds: u64) -> Arc<FakeProvider> {
    Arc::new(FakeProvider::new(vec![
        FakeStep::ReplayHttpError { family: "openai".into(), status: 429,
            body: serde_json::json!({"error":{"code":"usage_limit_reached","resets_in_seconds":reset_seconds}}).to_string() },
        FakeStep::EmitText { text: "resumed once".into() },
        FakeStep::Finish { reason: FinishReason::EndTurn },
    ]))
}

async fn recover(store: &SqliteStoreHandle, manager: &WorkerManager) {
    let mut work =
        crate::turn_recovery::recover_interrupted_turns(store, &DeviceId::new("limit-recovery"))
            .await
            .expect("recovery");
    assert_eq!(work.len(), 1, "exactly one parked run is recovered");
    let Some(crate::turn_recovery::RecoveredWork::LimitWait(wait)) = work.pop() else {
        panic!("durable usage park missing");
    };
    manager
        .handle()
        .recover_limit_wait(wait)
        .await
        .expect("rearm");
}

#[tokio::test]
async fn live_park_survives_shutdown_and_restart_then_resumes_one_request() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = provider(4);
    let first_manager = manager(&hub, &provider);
    let (session, _) = start(&hub, &first_manager, root.path()).await;
    state(&store, &session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { .. }
            }
        )
    })
    .await;
    assert!(
        hub.daemon_has_live_limit_wait_runs()
            .await
            .expect("usage parks")
    );
    assert!(
        payloads(&store, &session)
            .await
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunParked(_))),
        "live park must be journaled"
    );
    tokio::time::timeout(Duration::from_secs(2), first_manager.shutdown())
        .await
        .expect("responsive shutdown")
        .expect("shutdown");
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !payloads(&store, &session)
            .await
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
    );
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    tokio::time::sleep(Duration::from_secs(5)).await;
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
    let second_manager = manager(&hub, &provider);
    recover(&store, &second_manager).await;
    state(&store, &session, |state| *state == RunState::Done).await;
    assert!(
        !hub.daemon_has_live_limit_wait_runs()
            .await
            .expect("settled parks")
    );
    let events = payloads(&store, &session).await;
    assert_eq!(
        events
            .iter()
            .filter(|payload| matches!(payload, EventPayload::RunResumed(_)))
            .count(),
        1
    );
    assert_eq!(provider.requests().len(), 2);
    second_manager.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn recovered_park_accepts_shutdown_and_cancel_before_reset() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = provider(120);
    let first_manager = manager(&hub, &provider);
    let (session, run) = start(&hub, &first_manager, root.path()).await;
    state(&store, &session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { .. }
            }
        )
    })
    .await;
    first_manager.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("second hub");
    let second_manager = manager(&hub, &provider);
    recover(&store, &second_manager).await;
    tokio::time::timeout(Duration::from_secs(2), second_manager.shutdown())
        .await
        .expect("recovered wait must process shutdown")
        .expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("third hub");
    let third_manager = manager(&hub, &provider);
    recover(&store, &third_manager).await;
    let request = serde_json::json!({"session_id":session,"run_id":run,"worker_generation":store.worker_generation()}).to_string();
    hub.cancel_internal_turn(haider_core::TurnCancelCommand {
        command_id: "cancel-recovered-park".into(),
        request_digest: blake3::hash(request.as_bytes()).to_hex().to_string(),
        request_json: request,
        session_id: session.clone(),
        run_id: run,
        worker_generation: store.worker_generation(),
        cancelling_event_id: EventId::new("cancelled"),
        device_id: DeviceId::new("limit-device"),
    })
    .await
    .expect("cancel");
    state(&store, &session, |state| *state == RunState::Cancelled).await;
    assert_eq!(
        provider.requests().len(),
        1,
        "no provider request during park"
    );
    third_manager.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn recovered_park_rejects_changed_selected_account_policy_before_resume() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = provider(1);
    let first = manager(&hub, &provider);
    let (session, run) = start(&hub, &first, root.path()).await;
    state(&store, &session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { .. }
            }
        )
    })
    .await;
    first.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
    hub.bind_lockdown_turn(
        &session,
        &run,
        "fake",
        crate::auto_hermetic::ProviderLockdownPolicy::Full,
    )
    .expect("frozen policy");
    let second = manager_with_policy(&hub, &provider, true);
    recover(&store, &second).await;
    state(&store, &session, |state| *state == RunState::Errored).await;
    let events = payloads(&store, &session).await;
    assert!(
        !events
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunResumed(_)))
    );
    assert!(events.iter().any(|payload| matches!(
        payload,
        EventPayload::RunFailed {
            code: ErrorCode::PermissionDenied,
            ..
        }
    )));
    assert_eq!(provider.requests().len(), 1);
    second.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

struct FamilyLimitFactory {
    parent: Arc<FakeProvider>,
    child: Arc<FakeProvider>,
}

#[async_trait]
impl ProviderFactory for FamilyLimitFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let provider = if metadata.model == "child-model" {
            &self.child
        } else {
            &self.parent
        };
        let mut resolved = LimitFactory(provider.clone(), false)
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some("family-limited-account".into());
        Ok(resolved)
    }
}

#[tokio::test]
async fn parent_and_child_on_one_limited_account_both_park_and_resume() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent_provider = provider(4);
    let child_provider = provider(4);
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FamilyLimitFactory {
                parent: parent_provider.clone(),
                child: child_provider.clone(),
            }),
            tool_factory: DaemonDependencies::default().tool_factory,
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("manager");
    let (session, run) = start(&hub, &manager, root.path()).await;
    let is_parked = |state: &RunState| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { .. }
            }
        )
    };
    state(&store, &session, is_parked).await;
    // Operator-spawn establishes a real child while the parent is parked.
    let delegation = crate::delegation::DelegationHandle::new(hub.clone());
    let mut metadata = hub
        .session_metadata(&session)
        .await
        .expect("metadata")
        .expect("typed");
    metadata.model = "child-model".into();
    let established = delegation
        .establish(
            crate::delegation::SpawnCoordinates {
                parent_session_id: session.clone(),
                parent_run_id: run,
                parent_branch_id: None,
                parent_agent_id: None,
                tool_item_id: haider_protocol::ids::ItemId::new("family-spawn-item"),
                call_id: "family-spawn".into(),
                metadata,
                agent_type: None,
                lockdown: false,
                auto_hermetic: false,
            },
            haider_tools::SpawnSubagent::from_tool_args(
                serde_json::json!({"task":"family","prompt":"resume after reset"}),
            )
            .expect("request"),
        )
        .await
        .expect("establish child");
    delegation.launch(&established).await.expect("launch child");
    let child = hub
        .delegations_for_parent_run(session.clone(), RunId::new("limit-recovery-live-run"))
        .await
        .expect("delegations")
        .pop()
        .expect("child");
    state(&store, &child.child_session_id, is_parked).await;
    assert_eq!(parent_provider.requests().len(), 1);
    assert_eq!(child_provider.requests().len(), 1);
    state(&store, &session, |state| *state == RunState::Done).await;
    state(&store, &child.child_session_id, |state| {
        *state == RunState::Done
    })
    .await;
    for session in [&session, &child.child_session_id] {
        let events = payloads(&store, session).await;
        assert_eq!(
            events
                .iter()
                .filter(|p| matches!(p, EventPayload::RunParked(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|p| matches!(p, EventPayload::RunResumed(_)))
                .count(),
            1
        );
        assert!(!events.iter().any(|p| matches!(
            p,
            EventPayload::RunState(RunState::Cancelled | RunState::Errored)
        )));
    }
    assert_eq!(parent_provider.requests().len(), 2);
    assert_eq!(child_provider.requests().len(), 2);
    manager.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

struct ResumeGateFactory {
    provider: Arc<FakeProvider>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl ProviderFactory for ResumeGateFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        self.entered.notify_one();
        self.release.notified().await;
        LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await
    }
}

#[tokio::test]
async fn recovered_reset_cancellation_during_resolution_prevents_resume() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = provider(120);
    let first = manager(&hub, &provider);
    let (session, run) = start(&hub, &first, root.path()).await;
    state(&store, &session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: haider_protocol::state::WaitReason::UsageLimit { .. }
            }
        )
    })
    .await;
    first.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("lease");
    let gate = Arc::new(ResumeGateFactory {
        provider: provider.clone(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let wait = {
        let lease = lease.clone();
        let gate = gate.clone();
        let run = run.clone();
        tokio::spawn(async move {
            wait_for_recovered_limit_reset(
                RecoveredLimitWaitContext {
                    store: &lease,
                    factory: gate.as_ref(),
                    device_id: &DeviceId::new("reset-race"),
                    event_ids: &EventIdGenerator::new("reset-race"),
                    run_id: &run,
                    branch_id: None,
                },
                Some(0),
                None,
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("resolving");
    // Commit the cancellation while provider resolution is deliberately paused.
    append_payloads(
        &lease,
        &DeviceId::new("cancel-race"),
        &run,
        None,
        &EventIdGenerator::new("cancel-race"),
        vec![EventPayload::RunState(RunState::Cancelling)],
    )
    .await
    .expect("durable cancellation");
    gate.release.notify_one();
    let resumed = tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .expect("responsive")
        .expect("task")
        .expect("settled");
    assert!(!resumed, "cancellation wins before resume");
    state(&store, &session, |state| *state == RunState::Cancelled).await;
    assert!(
        !payloads(&store, &session)
            .await
            .iter()
            .any(|p| matches!(p, EventPayload::RunResumed(_)))
    );
    assert_eq!(provider.requests().len(), 1);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}
