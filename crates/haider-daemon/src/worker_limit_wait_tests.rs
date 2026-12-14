#![allow(clippy::expect_used)]

use super::*;
use crate::session_hub::SessionHubConfig;
use haider_core::{SessionCreateCommand, SqliteStoreHandle};
use haider_protocol::ids::CredentialAlias;
use haider_provider::{FakeProvider, FakeStep};

// Positive transport fixtures publish explicit current limits. Missing catalog
// authority is a dispatch refusal, so a FakeProvider alone is insufficient.
pub(crate) fn install_declared_quota_test_catalog(
    hub: &SessionHub,
    providers: &[&str],
    models: &[&str],
) {
    let profiles = providers
        .iter()
        .map(|provider| {
            serde_json::from_value(serde_json::json!({
                "provider":provider,"api_family":"openai_chat_completions",
                "availability":"available","enabled":true,"trust":"full",
                "catalog":"adapter","inventory":{"state":"static"},"models":models,
                "model_details":models.iter().map(|model| serde_json::json!({
                    "name":model,"context_window":1048576,"max_output_tokens":32768,
                    "max_output_tokens_source":"declared"
                })).collect::<Vec<_>>()
            }))
            .expect("declared fake catalog")
        })
        .collect();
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
    .expect("declared fake accounts");
}

/// These tests isolate account-save/usage behavior with declared FakeProvider
/// limits. Retain every real account-factory operation and publish the explicit
/// fixture limits under the actual resolved target, rather than claiming an
/// unscoped declaration proves an account catalog.
struct DeclaredAccountFactory {
    inner: Arc<dyn ProviderFactory>,
    management: crate::accounts::ManagementSnapshot,
}

fn declared_account_factory(
    hub: &SessionHub,
    inner: Arc<dyn ProviderFactory>,
) -> Arc<dyn ProviderFactory> {
    Arc::new(DeclaredAccountFactory {
        inner,
        management: hub
            .accounts()
            .expect("accounts")
            .expect("declared facade")
            .management,
    })
}

#[async_trait]
impl ProviderFactory for DeclaredAccountFactory {
    fn deadline_clock_for_test(&self) -> Option<ProviderDeadlineTestClock> {
        self.inner.deadline_clock_for_test()
    }

    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let resolved = self.inner.resolve_for_turn(metadata).await?;
        self.management.scope_declared_catalog(&resolved);
        Ok(resolved)
    }

    async fn resolve_for_turn_with_web(
        &self,
        metadata: &SessionMetadataV1,
        degrade: WebCapabilityDegrade,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let resolved = self
            .inner
            .resolve_for_turn_with_web(metadata, degrade)
            .await?;
        self.management.scope_declared_catalog(&resolved);
        Ok(resolved)
    }

    async fn resolve_for_usage_resume(
        &self,
        metadata: &SessionMetadataV1,
        degrade: WebCapabilityDegrade,
        account: &str,
        limit: &haider_provider::UsageLimitInfo,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let resolved = self
            .inner
            .resolve_for_usage_resume(metadata, degrade, account, limit)
            .await?;
        self.management.scope_declared_catalog(&resolved);
        Ok(resolved)
    }

    async fn quota_account(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        self.inner.quota_account(metadata).await
    }

    async fn quota_account_for_wait(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        self.inner.quota_account_for_wait(metadata).await
    }

    async fn resolve_for_quota_resume(
        &self,
        metadata: &SessionMetadataV1,
        degrade: WebCapabilityDegrade,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let resolved = self
            .inner
            .resolve_for_quota_resume(metadata, degrade)
            .await?;
        self.management.scope_declared_catalog(&resolved);
        Ok(resolved)
    }

    fn limited_usage_limit(
        &self,
        provider: &str,
        alias: &str,
        model: &str,
    ) -> Option<haider_provider::UsageLimitInfo> {
        self.inner.limited_usage_limit(provider, alias, model)
    }

    async fn record_usage_park(
        &self,
        account: &str,
        limit: &haider_provider::UsageLimitInfo,
        quota_account: Option<&haider_core::UsageMeterAccount>,
    ) -> Result<Option<haider_protocol::credential::CredentialStatus>, HaiderError> {
        self.inner
            .record_usage_park(account, limit, quota_account)
            .await
    }

    async fn parked_account_resume_cause(
        &self,
        metadata: &SessionMetadataV1,
        current_account: &str,
        parked_limit: Option<&haider_provider::UsageLimitInfo>,
        quota_account: Option<&haider_core::UsageMeterAccount>,
        health_at_park: Option<&haider_protocol::credential::CredentialStatus>,
    ) -> Option<haider_protocol::state::RunResumeCauseV1> {
        self.inner
            .parked_account_resume_cause(
                metadata,
                current_account,
                parked_limit,
                quota_account,
                health_at_park,
            )
            .await
    }

    async fn reconcile_cache_scope(&self, session: &SessionId, provider: &str) {
        self.inner.reconcile_cache_scope(session, provider).await;
    }

    fn max_provider_requests_per_turn_override(&self) -> Option<usize> {
        self.inner.max_provider_requests_per_turn_override()
    }
}

struct LimitFactory(Arc<FakeProvider>, bool);

#[async_trait]
impl ProviderFactory for LimitFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: self.0.clone(),
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: None,
            account_alias: None,
            account_incarnation: None,
            quota_account: None,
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
    if hub.accounts().expect("accounts facade").is_none() {
        install_declared_quota_test_catalog(
            hub,
            &["fake", "openai", "anthropic", "haider-code", "openai-oauth"],
            &["fake-model", "child-model", "selected-while-parked"],
        );
    }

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
    quota_account: Option<haider_core::UsageMeterAccount>,
    limited: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ProviderFactory for UnknownPreflightFactory {
    async fn quota_account(
        &self,
        _: &SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        Ok(self.quota_account.clone())
    }
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let mut resolved = LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some("unknown-reset-account".into());
        resolved.quota_account = self.quota_account.clone();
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
        quota_account: None,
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
        model_catalog_key: None,
        provider: provider(1),
        provider_name: "fake".into(),
        model: "fake-model".into(),
        context_window: None,
        account_alias: Some("limited-account".into()),
        account_incarnation: None,
        quota_account: None,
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
    start_with_provider(hub, manager, cwd, "fake").await
}

async fn start_with_provider(
    hub: &SessionHub,
    manager: &WorkerManager,
    cwd: &std::path::Path,
    provider_name: &str,
) -> (SessionId, RunId) {
    start_with_headless(hub, manager, cwd, provider_name, None).await
}

async fn start_with_headless(
    hub: &SessionHub,
    manager: &WorkerManager,
    cwd: &std::path::Path,
    provider_name: &str,
    headless: Option<HeadlessRunSpecV1>,
) -> (SessionId, RunId) {
    start_with_model(hub, manager, cwd, provider_name, headless, "fake-model").await
}

async fn start_with_model(
    hub: &SessionHub,
    manager: &WorkerManager,
    cwd: &std::path::Path,
    provider_name: &str,
    headless: Option<HeadlessRunSpecV1>,
    model: &str,
) -> (SessionId, RunId) {
    let cwd = std::fs::canonicalize(cwd).expect("canonical workspace");
    let session = SessionId::new("limit-recovery-live");
    let run = RunId::new("limit-recovery-live-run");
    hub.create_internal_session(SessionCreateCommand {
        model_catalog_key: None,
        resolved_model: None,
        command_id: "limit-create".into(),
        request_digest: "create-digest".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        provider: provider_name.into(),
        model: model.into(),
        max_tokens: headless
            .as_ref()
            .map_or(4096, |spec| spec.max_output_tokens),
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
    let request_json = match headless {
        Some(spec) => serde_json::json!({"headless": spec}).to_string(),
        None => "{}".into(),
    };
    let accepted = hub
        .accept_internal_turn(haider_core::TurnAcceptCommand {
            command_id: "limit-accept".into(),
            request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
            request_json,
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
            if matches!(
                event.payload.type_tag(),
                Some("response_started" | "model_selected")
            ) {
                // Streaming markers and model selection facts use separate
                // payload families.
                None
            } else if matches!(
                event.payload.type_tag(),
                Some("headless_run_configured" | "run_budget_exhausted" | "run_deadline_exceeded")
            ) {
                HeadlessRunEventPayload::from_payload_value(&event.payload)
                    .expect("typed headless fact");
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
    let settled = tokio::time::timeout(Duration::from_secs(20), async {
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
    .await;
    assert!(
        settled.is_ok(),
        "expected durable state: {settled:?}; events={:?}",
        payloads(store, session).await
    );
}

fn is_parked(state: &RunState) -> bool {
    matches!(
        state,
        RunState::Waiting {
            reason: haider_protocol::state::WaitReason::UsageLimit { .. }
        }
    )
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
async fn budget_wait_retains_notification_when_another_supervisor_arm_wins() {
    let exhausted = RunBudgetExhaustedV1 {
        dimension: haider_protocol::headless::RunBudgetDimensionV1::Time,
        limit: 100,
        usage: HeadlessRunUsageV1 {
            elapsed_ms: 100,
            ..HeadlessRunUsageV1::default()
        },
        decision: None,
    };
    let (sender, notification) = oneshot::channel();
    let mut receiver = Some(notification);
    for _ in 0..2 {
        tokio::select! {
            biased;
            _ = wait_for_budget(&mut receiver) => panic!("budget has not expired"),
            () = std::future::ready(()) => {}
        }
        assert!(
            receiver.is_some(),
            "a competing arm must retain the budget wait"
        );
    }
    sender
        .send(exhausted.clone())
        .expect("budget receiver retained");
    let observed = tokio::time::timeout(Duration::from_secs(1), wait_for_budget(&mut receiver))
        .await
        .expect("retained notification wakes the supervisor");
    assert_eq!(observed, exhausted);
    assert!(
        receiver.is_none(),
        "consume the completed notification once"
    );
}

// A pre-pin writer keeps the same accepted headless journal but has no pin
// witness. Keep envelope sequencing intact with an omitted extension item.
fn omit_run_pin_for_legacy_quota_fixture(
    root: &std::path::Path,
    run: &RunId,
    events: Vec<haider_protocol::envelope::RawEnvelope>,
) {
    let connection =
        rusqlite::Connection::open(root.join("store.sqlite")).expect("fixture database");
    let triggers = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'events'")
        .expect("fixture triggers")
        .query_map([], |row| row.get::<_, String>(0))
        .expect("trigger names")
        .collect::<Result<Vec<_>, _>>()
        .expect("triggers");
    for name in triggers {
        connection
            .execute_batch(&format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")))
            .expect("fixture trigger");
    }
    let mut omitted = 0;
    for mut event in events {
        if event.run_id.as_ref() != Some(run) {
            continue;
        }
        if let Ok(EventPayload::Item(ItemEvent::Completed {
            item_id,
            item: TurnItem::Extension { kind, .. },
        })) = event.payload.decode_event()
            && kind == haider_protocol::session::RunOutputPairPinnedV1::KIND
        {
            event.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id,
                item: TurnItem::Extension {
                    kind: "legacy_quota_fixture_checkpoint".into(),
                    data: serde_json::json!({}),
                },
            }))
            .expect("legacy fixture checkpoint")
            .into();
            connection
                .execute(
                    "UPDATE events SET envelope_json=?1 WHERE session_id=?2 AND seq=?3",
                    rusqlite::params![
                        serde_json::to_string(&event).expect("legacy envelope"),
                        event.session_id.as_str(),
                        i64::try_from(event.seq).expect("seq")
                    ],
                )
                .expect("legacy journal shape");
            omitted += 1;
        }
    }
    assert!(omitted > 0, "legacy fixture actually omits a modern pin");
}

#[tokio::test]
async fn recovered_headless_park_keeps_model_selected_before_restart() {
    for legacy in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = provider(4);
        let first = manager(&hub, &provider);
        let spec: HeadlessRunSpecV1 = serde_json::from_value(serde_json::json!({
            "cwd": root.path(), "provider": "fake", "model": "fake-model",
            "max_output_tokens": 1234, "permission_overrides": {}, "budget": {}
        }))
        .expect("headless specification");
        let (session, run) =
            start_with_headless(&hub, &first, root.path(), "fake", Some(spec)).await;
        state(&store, &session, is_parked).await;
        // Stop the worker before changing the durable selection, so that only
        // recovery can observe it. This unknown window still covers the new
        // model; recovery resumes at reset rather than on the selection change.
        first.shutdown().await.expect("shutdown");
        hub.select_session_model(haider_store::SessionSelectModelCommand {
            model_catalog_key: None,
            quota_wait: hub
                .capture_quota_wait_choice(&session)
                .await
                .expect("choice admission"),
            automatic_run: None,
            command_id: "parked-selection".into(),
            request_digest: "parked-selection-digest".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            worker_generation: store.worker_generation(),
            provider: "fake".into(),
            model: "selected-while-parked".into(),
            output_budget: Some(haider_protocol::output_budget::SessionOutputBudgetV1 {
                max_tokens: 8192,
                source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::Derived,
                clamped: None,
            }),
            expected_pair: None,
            account_alias: None,
            event_id: EventId::new("parked-model-selected"),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("select model while parked");
        let events = store
            .read(&session, 0, 1024)
            .await
            .expect("fixture journal");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
        if legacy {
            omit_run_pin_for_legacy_quota_fixture(root.path(), &run, events);
        }
        let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
        let second = manager(&hub, &provider);
        recover(&store, &second).await;
        state(&store, &session, |state| *state == RunState::Done).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].model, "fake-model");
        assert_eq!(requests[0].max_tokens, 1234);
        assert_eq!(requests[1].model, "selected-while-parked");
        assert_eq!(
            requests[1].max_tokens, 1234,
            "legacy={legacy}: active quota run retains its budget"
        );
        assert_eq!(
            hub.session_metadata(&session)
                .await
                .expect("metadata")
                .expect("typed")
                .max_tokens,
            8192,
            "legacy={legacy}: next-turn budget remains selected"
        );
        assert_eq!(
            payloads(&store, &session)
                .await
                .iter()
                .filter(|payload| matches!(payload, EventPayload::RunResumed(_)))
                .count(),
            1
        );
        second.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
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
    install_declared_quota_test_catalog(&hub, &["fake"], &["fake-model", "child-model"]);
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

struct AlternateLimitFactory {
    provider: Arc<FakeProvider>,
    usable: std::sync::atomic::AtomicBool,
    rotation_reported: std::sync::atomic::AtomicBool,
    decline_next: std::sync::atomic::AtomicBool,
    observed_limits: std::sync::Mutex<Vec<Option<haider_provider::UsageLimitInfo>>>,
}

#[async_trait]
impl ProviderFactory for AlternateLimitFactory {
    async fn parked_account_resume_cause(
        &self,
        metadata: &SessionMetadataV1,
        account: &str,
        parked_limit: Option<&haider_provider::UsageLimitInfo>,
        _quota_account: Option<&haider_core::UsageMeterAccount>,
        _health_at_park: Option<&haider_protocol::credential::CredentialStatus>,
    ) -> Option<haider_protocol::state::RunResumeCauseV1> {
        self.observed_limits
            .lock()
            .expect("park contexts")
            .push(parked_limit.cloned());
        (metadata.account_alias.is_none()
            && account == "blocked-account"
            && self.usable.load(Ordering::Acquire))
        .then_some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
    }

    async fn resolve_for_usage_resume(
        &self,
        metadata: &SessionMetadataV1,
        _: WebCapabilityDegrade,
        _: &str,
        _: &haider_provider::UsageLimitInfo,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        if self.decline_next.swap(false, Ordering::AcqRel) {
            self.usable.store(false, Ordering::Release);
            return Err(HaiderError::new(
                ErrorCode::CredentialLimited,
                "alternate account changed",
                true,
            ));
        }
        self.resolve_for_turn(metadata).await
    }

    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let rotated = self.usable.load(Ordering::Acquire);
        let mut resolved = LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some(
            if rotated {
                "alternate-account"
            } else {
                "blocked-account"
            }
            .into(),
        );
        resolved.initial_rotation = (rotated
            && !self.rotation_reported.swap(true, Ordering::AcqRel))
        .then(|| haider_protocol::credential::RotationEvent {
            provider: metadata.provider.clone(),
            from: CredentialAlias::new("blocked-account"),
            to: CredentialAlias::new("alternate-account"),
            cause: haider_protocol::credential::RotationCause::RateLimit,
        });
        resolved.rotation_budget_consumed = rotated;
        Ok(resolved)
    }
}

#[tokio::test]
async fn alternate_availability_wakes_live_and_recovered_parks_and_journals_rotation() {
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let mut store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let mut hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = provider(18_000);
        let factory = Arc::new(AlternateLimitFactory {
            provider: provider.clone(),
            usable: std::sync::atomic::AtomicBool::new(false),
            rotation_reported: std::sync::atomic::AtomicBool::new(false),
            decline_next: std::sync::atomic::AtomicBool::new(false),
            observed_limits: std::sync::Mutex::new(Vec::new()),
        });
        let mut manager = manager_with_factory(&hub, factory.clone());
        let (session, _) = start(&hub, &manager, root.path()).await;
        state(&store, &session, is_parked).await;
        assert_eq!(provider.requests().len(), 1);
        if restart {
            manager.shutdown().await.expect("shutdown");
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
            store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
            hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
            manager = manager_with_factory(&hub, factory.clone());
            recover(&store, &manager).await;
        }
        factory.usable.store(true, Ordering::Release);
        tokio::time::timeout(
            Duration::from_secs(3),
            state(&store, &session, |state| *state == RunState::Done),
        )
        .await
        .expect("alternate wakes before old reset");
        let events = payloads(&store, &session).await;
        let parked = events
            .iter()
            .find_map(|event| match event {
                EventPayload::RunParked(parked) => Some(parked),
                _ => None,
            })
            .expect("original park");
        let observed = factory
            .observed_limits
            .lock()
            .expect("park contexts")
            .clone();
        assert!(
            !observed.is_empty(),
            "park context was inspected restart={restart}"
        );
        assert!(
            observed
                .iter()
                .all(|limit| limit.as_ref().is_some_and(|limit| {
                    limit.window == parked.window && limit.resets_at_ms == parked.until_ms
                })),
            "live and recovered eligibility keep the original window restart={restart}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|p| matches!(
                    p,
                    EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                        cause: haider_protocol::state::RunResumeCauseV1::AccountRotated,
                        ..
                    })
                ))
                .count(),
            1,
            "restart={restart}"
        );
        assert!(events.iter().any(|p| matches!(p, EventPayload::Rotation(rotation) if rotation.to.as_str() == "alternate-account")), "rotation journal restart={restart}");
        assert_eq!(provider.requests().len(), 2);
        manager.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
}

struct NoFundingHttp;
#[async_trait]
impl crate::usage_report::UsageMeterHttp for NoFundingHttp {
    async fn get(
        &self,
        _: &str,
        _: &haider_accounts::SecretHandle,
        _: &[(&'static str, &'static str)],
        _: Option<&str>,
    ) -> Result<crate::usage_report::UsageMeterHttpResponse, haider_provider::MeterUnavailable>
    {
        panic!("funding wake must never fetch a meter or consume endpoint")
    }
}

struct FundingPreflightFactory(Arc<FakeProvider>, haider_core::UsageMeterAccount);
#[async_trait]
impl ProviderFactory for FundingPreflightFactory {
    async fn quota_account(
        &self,
        _: &SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        Ok(Some(self.1.clone()))
    }
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let mut resolved = LimitFactory(self.0.clone(), false)
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some(self.1.descriptor.alias.as_str().into());
        resolved.quota_account = Some(self.1.clone());
        Ok(resolved)
    }
    fn limited_usage_limit(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Option<haider_provider::UsageLimitInfo> {
        Some(haider_provider::UsageLimitInfo {
            window: "weekly".into(),
            resets_at_ms: Some(
                u64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("clock")
                        .as_millis(),
                )
                .expect("time fits")
                    + 18_000_000,
            ),
            source: haider_provider::UsageLimitSource::UsageMeter,
            credit_offer: false,
        })
    }
}

#[tokio::test]
async fn local_funding_wakes_live_and_recovered_preflight_without_a_meter_request() {
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let mut store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let mut hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = Arc::new(FakeProvider::new(vec![FakeStep::Finish {
            reason: haider_protocol::provider::FinishReason::EndTurn,
        }]));
        let descriptor = haider_protocol::credential::CredentialDescriptor {
            credential_digest: None,
            incarnation: 0,
            alias: CredentialAlias::new("synthetic-funded-recovery"),
            provider: haider_provider::HAIDER_CODE_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: haider_protocol::credential::AuthMethod::ApiKey,
            identity: "synthetic account".into(),
            status: haider_protocol::credential::CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: Some(1),
        };
        let factory = Arc::new(FundingPreflightFactory(
            provider.clone(),
            haider_core::UsageMeterAccount {
                descriptor: descriptor.clone(),
                revision: None,
            },
        ));
        let install_meter = |hub: &SessionHub| {
            let meter = Arc::new(crate::usage_report::UsageReportService::new(
                Arc::new(std::sync::Mutex::new(vec![descriptor.clone()])),
                None,
                Arc::new(NoFundingHttp),
            ));
            hub.install_usage_report(meter.clone())
                .expect("install meter");
            meter
        };
        let mut meter = install_meter(&hub);
        let mut manager = manager_with_factory(&hub, factory.clone());
        let (session, _) = start_with_provider(
            &hub,
            &manager,
            root.path(),
            haider_provider::HAIDER_CODE_PROVIDER_NAME,
        )
        .await;
        state(&store, &session, is_parked).await;
        assert!(provider.requests().is_empty());
        if restart {
            manager.shutdown().await.expect("shutdown");
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
            store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
            hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
            meter = install_meter(&hub);
            manager = manager_with_factory(&hub, factory.clone());
            recover(&store, &manager).await;
        }
        meter
            .capture_haider_code_plan_status(
                &store,
                CredentialAlias::new("synthetic-funded-recovery"),
                haider_protocol::usage::HaiderCodePlanSnapshotV1 {
                    plan: None,
                    plan_label: None,
                    weekly_allowance: None,
                    usage_credits_usd: Some(if restart { 0.0 } else { 5.0 }),
                    auto_topup_enabled: Some(restart),
                    hold: None,
                    models_live: None,
                    refresh_after_s: None,
                    cached: Some(false),
                },
                crate::haider_code_plan::PlanMeterValues::default(),
            )
            .await
            .expect("capture synthetic funding");
        tokio::time::timeout(
            Duration::from_secs(3),
            state(&store, &session, |state| *state == RunState::Done),
        )
        .await
        .expect("funding wakes before five hours");
        assert_eq!(provider.requests().len(), 1);
        let events = payloads(&store, &session).await;
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                        cause: haider_protocol::state::RunResumeCauseV1::Reset,
                        ..
                    })
                ))
                .count(),
            1
        );
        manager.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn headless_time_budget_completes_while_prepark_meter_cache_is_held() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let alias = CredentialAlias::new("unknown-reset-account");
    let descriptor = haider_protocol::credential::CredentialDescriptor {
        credential_digest: None,
        incarnation: 0,
        alias,
        provider: "fake".into(),
        base_url: None,
        auth_method: haider_protocol::credential::AuthMethod::OAuth,
        identity: "synthetic budget account".into(),
        status: haider_protocol::credential::CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: Some(1),
    };
    let meter = Arc::new(crate::usage_report::UsageReportService::new(
        Arc::new(std::sync::Mutex::new(vec![descriptor.clone()])),
        None,
        Arc::new(NoFundingHttp),
    ));
    hub.install_usage_report(meter.clone())
        .expect("meter installed");
    let guard = meter.hold_cache_for_test().await;
    let provider = Arc::new(FakeProvider::new(vec![FakeStep::ReplayHttpError {
        family: "openai".into(),
        status: 429,
        body: r#"{"error":{"type":"usage_limit_reached"}}"#.into(),
    }]));
    let manager = manager_with_factory(
        &hub,
        Arc::new(UnknownPreflightFactory {
            provider: provider.clone(),
            quota_account: Some(haider_core::UsageMeterAccount {
                descriptor,
                revision: None,
            }),
            limited: std::sync::atomic::AtomicBool::new(false),
        }),
    );
    let spec = serde_json::from_value(serde_json::json!({
        "cwd":root.path(), "provider":"fake", "model":"fake-model", "max_output_tokens":1234,
        "permission_overrides":{}, "budget":{"max_time_ms":2000}
    }))
    .expect("headless budget");
    let (session, run) = start_with_headless(&hub, &manager, root.path(), "fake", Some(spec)).await;
    let terminal = tokio::time::timeout(
        Duration::from_secs(8),
        state(&store, &session, RunState::is_terminal),
    )
    .await;
    drop(guard);
    terminal.expect("budget cancellation must complete before releasing the meter cache");
    let budget_facts = store
        .read(&session, 0, 1024)
        .await
        .expect("journal")
        .into_iter()
        .filter(|event| event.run_id.as_ref() == Some(&run))
        .filter_map(
            |event| match HeadlessRunEventPayload::from_payload_value(&event.payload) {
                Some(HeadlessRunEventPayload::RunBudgetExhausted(exhausted)) => Some(exhausted),
                _ => None,
            },
        )
        .collect::<Vec<_>>();
    assert_eq!(budget_facts.len(), 1, "exactly one durable budget cause");
    assert_eq!(budget_facts[0].dimension, RunBudgetDimensionV1::Time);
    assert_eq!(budget_facts[0].limit, 2000);
    let events = payloads(&store, &session).await;
    assert!(events.iter().any(|payload| matches!(
        payload,
        EventPayload::RunFailed {
            code: ErrorCode::BudgetExhausted,
            ..
        }
    )));
    assert!(!events.iter().any(|payload| matches!(
        payload,
        EventPayload::RunParked(_) | EventPayload::RunResumed(_)
    )));
    assert_eq!(provider.requests().len(), 1);
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

struct SavedAccountWaitBuilder(Arc<FakeProvider>);
impl crate::accounts::AccountProviderBuilder for SavedAccountWaitBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        ["openai".to_owned(), "haider-code".to_owned()].into()
    }
    fn build(
        &self,
        _: &str,
        _: haider_accounts::SecretHandle,
        _: &str,
        _: &CredentialAlias,
    ) -> Result<Arc<dyn haider_provider::Provider>, HaiderError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn unconfirmed_saved_account_wait_keeps_one_request_until_stop() {
    use haider_accounts::Vault as _;
    for provider_name in ["openai", "haider-code"] {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = provider(300);
        let alias = CredentialAlias::new("saved-account");
        let vault = Arc::new(haider_accounts::MemoryVault::new());
        vault
            .put(&alias, b"synthetic-key")
            .expect("fixture credential");
        let descriptor = haider_protocol::credential::CredentialDescriptor {
            credential_digest: None,
            incarnation: 0,
            alias,
            provider: provider_name.into(),
            base_url: None,
            auth_method: haider_protocol::credential::AuthMethod::ApiKey,
            identity: "synthetic saved account".into(),
            status: haider_protocol::credential::CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        };
        let factory = Arc::new(crate::accounts::AccountsProviderFactory::new(
            Arc::new(std::sync::Mutex::new(vec![descriptor])),
            crate::accounts::VaultProvision::Available(vault),
            Arc::new(SavedAccountWaitBuilder(provider.clone())),
        ));
        let manager = manager_with_factory(&hub, factory);
        let (session, run) = start_with_provider(&hub, &manager, root.path(), provider_name).await;
        state(&store, &session, is_parked).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            provider.requests().len(),
            1,
            "missing account authority cannot open another request before reset"
        );
        assert!(
            !payloads(&store, &session)
                .await
                .iter()
                .any(|p| matches!(p, EventPayload::RunResumed(_)))
        );
        hub.cancel_internal_turn(haider_core::TurnCancelCommand {
            command_id: "cancel-unconfirmed".into(),
            request_digest: "cancel-unconfirmed".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            run_id: run,
            worker_generation: store.worker_generation(),
            cancelling_event_id: EventId::new("cancel-unconfirmed"),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("stop");
        state(&store, &session, |s| *s == RunState::Cancelled).await;
        manager.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
}

pub(crate) async fn exercise_saved_account_wait(
    factory: Arc<dyn ProviderFactory>,
    provider: Arc<FakeProvider>,
    provider_name: &str,
    model: &str,
    repair: Option<(
        SqliteStoreHandle,
        String,
        haider_protocol::credential::CredentialDescriptor,
    )>,
) {
    let root = tempfile::tempdir().expect("session profile");
    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("session store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    install_declared_quota_test_catalog(&hub, &[provider_name], &[model]);
    let manager = manager_with_factory(&hub, declared_account_factory(&hub, factory));
    let (session, run) =
        start_with_model(&hub, &manager, root.path(), provider_name, None, model).await;
    state(&store, &session, is_parked).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        provider.requests().len(),
        1,
        "failed account-save receipt cannot open a second request before its usage deadline"
    );
    assert!(
        !payloads(&store, &session)
            .await
            .iter()
            .any(|p| matches!(p, EventPayload::RunResumed(_)))
    );
    if let Some((accounts_store, command, descriptor)) = repair {
        accounts_store
            .finalize_login_receipt(command, haider_store::LoginReceiptResponse { descriptor })
            .await
            .expect("later committed account repair");
        state(&store, &session, |s| *s == RunState::Done).await;
        assert_eq!(
            provider.requests().len(),
            2,
            "committed repair resumes exactly once"
        );
        assert_eq!(
            payloads(&store, &session)
                .await
                .iter()
                .filter(|p| matches!(p, EventPayload::RunResumed(_)))
                .count(),
            1
        );
    } else {
        hub.cancel_internal_turn(haider_core::TurnCancelCommand {
            command_id: "stop-saved-account-wait".into(),
            request_digest: "stop-saved-account-wait".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            run_id: run,
            worker_generation: store.worker_generation(),
            cancelling_event_id: EventId::new("stop-saved-account-wait"),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("explicit Stop");
        state(&store, &session, |s| *s == RunState::Cancelled).await;
        assert_eq!(provider.requests().len(), 1);
    }
    manager.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn alternate_account_change_keeps_live_and_recovered_usage_waits() {
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let mut store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let mut hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = provider(300);
        let factory = Arc::new(AlternateLimitFactory {
            provider: provider.clone(),
            usable: std::sync::atomic::AtomicBool::new(false),
            rotation_reported: std::sync::atomic::AtomicBool::new(false),
            decline_next: std::sync::atomic::AtomicBool::new(true),
            observed_limits: std::sync::Mutex::new(Vec::new()),
        });
        let mut manager = manager_with_factory(&hub, factory.clone());
        let (session, run) = start(&hub, &manager, root.path()).await;
        state(&store, &session, is_parked).await;
        if restart {
            manager.shutdown().await.expect("shutdown");
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
            store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
            hub =
                SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reopened hub");
            manager = manager_with_factory(&hub, factory.clone());
            factory.usable.store(true, Ordering::Release);
            recover(&store, &manager).await;
        } else {
            factory.usable.store(true, Ordering::Release);
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            while factory.decline_next.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("alternate decision revalidated");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        state(&store, &session, is_parked).await;
        assert_eq!(
            provider.requests().len(),
            1,
            "a changed alternate cannot reopen the unconfirmed account before reset"
        );
        assert!(
            !payloads(&store, &session)
                .await
                .iter()
                .any(|p| matches!(p, EventPayload::RunResumed(_)))
        );
        hub.cancel_internal_turn(haider_core::TurnCancelCommand {
            command_id: "cancel-changed-alternate".into(),
            request_digest: "cancel-changed-alternate".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            run_id: run,
            worker_generation: store.worker_generation(),
            cancelling_event_id: EventId::new("cancel-changed-alternate"),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("stop");
        state(&store, &session, |s| *s == RunState::Cancelled).await;
        manager.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
}

/// Hold a single recovery boundary while allowing subsequent turns to resolve.
struct HeldRecoveryFactory {
    provider: Arc<FakeProvider>,
    alternate: bool,
    hold: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    dropped: std::sync::atomic::AtomicBool,
}

struct RecoveryLookup<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for RecoveryLookup<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl HeldRecoveryFactory {
    async fn hold_once(&self) {
        if self.hold.swap(false, Ordering::AcqRel) {
            let _lookup = RecoveryLookup(&self.dropped);
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl ProviderFactory for HeldRecoveryFactory {
    async fn quota_account(
        &self,
        _: &SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        if !self.alternate {
            self.hold_once().await;
        }
        Ok(None)
    }

    async fn parked_account_resume_cause(
        &self,
        _: &SessionMetadataV1,
        _: &str,
        _: Option<&haider_provider::UsageLimitInfo>,
        _: Option<&haider_core::UsageMeterAccount>,
        _: Option<&haider_protocol::credential::CredentialStatus>,
    ) -> Option<haider_protocol::state::RunResumeCauseV1> {
        self.alternate
            .then_some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
    }

    async fn resolve_for_usage_resume(
        &self,
        metadata: &SessionMetadataV1,
        _: WebCapabilityDegrade,
        _: &str,
        _: &haider_provider::UsageLimitInfo,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        self.hold_once().await;
        self.resolve_for_turn(metadata).await
    }

    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await
    }
}

async fn accept_follow_up(
    hub: &SessionHub,
    manager: &WorkerManager,
    session: &SessionId,
    name: &str,
) -> RunId {
    let run = RunId::new(name);
    let accepted = hub
        .accept_internal_turn(haider_core::TurnAcceptCommand {
            command_id: format!("accept-{name}"),
            request_digest: format!("digest-{name}"),
            request_json: "{}".into(),
            session_id: session.clone(),
            worker_generation: hub.worker_generation(),
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: format!("new distinct task {name}"),
            attachments: Vec::new(),
            mode: DeliveryMode::Steer,
            queued_event_id: EventId::new(format!("queued-{name}")),
            user_event_id: EventId::new(format!("user-{name}")),
            active_event_id: EventId::new(format!("active-{name}")),
            device_id: DeviceId::new("limit-device"),
        })
        .await
        .expect("accept distinct turn");
    manager
        .handle()
        .submit(accepted)
        .await
        .expect("submit distinct turn");
    run
}

async fn end_wait_test_run(hub: &SessionHub, session: &SessionId, run: RunId) {
    let request = serde_json::json!({"session_id":session,"run_id":run,"worker_generation":hub.worker_generation()}).to_string();
    hub.cancel_internal_turn(haider_core::TurnCancelCommand {
        command_id: format!("end-{run}"),
        request_digest: blake3::hash(request.as_bytes()).to_hex().to_string(),
        request_json: request,
        session_id: session.clone(),
        run_id: run.clone(),
        worker_generation: hub.worker_generation(),
        cancelling_event_id: EventId::new(format!("ending-{run}")),
        device_id: DeviceId::new("limit-device"),
    })
    .await
    .expect("end run");
}

#[tokio::test]
async fn ended_recovery_releases_queue_with_lookup_still_pending() {
    for alternate in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let provider = provider(120);
        let first = manager(&hub, &provider);
        let (session, run) = start(&hub, &first, root.path()).await;
        state(&store, &session, is_parked).await;
        first.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
        let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
        let gate = Arc::new(HeldRecoveryFactory {
            provider: provider.clone(),
            alternate,
            hold: std::sync::atomic::AtomicBool::new(true),
            entered: tokio::sync::Notify::new(),
            dropped: std::sync::atomic::AtomicBool::new(false),
        });
        let second = manager_with_factory(&hub, gate.clone());
        recover(&store, &second).await;
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .expect("held lookup entered");
        let other = accept_follow_up(&hub, &second, &session, "unrelated-queued-run").await;
        end_wait_test_run(&hub, &session, other).await;
        state(&store, &session, |state| *state == RunState::Cancelled).await;
        assert!(
            !gate.dropped.load(Ordering::Acquire),
            "ending a different run retains recovered wait"
        );
        assert_eq!(provider.requests().len(), 1);
        end_wait_test_run(&hub, &session, run).await;
        // The lookup is never released. Ending this run must drop its future
        // and let a distinct accepted task use the session immediately.
        accept_follow_up(&hub, &second, &session, "after-ended-recovery").await;
        tokio::time::timeout(
            Duration::from_secs(3),
            state(&store, &session, |state| *state == RunState::Done),
        )
        .await
        .expect("new task starts while old lookup remains pending");
        assert!(gate.dropped.load(Ordering::Acquire));
        assert_eq!(provider.requests().len(), 2);
        assert!(
            !payloads(&store, &session)
                .await
                .iter()
                .any(|event| matches!(event, EventPayload::RunResumed(_)))
        );
        second.shutdown().await.expect("shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("close");
    }
}

struct RefusedAlternateFactory {
    provider: Arc<FakeProvider>,
    refused: tokio::sync::Notify,
}

#[async_trait]
impl ProviderFactory for RefusedAlternateFactory {
    async fn parked_account_resume_cause(
        &self,
        _: &SessionMetadataV1,
        _: &str,
        _: Option<&haider_provider::UsageLimitInfo>,
        _: Option<&haider_core::UsageMeterAccount>,
        _: Option<&haider_protocol::credential::CredentialStatus>,
    ) -> Option<haider_protocol::state::RunResumeCauseV1> {
        Some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
    }
    async fn resolve_for_usage_resume(
        &self,
        _: &SessionMetadataV1,
        _: WebCapabilityDegrade,
        _: &str,
        _: &haider_provider::UsageLimitInfo,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        self.refused.notify_one();
        Err(HaiderError::new(
            ErrorCode::CredentialLimited,
            "alternate account changed",
            true,
        ))
    }
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        LimitFactory(self.provider.clone(), false)
            .resolve_for_turn(metadata)
            .await
    }
}

#[tokio::test]
async fn recovered_alternate_retries_observe_deadline_and_task_ending() {
    for end_task in [false, true] {
        for known_reset in [false, true] {
            if !end_task && !known_reset {
                continue;
            }
            let root = tempfile::tempdir().expect("profile");
            let store = SqliteStoreHandle::open(root.path()).await.expect("store");
            let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
            let provider = provider(120);
            let first = manager(&hub, &provider);
            let (session, run) = start(&hub, &first, root.path()).await;
            state(&store, &session, is_parked).await;
            first.shutdown().await.expect("shutdown");
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
            let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
            let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("new hub");
            let lease = hub
                .acquire_worker_lease(session.clone())
                .await
                .expect("lease");
            let factory = RefusedAlternateFactory {
                provider,
                refused: tokio::sync::Notify::new(),
            };
            let until_ms =
                known_reset.then(|| unix_time_ms() + if end_task { 120_000 } else { 300 });
            let device = DeviceId::new("retry-check");
            let event_ids = EventIdGenerator::new("retry-check");
            let wait = wait_for_recovered_limit_reset(
                RecoveredLimitWaitContext {
                    store: &lease,
                    factory: &factory,
                    device_id: &device,
                    event_ids: &event_ids,
                    run_id: &run,
                    branch_id: None,
                },
                until_ms,
                None,
            );
            tokio::pin!(wait);
            tokio::select! {
                result = &mut wait => panic!("wait ended before first refusal: {result:?}"),
                () = factory.refused.notified() => {},
            }
            if end_task {
                end_wait_test_run(&hub, &session, run.clone()).await;
            }
            let resumed = tokio::time::timeout(Duration::from_secs(4), &mut wait)
                .await
                .expect("retry reaches durable state/deadline")
                .expect("settles");
            assert_eq!(resumed, !end_task);
            let resumes = payloads(&store, &session)
                .await
                .into_iter()
                .filter(|event| matches!(event, EventPayload::RunResumed(_)))
                .collect::<Vec<_>>();
            assert_eq!(resumes.len(), usize::from(!end_task));
            if !end_task {
                assert!(
                    matches!(&resumes[0], EventPayload::RunResumed(value) if value.cause == haider_protocol::state::RunResumeCauseV1::Reset)
                );
            }
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
        }
    }
}

/// Run the production account factory through durable preflight recovery. The
/// alternate's final save occurs after the waiting task has been recovered.
pub(crate) async fn exercise_confirmed_account_alternate(
    factory: Arc<dyn ProviderFactory>,
    provider: Arc<FakeProvider>,
    route: (&str, &str),
    accounts_store: SqliteStoreHandle,
    alternate: haider_protocol::credential::CredentialDescriptor,
    known_reset: bool,
    catalog: Option<crate::accounts::AccountsFacade>,
) {
    let (provider_name, model) = route;
    let root = tempfile::tempdir().expect("session profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    if let Some(catalog) = &catalog {
        hub.install_accounts(catalog.clone())
            .expect("quota catalog");
    } else {
        install_declared_quota_test_catalog(&hub, &[provider_name], &[model]);
    }
    if let Some(catalog) = &catalog {
        // Production stores account catalogs and runs in the same profile DB.
        // This fixture keeps the account service alive across a separate run-store restart.
        let key = {
            let snapshot = catalog.snapshot.lock().expect("synthetic accounts");
            let descriptor = snapshot
                .iter()
                .find(|row| row.alias == alternate.alias)
                .expect("alternate");
            haider_store::ProviderModelCacheKey::for_account(provider_name, descriptor)
        };
        let cached = accounts_store
            .provider_models(key.clone().into())
            .await
            .expect("published catalog read")
            .expect("published alternate catalog");
        store
            .put_provider_models(
                key.into(),
                cached.models_json,
                cached.etag,
                cached.fetched_at_ms,
            )
            .await
            .expect("mirror profile catalog for run-store fixture");
    }
    let first_factory = if catalog.is_some() {
        factory.clone()
    } else {
        declared_account_factory(&hub, factory.clone())
    };
    let first = manager_with_factory(&hub, first_factory);
    let (session, _) =
        start_with_model(&hub, &first, root.path(), provider_name, None, model).await;
    state(&store, &session, is_parked).await;
    assert!(
        provider.requests().is_empty(),
        "preflight wait avoids transport"
    );
    let parked = payloads(&store, &session)
        .await
        .into_iter()
        .find_map(|p| match p {
            EventPayload::RunParked(p) => Some(p),
            _ => None,
        })
        .expect("preflight park");
    assert_eq!(parked.until_ms.is_some(), known_reset);
    // Only the run store restarts. Keep the same account service, including
    // the fake transport's observation of the original serving account.
    let accounts = hub
        .accounts()
        .expect("accounts")
        .expect("installed service");
    first.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("recovered hub");
    hub.install_accounts(accounts)
        .expect("recovered quota catalog");
    let second_factory = if catalog.is_some() {
        factory.clone()
    } else {
        declared_account_factory(&hub, factory.clone())
    };
    let second = manager_with_factory(&hub, second_factory);
    recover(&store, &second).await;
    accounts_store
        .finalize_account_add_receipt(
            "save-C".into(),
            haider_store::AccountAddReceiptResponse {
                descriptor: alternate.clone(),
            },
        )
        .await
        .expect("confirmed alternate repair");
    let settled = tokio::time::timeout(
        Duration::from_secs(4),
        state(&store, &session, |s| *s == RunState::Done),
    )
    .await;
    if settled.is_err()
        && let Some(catalog) = &catalog
    {
        let view = catalog.management.read().expect("diagnostic account view");
        println!(
            "SAVED-CATALOG-DIAG raw={:?}",
            catalog.management.catalog_inventory(provider_name)
        );
        for descriptor in view
            .descriptors
            .iter()
            .filter(|row| row.provider == provider_name)
        {
            println!(
                "SAVED-CATALOG-DIAG descriptor={descriptor:?} cache_key={:?}",
                haider_store::ProviderModelCacheKey::for_account(provider_name, descriptor)
            );
        }
        for summary in view
            .providers
            .iter()
            .filter(|row| row.provider == provider_name)
        {
            println!("SAVED-CATALOG-DIAG summary={summary:?}");
        }
    }
    assert!(
        settled.is_ok(),
        "confirmed alternate resumes recovered wait: {settled:?}; events={:?}",
        payloads(&store, &session).await
    );
    let events = payloads(&store, &session).await;
    assert_eq!(
        events
            .iter()
            .filter(|p| matches!(p, EventPayload::RunResumed(_)))
            .count(),
        1
    );
    assert!(events.iter().any(|p| matches!(p, EventPayload::RunResumed(p) if p.cause == haider_protocol::state::RunResumeCauseV1::AccountRotated)));
    assert!(
        events
            .iter()
            .any(|p| matches!(p, EventPayload::Rotation(p) if p.to == alternate.alias))
    );
    assert_eq!(provider.requests().len(), 1);
    assert_saved_alternate_route_publication(factory, provider_name, model).await;
    second.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn recovered_explicit_provider_selection_keeps_priority_at_the_reset_deadline() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let provider = provider(120);
    let first = manager(&hub, &provider);
    let (session, run) = start(&hub, &first, root.path()).await;
    state(&store, &session, is_parked).await;
    first.shutdown().await.expect("shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("lease");
    let selection = (
        "previous-provider".into(),
        "previous-account".into(),
        None,
        "weekly".into(),
        false,
    );
    assert!(
        wait_for_recovered_limit_reset(
            RecoveredLimitWaitContext {
                store: &lease,
                factory: &LimitFactory(provider, false),
                device_id: &DeviceId::new("selected-provider"),
                event_ids: &EventIdGenerator::new("selected-provider"),
                run_id: &run,
                branch_id: None,
            },
            Some(0),
            Some(&selection)
        )
        .await
        .expect("resume selected provider")
    );
    assert!(payloads(&store, &session).await.iter().any(|event| matches!(event,
        EventPayload::RunResumed(value) if value.cause == haider_protocol::state::RunResumeCauseV1::Switch)));
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("close");
}

/// Exercise the production request-boundary resolver with the real saved-account
/// factory used by each matrix row, after that factory admitted the alternate.
pub(crate) async fn assert_saved_alternate_route_publication(
    factory: Arc<dyn ProviderFactory>,
    provider: &str,
    model: &str,
) {
    use haider_core::ProviderRebindResolver as _;
    let root = tempfile::tempdir().expect("route profile");
    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
        .await
        .expect("route hub");
    let session = SessionId::new("matrix-live-route");
    hub.create_internal_session(haider_core::SessionCreateCommand {
        model_catalog_key: None,
        resolved_model: None,
        command_id: "matrix-route-create".into(),
        request_digest: "matrix-route-create".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: "/tmp".into(),
        provider: provider.into(),
        model: model.into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: "test".into(),
        event_id: EventId::new("matrix-route-create"),
        device_id: DeviceId::new("matrix-route"),
    })
    .await
    .expect("create route session");
    let run = RunId::new("matrix-route-run");
    hub.accept_internal_turn(haider_core::TurnAcceptCommand {
        command_id: "matrix-route-accept".into(),
        request_digest: "matrix-route-accept".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        worker_generation: store.worker_generation(),
        run_id: run.clone(),
        agent_id: None,
        branch_id: None,
        text: "route publication fixture".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new("matrix-route-queued"),
        user_event_id: EventId::new("matrix-route-user"),
        active_event_id: EventId::new("matrix-route-active"),
        device_id: DeviceId::new("matrix-route"),
    })
    .await
    .expect("accept route fixture run");
    hub.bind_lockdown_turn(
        &session,
        &run,
        provider,
        crate::auto_hermetic::ProviderLockdownPolicy::Full,
    )
    .expect("bind");
    hub.activate_lockdown_turn(&session, &run)
        .expect("activate");
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("lease");
    let metadata = lease
        .session_metadata()
        .await
        .expect("metadata")
        .expect("typed");
    lease
        .commit_resolved_route(&metadata, Some("waiting-B"))
        .await
        .expect("primary route");
    let metadata = lease
        .session_metadata()
        .await
        .expect("metadata")
        .expect("typed");
    let pin = haider_protocol::session::RunOutputPairPinnedV1 {
        model_catalog_key: None,
        resolved_model: None,
        route_snapshot: Some(haider_protocol::session::RunOutputRouteSnapshotV1::capture(
            &metadata,
        )),
        provider: metadata.provider.clone(),
        model: metadata.model.clone(),
        max_tokens: metadata.max_tokens,
        source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
            metadata.max_tokens_source,
            metadata.max_tokens,
        ),
        provider_route: haider_protocol::session::RunOutputProviderRouteV1::capture(&metadata),
    };
    append_payloads(
        &lease,
        &DeviceId::new("matrix-route"),
        &run,
        None,
        &EventIdGenerator::new("matrix-route-pin"),
        vec![
            EventPayload::RunState(RunState::Thinking),
            pin.to_event(&run).expect("pin"),
        ],
    )
    .await
    .expect("admitted run boundary");
    let resolver = provider_rebind::DaemonProviderRebindResolver::new(
        lease.clone(),
        run.clone(),
        factory,
        metadata,
        WebCapabilityDegrade::default(),
    );
    hub.rebind_session_provider(haider_store::SessionProviderRebindCommand {
        max_tokens: 4096,
        max_tokens_source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::Derived,
        clamped: None,
        active_output_budget: None,
        command_id: "matrix-route-rebind".into(),
        request_digest: "matrix-route-rebind".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        worker_generation: store.worker_generation(),
        provider: provider.into(),
        base_url: None,
        account: None,
        event_id: EventId::new("matrix-route-rebind"),
        device_id: DeviceId::new("matrix-route"),
    })
    .await
    .expect("unpinned route selection");
    let target = resolver
        .refresh(model, "{}")
        .await
        .expect("live refresh")
        .expect("target");
    let saved = lease
        .session_metadata()
        .await
        .expect("metadata")
        .expect("typed");
    assert_eq!(
        target.account.as_ref().map(|a| a.as_str()),
        Some("healthy-C")
    );
    assert_eq!(
        saved.resolved_route_alias.as_deref(),
        Some("healthy-C"),
        "saved-account factory must publish its actual alternate before returning the target"
    );
    assert!(saved.selection_epoch.is_some());
    assert!(target.model.is_none());
    assert!(
        saved.account_alias.is_none(),
        "route publication cannot pin a saved account"
    );
    drop(resolver);
    drop(lease);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

/// Exercise the same restart admission used by the session supervisor.
pub(crate) async fn resume_quota_choice_test(
    store: &HubStoreHandle,
    run: &RunId,
    selection: &(String, String, Option<String>, String, bool),
) -> bool {
    resume_quota_choice_with_factory(
        store,
        run,
        selection,
        &LimitFactory(Arc::new(FakeProvider::new(Vec::new())), false),
    )
    .await
    .expect("quota reset admission")
}

pub(crate) async fn resume_quota_choice_with_factory(
    store: &HubStoreHandle,
    run: &RunId,
    selection: &(String, String, Option<String>, String, bool),
    factory: &dyn ProviderFactory,
) -> Result<bool, HaiderError> {
    wait_for_recovered_limit_reset(
        RecoveredLimitWaitContext {
            store,
            factory,
            device_id: &DeviceId::new("quota-choice"),
            event_ids: &EventIdGenerator::new("quota-reset"),
            run_id: run,
            branch_id: None,
        },
        Some(0),
        Some(selection),
    )
    .await
}
