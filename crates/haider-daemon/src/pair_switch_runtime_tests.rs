#![allow(clippy::expect_used)]

//! Runtime laws for provider-agnostic model selection (F1): the committed
//! pair is what the NEXT logical turn — and every child spawned from it —
//! resolves through. Two recording fake providers make the landing provider
//! an asserted fact, not an inference.

use crate::accounts::ConnectionTransport;
use crate::session_hub::{
    FrameSendError, FrameSink, SessionHub, SessionHubConfig, SessionHubError,
};
use crate::worker::{
    BrokerToolFactory, ProviderFactory, ResolvedTurnProvider, WorkerDependencies, WorkerManager,
};
use haider_core::{
    EventIdGenerator, ProviderAttemptDecision, ProviderAttemptResolver, ProviderPairSwitch,
    ProviderPairSwitchCause, ProviderPairSwitchCommitter, ProviderPairSwitchTarget,
    ProviderRouteCommitter, QueueConsumeCommand, QueuePromoteCommand, ResolvedProviderAttempt,
    SessionCreateCommand, SessionSelectEffortCommand, SessionSelectEffortOutcome,
    SessionSelectFastCommand, SessionSelectFastOutcome, SessionSelectModelCommand,
    SessionSelectModelOutcome, SqliteStoreHandle, StoreHandle, TurnAcceptCommand,
    TurnAdmissionDisposition,
};
use haider_protocol::DeliveryMode;
use haider_protocol::EventPayload;
use haider_protocol::cache::{CacheEpochTransitionReason, CacheEpochTransitionV1};
use haider_protocol::context::ContextFootprint;
use haider_protocol::credential::{RotationCause, RotationEvent};
use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::{CredentialAlias, DeviceId, EventId, RunId, SessionId};
use haider_protocol::item::{ItemEvent, TurnItem};
use haider_protocol::provider::{Block, FinishReason, Usage, UsageSource};
use haider_protocol::session::{
    EffortSelected, FastModeSelected, ModelSelected, SessionMetadataV1,
};
use haider_protocol::state::RunState;
use haider_provider::{FakeProvider, FakeStep, ProviderError};
use haider_rpc::{
    AttachMode, Capability, CommandId, ModelInventoryAuthorityWire, ProviderApiFamilyWire,
    ProviderAvailabilityWire, ProviderSummaryWire, ProviderTrustWire, RequestBody, RequestId,
    ResponseBody, WireFrame,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, timeout};

/// A compaction promotion updates the route committer's pair and epoch before
/// the promoted model's credential rotates in the same turn.
#[tokio::test]
async fn rotation_after_compaction_promotion_records_the_promoted_route() {
    let world = PairSwitchWorld::boot(
        "promotion-rotation",
        Arc::new(FakeProvider::new(text_turn("a"))),
        Arc::new(FakeProvider::new(text_turn("b"))),
    )
    .await;
    let run = RunId::new("promotion-rotation-run");
    world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "promotion-rotation-accept".into(),
            request_digest: "promotion-rotation-accept".into(),
            request_json: "{}".into(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: "promote then rotate".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("promotion-queued"),
            user_event_id: EventId::new("promotion-user"),
            active_event_id: EventId::new("promotion-active"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("admit promoted run");
    let lease = world
        .hub
        .acquire_worker_lease(world.session_id.clone())
        .await
        .expect("lease");
    let selection = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed");
    let run_epoch = selection.selection_epoch;
    let pin = haider_protocol::session::RunOutputPairPinnedV1 {
        resolved_model: None,
        model_catalog_key: None,
        provider: selection.provider.clone(),
        model: selection.model.clone(),
        max_tokens: selection.max_tokens,
        source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::Derived,
        provider_route: haider_protocol::session::RunOutputProviderRouteV1::capture(&selection),
        route_snapshot: Some(haider_protocol::session::RunOutputRouteSnapshotV1::capture(
            &selection,
        )),
    };
    super::append_payloads(
        &lease,
        &world.device_id,
        &run,
        None,
        &EventIdGenerator::new("promotion-start"),
        vec![
            pin.to_event(&run).expect("pin"),
            EventPayload::RunState(RunState::Thinking),
        ],
    )
    .await
    .expect("pin admitted run");
    let shared = Arc::new(tokio::sync::Mutex::new(selection));
    let route = super::DaemonProviderRouteCommitter {
        store: lease.clone(),
        run_id: RunId::new("promotion-rotation-run"),
        selection: Arc::clone(&shared),
    };
    let pair = super::DaemonProviderPairSwitchCommitter {
        store: lease.clone(),
        branch_id: None,
        device_id: world.device_id.clone(),
        event_ids: Arc::new(EventIdGenerator::new("promotion-route-test")),
        turn_selection: shared,
    };
    let promoted_epoch = pair
        .commit(&ProviderPairSwitch {
            run_id: RunId::new("promotion-rotation-run"),
            switch_ordinal: 0,
            source_rebind_seq: 0,
            target_account: "promoted-account".into(),
            from_provider: "fake-a".into(),
            from_model: "model-a".into(),
            to_provider: "fake-b".into(),
            to_model: "model-b".into(),
            cause: ProviderPairSwitchCause::CompactionGuard,
            model_catalog_key: None,
            output_budget: None,
        })
        .await
        .expect("promotion commit");
    // Core journals this fact after the automatic selection commit. Its own
    // request epoch remains the one captured before the first provider call.
    super::append_payloads(&lease, &world.device_id, &run, None, &EventIdGenerator::new("promotion-switch"),
        vec![EventPayload::Item(ItemEvent::Completed {
            item_id: haider_protocol::ids::ItemId::new("promotion-switch"),
            item: TurnItem::Extension { kind: "provider_pair_switch_v1".into(), data: serde_json::json!({
                "from_provider": "fake-a", "from_model": "model-a", "to_provider": "fake-b", "to_model": "model-b", "resolved_alias": "promoted-account"
            }) },
        })]).await.expect("record active pair switch");
    let mut before_rotation = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed");
    world
        .hub
        .run_output_pair(&world.session_id, &run)
        .await
        .expect("pair")
        .expect("run")
        .restore_route(&mut before_rotation)
        .expect("complete switch snapshot");
    assert_eq!(
        before_rotation.selection_epoch, run_epoch,
        "the automatic switch preserves request provenance"
    );
    assert_eq!(
        before_rotation.resolved_route_alias.as_deref(),
        Some("promoted-account")
    );
    assert!(before_rotation.resolved_route_seen);
    let rotated_epoch = route
        .commit(
            "fake-b",
            "model-b",
            &CredentialAlias::new("promoted-rotated-account"),
        )
        .await
        .expect("rotation commit");
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed");
    assert_eq!(
        (metadata.provider.as_str(), metadata.model.as_str()),
        ("fake-b", "model-b")
    );
    assert_eq!(
        metadata.resolved_route_alias, None,
        "the next-turn epoch cannot receive the older run's resolution"
    );
    assert!(
        rotated_epoch > promoted_epoch,
        "the actual account rotation owns a fresh epoch"
    );
    let pair = world
        .hub
        .run_output_pair(&world.session_id, &run)
        .await
        .expect("run pair")
        .expect("pinned");
    let mut recovered = metadata.clone();
    pair.restore_route(&mut recovered)
        .expect("complete run route");
    assert_eq!(
        (pair.provider.as_str(), pair.model.as_str()),
        ("fake-b", "model-b")
    );
    assert_eq!(recovered.selection_epoch, Some(rotated_epoch));
    assert_eq!(
        recovered.resolved_route_alias.as_deref(),
        Some("promoted-rotated-account")
    );
    world.shutdown().await;
}

#[derive(Default)]
struct GraphSelectionSink(Mutex<Vec<WireFrame>>);

impl FrameSink for GraphSelectionSink {
    fn try_send(&self, frame: WireFrame) -> Result<(), FrameSendError> {
        self.0.lock().expect("graph sink lock").push(frame);
        Ok(())
    }
}

fn graph_response(sink: &GraphSelectionSink, request_id: &str) -> Option<haider_rpc::ResponseBody> {
    sink.0
        .lock()
        .expect("graph sink frames")
        .iter()
        .find_map(|frame| match frame {
            WireFrame::Response {
                request_id: found,
                body,
            } if found.as_str() == request_id => Some(body.clone()),
            _ => None,
        })
}

/// Routes each turn to the fake registered for `metadata.provider` — the
/// injected analog of per-provider adapters, echoing the R6 contract
/// (`provider_name` mirrors the session metadata).
struct RoutingProviderFactory {
    providers: HashMap<String, Arc<FakeProvider>>,
    cache_reconciliations: Arc<Mutex<Vec<(SessionId, String)>>>,
    cache_reconciliation_pause: Arc<Mutex<Option<Arc<CacheReconciliationPause>>>>,
    fallback_enabled: bool,
    rotation_enabled: bool,
}

#[derive(Debug)]
struct RuntimeRotationResolver {
    target: Arc<FakeProvider>,
}

#[async_trait::async_trait]
impl ProviderAttemptResolver for RuntimeRotationResolver {
    async fn resolve(
        &self,
        current_account: &CredentialAlias,
        _error: &ProviderError,
    ) -> Result<ProviderAttemptDecision, HaiderError> {
        let to = CredentialAlias::new("fake-a-account-b");
        Ok(ProviderAttemptDecision::Rotate(ResolvedProviderAttempt {
            provider: Arc::clone(&self.target) as Arc<dyn haider_provider::Provider>,
            account: to.clone(),
            account_incarnation: Some(2),
            quota_account: None,
            rotation: RotationEvent {
                provider: "fake-a".into(),
                from: current_account.clone(),
                to,
                cause: RotationCause::Error,
            },
        }))
    }
}

#[derive(Default)]
struct CacheReconciliationPause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Debug)]
struct RuntimeFallbackResolver {
    target: Arc<FakeProvider>,
}

#[async_trait::async_trait]
impl ProviderAttemptResolver for RuntimeFallbackResolver {
    async fn resolve(
        &self,
        _current_account: &CredentialAlias,
        _error: &ProviderError,
    ) -> Result<ProviderAttemptDecision, HaiderError> {
        // Pins the rotation-exhausted entry point: current-provider account
        // resolution has no alternate and core must consult fallback next.
        Ok(ProviderAttemptDecision::Stop)
    }

    async fn resolve_fallback(
        &self,
        _current_account: &CredentialAlias,
        _error: &ProviderError,
    ) -> Result<ProviderAttemptDecision, HaiderError> {
        Ok(ProviderAttemptDecision::Switch(ProviderPairSwitchTarget {
            provider: Arc::clone(&self.target) as Arc<dyn haider_provider::Provider>,
            account: CredentialAlias::new("fake-b-account"),
            account_incarnation: Some(2),
            quota_account: None,
            provider_name: "fake-b".into(),
            model_catalog_key: None,
            output_budget: None,
            model: "model-b".into(),
            context_window: None,
            cached_input_is_subset: true,
            provider_request_state: Default::default(),
            auth_scope: "api_key".into(),
            attempt_resolver: None,
            cause: ProviderPairSwitchCause::FallbackChain,
        }))
    }
}

#[async_trait::async_trait]
impl ProviderFactory for RoutingProviderFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let provider = self.providers.get(&metadata.provider).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::ProviderError,
                format!("no injected fake for provider {}", metadata.provider),
                false,
            )
        })?;
        let attempt_resolver = if self.rotation_enabled && metadata.provider == "fake-a" {
            Some(Arc::new(RuntimeRotationResolver {
                target: Arc::clone(self.providers.get("fake-b").expect("rotation target")),
            }) as Arc<dyn ProviderAttemptResolver>)
        } else {
            (self.fallback_enabled && metadata.provider == "fake-a").then(|| {
                Arc::new(RuntimeFallbackResolver {
                    target: Arc::clone(
                        self.providers
                            .get("fake-b")
                            .expect("fallback target is registered"),
                    ),
                }) as Arc<dyn ProviderAttemptResolver>
            })
        };
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: Arc::clone(provider) as Arc<dyn haider_provider::Provider>,
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: None,
            account_alias: attempt_resolver
                .as_ref()
                .map(|_| "fake-a-account".to_owned()),
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver,
            compaction_promotion: None,
        })
    }

    async fn reconcile_cache_scope(&self, session_id: &SessionId, provider: &str) {
        self.cache_reconciliations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((session_id.clone(), provider.to_owned()));
        let pause = self
            .cache_reconciliation_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.release.notified().await;
        }
    }
}

struct PairSwitchWorld {
    store: SqliteStoreHandle,
    hub: SessionHub,
    manager: WorkerManager,
    session_id: SessionId,
    device_id: DeviceId,
    cache_reconciliations: Arc<Mutex<Vec<(SessionId, String)>>>,
    cache_reconciliation_pause: Arc<Mutex<Option<Arc<CacheReconciliationPause>>>>,
}

impl PairSwitchWorld {
    /// Store + hub + manager with fakes `fake-a`/`fake-b` creatable, and one
    /// session created on the (`fake-a`, `model-a`) pair.
    async fn boot(prefix: &str, fake_a: Arc<FakeProvider>, fake_b: Arc<FakeProvider>) -> Self {
        Self::boot_with_fallback(prefix, fake_a, fake_b, false).await
    }

    async fn boot_with_catalog(
        prefix: &str,
        fake_a: Arc<FakeProvider>,
        fake_b: Arc<FakeProvider>,
        providers: Vec<ProviderSummaryWire>,
    ) -> Self {
        let world = Self::boot(prefix, fake_a, fake_b).await;
        world
            .hub
            .install_accounts(crate::accounts::AccountsFacade {
                login: None,
                oauth: None,
                snapshot: Arc::new(Mutex::new(Vec::new())),
                management: crate::accounts::ManagementSnapshot::new(1, Vec::new(), providers),
                vault_supported: false,
                discovery_disabled: true,
                device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
                vault: None,
                sources: Arc::new(Mutex::new(Vec::new())),
            })
            .expect("install fixture model catalog");
        world
    }

    async fn boot_with_fallback(
        prefix: &str,
        fake_a: Arc<FakeProvider>,
        fake_b: Arc<FakeProvider>,
        fallback_enabled: bool,
    ) -> Self {
        Self::boot_with_attempt_mode(prefix, fake_a, fake_b, fallback_enabled, false).await
    }

    async fn boot_with_rotation(
        prefix: &str,
        fake_a: Arc<FakeProvider>,
        fake_b: Arc<FakeProvider>,
    ) -> Self {
        Self::boot_with_attempt_mode(prefix, fake_a, fake_b, false, true).await
    }

    async fn boot_with_attempt_mode(
        prefix: &str,
        fake_a: Arc<FakeProvider>,
        fake_b: Arc<FakeProvider>,
        fallback_enabled: bool,
        rotation_enabled: bool,
    ) -> Self {
        let root = tempfile::tempdir().expect("temp profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        // Leak the tempdir handle so the profile outlives this constructor;
        // the OS reclaims the tree, matching sibling runtime tests' lifetime.
        std::mem::forget(root);
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        hub.install_creatable_providers(BTreeSet::from(["fake-a".to_owned(), "fake-b".to_owned()]))
            .expect("install creatable providers");
        let cache_reconciliations = Arc::new(Mutex::new(Vec::new()));
        let cache_reconciliation_pause = Arc::new(Mutex::new(None));
        let manager = WorkerManager::start(
            hub.clone(),
            WorkerDependencies {
                diagnostics: None,
                provider_factory: Arc::new(RoutingProviderFactory {
                    providers: HashMap::from([
                        ("fake-a".to_owned(), fake_a),
                        ("fake-b".to_owned(), fake_b),
                    ]),
                    cache_reconciliations: Arc::clone(&cache_reconciliations),
                    cache_reconciliation_pause: Arc::clone(&cache_reconciliation_pause),
                    fallback_enabled,
                    rotation_enabled,
                }),
                // Pair-switch scripts explicitly include delegation; retain
                // its declaration across provider changes.
                tool_factory: crate::worker::DaemonDependencies::default()
                    .with_tool_exposure(Some(vec!["spawn_subagent".into()]))
                    .tool_factory,
                delegation: None,
                web_search: None,
            },
            false,
        );
        hub.install_worker_manager(manager.handle())
            .expect("install manager");
        let session_id = SessionId::new(format!("{prefix}-session"));
        let device_id = DeviceId::new(format!("{prefix}-device"));
        let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
            .expect("canonical cwd")
            .to_string_lossy()
            .into_owned();
        hub.create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-{prefix}"),
            request_digest: format!("create-{prefix}-digest"),
            request_json: format!(r#"{{"session":"{prefix}"}}"#),
            session_id: session_id.clone(),
            cwd,
            provider: "fake-a".into(),
            model_catalog_key: None,
            model: "model-a".into(),
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new(format!("created-{prefix}")),
            device_id: device_id.clone(),
        })
        .await
        .expect("create session");
        Self {
            store,
            hub,
            manager,
            session_id,
            device_id,
            cache_reconciliations,
            cache_reconciliation_pause,
        }
    }

    async fn run_turn(&self, label: &str, text: &str) -> RunId {
        let (run_id, disposition) = self.submit_turn(label, text, DeliveryMode::Steer).await;
        assert_eq!(disposition, TurnAdmissionDisposition::Started);
        self.await_done(&run_id).await;
        run_id
    }

    /// Accepts + hands the turn to the manager WITHOUT asserting the
    /// disposition or awaiting the terminal — the compaction-window laws
    /// need to observe `Queued` admissions that only run later.
    async fn submit_turn(
        &self,
        label: &str,
        text: &str,
        mode: DeliveryMode,
    ) -> (RunId, TurnAdmissionDisposition) {
        let run_id = RunId::new(format!("{label}-run"));
        let accepted = self
            .hub
            .accept_internal_turn(TurnAcceptCommand {
                command_id: format!("submit-{label}"),
                request_digest: format!("submit-{label}-digest"),
                request_json: format!(r#"{{"turn":"{label}"}}"#),
                session_id: self.session_id.clone(),
                worker_generation: self.store.worker_generation(),
                run_id: run_id.clone(),
                agent_id: None,
                branch_id: None,
                text: text.into(),
                attachments: Vec::new(),
                mode,
                queued_event_id: EventId::new(format!("{label}-queued")),
                user_event_id: EventId::new(format!("{label}-user")),
                active_event_id: EventId::new(format!("{label}-active")),
                device_id: self.device_id.clone(),
            })
            .await
            .expect("accept turn");
        let disposition = accepted.disposition;
        self.manager
            .handle()
            .submit(accepted)
            .await
            .expect("submit turn");
        (run_id, disposition)
    }

    /// Kicks off manual compaction on a background task (bounded Busy retry
    /// through the post-Done settle window), then waits until the journal
    /// actually says `Compacting` so callers act INSIDE the window.
    async fn start_compaction_and_await_window(
        &self,
        command_id: &str,
    ) -> tokio::task::JoinHandle<()> {
        let manager = self.manager.handle();
        let session_id = self.session_id.clone();
        let generation = self.store.worker_generation();
        let command = command_id.to_owned();
        let handle = tokio::spawn(async move {
            let mut attempt = 0;
            loop {
                match manager
                    .compact(session_id.clone(), command.clone(), generation, None)
                    .await
                {
                    Ok(_) => break,
                    Err(error) if error.code == ErrorCode::Busy && attempt < 40 => {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("manual compaction failed: {error:?}"),
                }
            }
        });
        timeout(Duration::from_secs(10), async {
            loop {
                if self
                    .latest_run_states()
                    .await
                    .iter()
                    .any(|(_, state)| matches!(state, RunState::Compacting))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("compaction window opens (journal says Compacting)");
        handle
    }

    /// Latest committed `RunState` per run, in journal order.
    async fn latest_run_states(&self) -> Vec<(RunId, RunState)> {
        let mut latest: Vec<(RunId, RunState)> = Vec::new();
        for event in self
            .store
            .read(&self.session_id, 0, 2048)
            .await
            .expect("read journal")
        {
            let (Some(run_id), Ok(EventPayload::RunState(state))) =
                (event.run_id.clone(), event.payload.decode_event())
            else {
                continue;
            };
            if let Some(slot) = latest.iter_mut().find(|(id, _)| id == &run_id) {
                slot.1 = state;
            } else {
                latest.push((run_id, state));
            }
        }
        latest
    }

    async fn await_done(&self, run_id: &RunId) {
        let settled = timeout(Duration::from_secs(10), async {
            loop {
                let events = self
                    .store
                    .read(&self.session_id, 0, 1024)
                    .await
                    .expect("read journal");
                if events.iter().any(|event| {
                    event.run_id.as_ref() == Some(run_id)
                        && event.payload.decode_event().is_ok_and(|payload| {
                            matches!(payload, EventPayload::RunState(RunState::Done))
                        })
                }) {
                    break;
                }
                if let Some(event) = events.iter().find(|event| event.run_id.as_ref() == Some(run_id) && event.payload.decode_event().is_ok_and(|payload| matches!(payload, EventPayload::RunState(ref state) if state.is_terminal()))) {
                    panic!("run terminated before Done: {event:?}; journal={events:?}");
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        if settled.is_err() {
            let events = self
                .store
                .read(&self.session_id, 0, 1024)
                .await
                .expect("timeout journal");
            panic!("run reaches Done: {settled:?}; journal={events:?}");
        }
    }

    async fn await_run_state(&self, run_id: &RunId, expected: RunState) {
        timeout(Duration::from_secs(10), async {
            loop {
                if self
                    .latest_run_states()
                    .await
                    .iter()
                    .any(|(candidate, state)| candidate == run_id && state == &expected)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run reaches expected state");
    }

    /// The RESOLVED (`fake-b`, `model-b`) selection command with a stable
    /// receipt identity.
    fn select_command(&self, command_id: &str) -> SessionSelectModelCommand {
        self.select_command_at_generation(command_id, self.store.worker_generation())
    }

    /// The same selection command pinned to an explicit worker generation —
    /// the request JSON and digest carry the same generation the command
    /// claims, so identity validation observes the fence, not a digest
    /// mismatch.
    fn select_command_at_generation(
        &self,
        command_id: &str,
        worker_generation: u64,
    ) -> SessionSelectModelCommand {
        let request_json = serde_json::json!({
            "session_id": self.session_id,
            "worker_generation": worker_generation,
            "model": "model-b",
            "provider": "fake-b",
        })
        .to_string();
        SessionSelectModelCommand {
            command_id: command_id.to_owned(),
            request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
            request_json,
            session_id: self.session_id.clone(),
            worker_generation,
            provider: "fake-b".into(),
            model_catalog_key: None,
            model: "model-b".into(),
            expected_pair: None,
            quota_wait: None,
            automatic_run: None,
            account_alias: None,
            output_budget: None,
            event_id: EventId::new(format!("{command_id}-event")),
            device_id: self.device_id.clone(),
        }
    }

    /// A RESOLVED effort selection command with a stable receipt identity
    /// (G3 — the select_command twin).
    fn effort_command(&self, command_id: &str, effort: Option<&str>) -> SessionSelectEffortCommand {
        let effort = effort.map(str::to_owned);
        let worker_generation = self.store.worker_generation();
        let request_json = serde_json::json!({
            "session_id": self.session_id,
            "worker_generation": worker_generation,
            "effort": effort,
        })
        .to_string();
        SessionSelectEffortCommand {
            command_id: command_id.to_owned(),
            request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
            request_json,
            session_id: self.session_id.clone(),
            worker_generation,
            effort,
            event_id: EventId::new(format!("{command_id}-event")),
            device_id: self.device_id.clone(),
        }
    }

    /// A VALIDATED fast-mode toggle command with a stable receipt identity.
    fn fast_command(&self, command_id: &str, enabled: bool) -> SessionSelectFastCommand {
        let worker_generation = self.store.worker_generation();
        let request_json = serde_json::json!({
            "session_id": self.session_id,
            "worker_generation": worker_generation,
            "enabled": enabled,
        })
        .to_string();
        SessionSelectFastCommand {
            command_id: command_id.to_owned(),
            request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
            request_json,
            session_id: self.session_id.clone(),
            worker_generation,
            enabled,
            event_id: EventId::new(format!("{command_id}-event")),
            device_id: self.device_id.clone(),
        }
    }

    async fn shutdown(self) {
        self.manager.shutdown().await.expect("manager shutdown");
        self.hub.shutdown().await.expect("hub shutdown");
        self.store.close().await.expect("store close");
    }
}

fn text_turn(text: &str) -> Vec<FakeStep> {
    vec![
        FakeStep::EmitText { text: text.into() },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]
}

fn model_summary(provider: &str, models: &[&str]) -> ProviderSummaryWire {
    ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiResponses,
        endpoint: None,
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        model_details: Vec::new(),
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: ModelInventoryAuthorityWire::Authoritative,
        auth_methods: Vec::new(),
        availability: ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: models.first().map(|model| (*model).to_owned()),
        enabled: true,
        trust: ProviderTrustWire::Full,
    }
}

#[tokio::test]
async fn selected_child_pair_reapplies_parent_budget_and_plain_child_inherits_it() {
    use haider_protocol::output_budget::{SessionOutputBudgetSourceV1, SessionOutputBudgetV1};
    let fake_a = Arc::new(FakeProvider::new(Vec::new()));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let mut destination = model_summary("fake-b", &["model-b"]);
    destination.model_details = vec![
        serde_json::from_value(serde_json::json!({
            "name":"model-b", "context_window":1_048_576,
            "max_output_tokens":8192, "max_output_tokens_source":"declared"
        }))
        .expect("declared model detail"),
    ];
    let world = PairSwitchWorld::boot_with_catalog(
        "child-output-budget",
        fake_a,
        fake_b,
        vec![model_summary("fake-a", &["model-a"]), destination],
    )
    .await;
    let delegation = crate::delegation::DelegationHandle::new(world.hub.clone());
    let request: haider_tools::SpawnSubagent = serde_json::from_value(serde_json::json!({
        "task":"check budget", "prompt":"report", "model":"model-b", "provider":"fake-b"
    }))
    .expect("selected child request");
    let plain: haider_tools::SpawnSubagent = serde_json::from_value(serde_json::json!({
        "task":"inherit budget", "prompt":"report"
    }))
    .expect("plain child request");
    for (ordinal, source, parent_tokens, child_tokens) in [
        (
            1,
            SessionOutputBudgetSourceV1::UserSet { requested: 20_000 },
            20_000,
            8_192,
        ),
        (2, SessionOutputBudgetSourceV1::Derived, 30_000, 8_192),
    ] {
        let mut command = world.select_command(&format!("child-budget-{ordinal}"));
        command.provider = "fake-a".into();
        command.model = "model-a".into();
        command.output_budget = Some(SessionOutputBudgetV1 {
            max_tokens: parent_tokens,
            source,
            clamped: None,
        });
        command.request_json = serde_json::json!({
            "session_id": world.session_id, "worker_generation": world.store.worker_generation(),
            "provider":"fake-a", "model":"model-a", "max_tokens":parent_tokens,
        })
        .to_string();
        command.request_digest = blake3::hash(command.request_json.as_bytes())
            .to_hex()
            .to_string();
        world
            .hub
            .select_session_model(command)
            .await
            .expect("set parent budget");
        let parent = world
            .store
            .session_metadata(&world.session_id)
            .await
            .expect("parent metadata")
            .expect("typed parent");
        let selected = delegation
            .resolve_child_metadata(&parent, &request)
            .expect("resolve")
            .expect("valid destination");
        assert_eq!(
            (selected.provider.as_str(), selected.model.as_str()),
            ("fake-b", "model-b")
        );
        assert_eq!(selected.max_tokens, child_tokens);
        assert_eq!(selected.max_tokens_source, Some(source));
        let inherited = delegation
            .resolve_child_metadata(&parent, &plain)
            .expect("resolve")
            .expect("inherit current pair");
        assert_eq!(inherited.max_tokens, parent_tokens);
        assert_eq!(inherited.max_tokens_source, Some(source));
    }
    world.shutdown().await;
}

/// Native admission leaves the pair unfixed until pickup. A queued selection
/// must survive a later rebind, ordinary next-turn selection and child spawn.
#[tokio::test]
async fn native_queued_pickup_rebind_and_child_use_one_durable_pair() {
    for model_change in [false, true] {
        for provider_change in [false, true] {
            assert_native_pickup_pair(model_change, provider_change, false, 6000).await;
        }
    }
}

#[tokio::test]
async fn native_pickup_pin_is_visible_before_the_first_provider_request() {
    for model_change in [false, true] {
        for provider_change in [false, true] {
            assert_native_pickup_pair(model_change, provider_change, true, 6000).await;
        }
    }
    for headless in [false, true] {
        assert_prebound_route_survives_next_turn_selection(headless).await;
    }
}

async fn assert_prebound_route_survives_next_turn_selection(headless: bool) {
    use haider_protocol::output_budget::{SessionOutputBudgetSourceV1, SessionOutputBudgetV1};
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitText {
            text: "done".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let world = PairSwitchWorld::boot(
        "prebound-route",
        provider.clone(),
        Arc::new(FakeProvider::new(Vec::new())),
    )
    .await;
    let mut selected = world.select_command("prebound-budget");
    selected.provider = "fake-a".into();
    selected.model = "model-a".into();
    selected.output_budget = Some(SessionOutputBudgetV1 {
        max_tokens: 20000,
        source: SessionOutputBudgetSourceV1::UserSet { requested: 20000 },
        clamped: None,
    });
    selected.request_json = serde_json::json!({
        "session_id":world.session_id, "worker_generation":world.store.worker_generation(),
        "provider":"fake-a", "model":"model-a", "max_tokens":20000,
    })
    .to_string();
    selected.request_digest = blake3::hash(selected.request_json.as_bytes())
        .to_hex()
        .to_string();
    world
        .hub
        .select_session_model(selected)
        .await
        .expect("initial budget");
    world
        .hub
        .rebind_session_provider(haider_store::SessionProviderRebindCommand {
            command_id: "prebound-route".into(),
            request_digest: "prebound-route-digest".into(),
            request_json: "{}".into(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            provider: "fake-a".into(),
            base_url: Some("http://127.0.0.1:31701/v1".into()),
            account: Some("fake-a-account".into()),
            max_tokens: 20000,
            max_tokens_source: SessionOutputBudgetSourceV1::UserSet { requested: 20000 },
            clamped: None,
            active_output_budget: None,
            event_id: EventId::new("prebound-route-event"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("explicit route before admission");
    let request = if headless {
        serde_json::json!({"headless": {
            "provider":"fake-a", "model":"model-a", "max_output_tokens":20000,
            "fast":false, "permission_overrides":{}, "budget":{},
        }})
    } else {
        serde_json::json!({})
    };
    let run_id = RunId::new("prebound-run");
    let accepted = world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "prebound-admit".into(),
            request_digest: "prebound-admit-digest".into(),
            request_json: request.to_string(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: run_id.clone(),
            agent_id: None,
            branch_id: None,
            text: "report".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("prebound-queued"),
            user_event_id: EventId::new("prebound-user"),
            active_event_id: EventId::new("prebound-active"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("admit native or headless run");
    world
        .manager
        .handle()
        .submit(accepted)
        .await
        .expect("pickup");
    world.await_done(&run_id).await;
    assert_eq!(provider.requests()[0].max_tokens, 20000);
    let mut selected = world.select_command("prebound-next-turn");
    selected.output_budget = Some(SessionOutputBudgetV1 {
        max_tokens: 6000,
        source: SessionOutputBudgetSourceV1::UserSet { requested: 6000 },
        clamped: None,
    });
    selected.request_json = serde_json::json!({
        "session_id":world.session_id, "worker_generation":world.store.worker_generation(),
        "provider":"fake-b", "model":"model-b", "max_tokens":6000,
    })
    .to_string();
    selected.request_digest = blake3::hash(selected.request_json.as_bytes())
        .to_hex()
        .to_string();
    world
        .hub
        .select_session_model(selected)
        .await
        .expect("next-turn selection");
    let mut next_turn = world
        .hub
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed metadata");
    assert_eq!(next_turn.provider_rebind_id, None);
    let pinned = world
        .hub
        .run_output_pair(&world.session_id, &run_id)
        .await
        .expect("run record")
        .expect("pinned pair");
    assert!(pinned.durably_pinned);
    assert_eq!(
        (
            pinned.provider.as_str(),
            pinned.model.as_str(),
            pinned.max_tokens
        ),
        ("fake-a", "model-a", 20000)
    );
    pinned
        .restore_route(&mut next_turn)
        .expect("complete run route");
    assert_eq!(
        next_turn.provider_rebind_id.as_deref(),
        Some("prebound-route")
    );
    assert_eq!(
        next_turn.provider_base_url.as_deref(),
        Some("http://127.0.0.1:31701/v1")
    );
    assert_eq!(next_turn.account_alias.as_deref(), Some("fake-a-account"));
    world.shutdown().await;
}

#[tokio::test]
async fn running_child_inherits_the_rebound_active_clamp() {
    assert_native_pickup_pair(false, false, false, 20000).await;
}

async fn assert_native_pickup_pair(
    model_change: bool,
    provider_change: bool,
    pause_startup: bool,
    pickup_budget: u64,
) {
    use haider_protocol::output_budget::{SessionOutputBudgetSourceV1, SessionOutputBudgetV1};
    let spawn = vec![
        FakeStep::Delay { ms: 1500 },
        FakeStep::EmitToolCall {
            call_id: "native-child".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"inherit pickup pair", "prompt":"report"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
    ];
    let first_request_on_b = pause_startup || provider_change;
    let fake_a = Arc::new(FakeProvider::new(if first_request_on_b {
        Vec::new()
    } else {
        spawn.clone()
    }));
    let mut rebound = if first_request_on_b {
        spawn
    } else {
        Vec::new()
    };
    rebound.extend([
        FakeStep::EmitText {
            text: "child report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "native-child".into(),
        },
        FakeStep::EmitText {
            text: "parent done".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]);
    let fake_b = Arc::new(FakeProvider::new(rebound));
    let profiles = ["fake-a", "fake-b"]
        .into_iter()
        .map(|provider| {
            let mut profile = model_summary(provider, &["model-a", "model-b"]);
            profile.model_details = [
                ("model-a", if provider == "fake-a" { 30000 } else { 8192 }),
                ("model-b", 30000),
            ]
            .into_iter()
            .map(|(model, max)| {
                serde_json::from_value(serde_json::json!({"name":model, "context_window":1048576,
                "max_output_tokens":max, "max_output_tokens_source":"declared"}))
                .expect("catalog row")
            })
            .collect();
            profile
        })
        .collect();
    let world = PairSwitchWorld::boot("native-pickup", fake_a.clone(), fake_b.clone()).await;
    let descriptors = ["fake-a", "fake-b"]
        .into_iter()
        .map(
            |provider| haider_protocol::credential::CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,
                alias: CredentialAlias::new(format!("{provider}-account")),
                provider: provider.into(),
                base_url: None,
                auth_method: haider_protocol::credential::AuthMethod::ApiKey,
                identity: "synthetic recording fake".into(),
                status: haider_protocol::credential::CredentialStatus::Ok,
                active: true,
                label: None,
                account_identity: None,
                created_at_ms: None,
            },
        )
        .collect::<Vec<_>>();
    world
        .hub
        .install_accounts(crate::accounts::AccountsFacade {
            login: None,
            oauth: None,
            snapshot: Arc::new(Mutex::new(descriptors.clone())),
            management: crate::accounts::ManagementSnapshot::new(1, descriptors, profiles),
            vault_supported: false,
            discovery_disabled: true,
            device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
            vault: None,
            sources: Arc::new(Mutex::new(Vec::new())),
        })
        .expect("synthetic Full recording adapters");
    let select = |id: &str, provider: &str, model: &str, max_tokens| {
        let mut command = world.select_command(id);
        command.provider = provider.into();
        command.model = model.into();
        command.request_json = serde_json::json!({
            "session_id": world.session_id, "worker_generation": world.store.worker_generation(),
            "provider": provider, "model": model, "max_tokens": max_tokens,
        })
        .to_string();
        command.request_digest = blake3::hash(command.request_json.as_bytes())
            .to_hex()
            .to_string();
        command.output_budget = Some(SessionOutputBudgetV1 {
            max_tokens,
            source: SessionOutputBudgetSourceV1::UserSet {
                requested: max_tokens,
            },
            clamped: None,
        });
        command
    };
    world
        .hub
        .select_session_model(select("admission", "fake-a", "model-a", 20000))
        .await
        .expect("admission budget");
    world
        .hub
        .rebind_session_provider(haider_store::SessionProviderRebindCommand {
            command_id: "pickup-route".into(),
            request_digest: "pickup-route-digest".into(),
            request_json: "{}".into(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            provider: "fake-a".into(),
            base_url: Some("http://127.0.0.1:31701/v1".into()),
            account: Some("fake-a-account".into()),
            max_tokens: 20000,
            max_tokens_source: SessionOutputBudgetSourceV1::UserSet { requested: 20000 },
            clamped: None,
            active_output_budget: None,
            event_id: EventId::new("pickup-route-event"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("synthetic pickup endpoint and account");
    let run_id = RunId::new("native-pickup-run");
    let accepted = world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "native-admit".into(),
            request_digest: "native-admit-digest".into(),
            request_json: "{}".into(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: run_id.clone(),
            agent_id: None,
            branch_id: None,
            text: "delegate".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("native-queued"),
            user_event_id: EventId::new("native-user"),
            active_event_id: EventId::new("native-active"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("admission before pickup");
    let model = if model_change { "model-b" } else { "model-a" };
    let pickup_provider = if provider_change { "fake-b" } else { "fake-a" };
    world
        .hub
        .select_session_model(select("pickup", pickup_provider, model, pickup_budget))
        .await
        .expect("selection while queued");
    let pause = pause_startup.then(|| Arc::new(CacheReconciliationPause::default()));
    *world.cache_reconciliation_pause.lock().expect("pause slot") = pause.clone();
    world
        .manager
        .handle()
        .submit(accepted)
        .await
        .expect("pickup");
    if let Some(pause) = pause.as_ref() {
        timeout(Duration::from_secs(10), pause.reached.notified())
            .await
            .expect("pickup before first request");
        assert!(fake_a.requests().is_empty());
        assert!(fake_b.requests().is_empty());
    } else {
        let first = if provider_change { &fake_b } else { &fake_a };
        timeout(Duration::from_secs(10), async {
            while first.requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first request");
        assert_eq!(
            (
                first.requests()[0].model.as_str(),
                first.requests()[0].max_tokens
            ),
            (model, pickup_budget)
        );
    }
    let pin = world
        .hub
        .active_run_output_pair(&world.session_id)
        .await
        .expect("active pair")
        .expect("picked up run");
    assert_eq!(
        (pin.provider.as_str(), pin.model.as_str(), pin.max_tokens),
        (pickup_provider, model, pickup_budget)
    );
    // This ordinary selection belongs to the next turn, including in the
    // pickup-to-first-request gap. It must not replace the new durable pin.
    world
        .hub
        .select_session_model(select("next-turn", "fake-a", "model-a", 20000))
        .await
        .expect("next-turn budget");
    let rebound_budget = pickup_budget.min(if model_change { 30000 } else { 8192 });
    let expected_source = SessionOutputBudgetSourceV1::UserSet {
        requested: pickup_budget,
    };
    let expected_clamp = (rebound_budget < pickup_budget).then_some(
        haider_protocol::output_budget::OutputBudgetClampV1 {
            requested: pickup_budget,
            max_output_tokens: rebound_budget,
        },
    );
    let sink = Arc::new(GraphSelectionSink::default());
    let connection = world
        .hub
        .open_connection(
            BTreeSet::from([Capability::View, Capability::Control]),
            sink.clone(),
            ConnectionTransport::LocalSameUid,
        )
        .expect("connection");
    connection
        .request(
            RequestId::new("native-attach"),
            RequestBody::SessionAttach {
                session_id: world.session_id.clone(),
                after_seq: 0,
                mode: AttachMode::Control,
                sealed_replay: false,
            },
        )
        .await
        .expect("attach");
    let request = RequestBody::SessionProviderRebind {
        command_id: CommandId::new("native-rebind-command"),
        session_id: world.session_id.clone(),
        worker_generation: world.store.worker_generation(),
        provider: "fake-b".into(),
        base_url: None,
        account: None,
    };
    connection
        .request(RequestId::new("native-rebind"), request.clone())
        .await
        .expect("rebind");
    let response = graph_response(&sink, "native-rebind").expect("response");
    let ResponseBody::SessionProviderRebind {
        active_output_budget: Some(active),
        ..
    } = &response
    else {
        panic!("rebind: {response:?}");
    };
    assert_eq!(
        (
            active.model.as_str(),
            active.budget.max_tokens,
            active.budget.source,
            active.budget.clamped
        ),
        (model, rebound_budget, expected_source, expected_clamp)
    );
    connection
        .request(RequestId::new("native-replay"), request)
        .await
        .expect("receipt replay");
    assert_eq!(
        graph_response(&sink, "native-replay"),
        Some(response.clone())
    );
    world
        .hub
        .select_session_model(select("after-rebind", "fake-a", "model-a", 20000))
        .await
        .expect("later selection remains for the next turn");
    if let Some(pause) = pause {
        *world
            .cache_reconciliation_pause
            .lock()
            .expect("clear startup pause") = None;
        pause.release.notify_one();
    }
    world.await_done(&run_id).await;
    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("journal");
    for event in &events {
        if matches!(event.payload.decode_event(), Ok(EventPayload::Item(ItemEvent::Completed {
            item: TurnItem::Extension { kind, .. }, ..
        })) if kind == haider_protocol::session::RunOutputPairPinnedV1::KIND || kind == "run_worker_pickup_v1")
        {
            assert!(!event.render.ui);
            assert_eq!(event.render.prompt, PromptRender::Omit);
        }
    }
    let fact = events
        .iter()
        .filter_map(|event| {
            haider_protocol::session::SessionProviderRebound::from_payload_value(&event.payload)
        })
        .next_back()
        .expect("rebind fact");
    assert_eq!(fact.active_output_budget.as_ref(), Some(active));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.payload.decode_event(),
        Ok(EventPayload::Item(ItemEvent::Completed { item:TurnItem::Extension { kind, .. }, .. }))
        if kind == haider_protocol::session::RunOutputPairPinnedV1::KIND))
            .count(),
        1
    );
    let child = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => manifest.coordinates.and_then(|c| {
                c.get("child_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(SessionId::new)
            }),
            _ => None,
        })
        .expect("spawned child");
    let child = world
        .hub
        .session_metadata(&child)
        .await
        .expect("child metadata")
        .expect("typed child");
    assert_eq!(
        (
            child.provider.as_str(),
            child.model.as_str(),
            child.max_tokens,
            child.max_tokens_source
        ),
        ("fake-b", model, rebound_budget, Some(expected_source))
    );
    // A child on the same provider inherits the running turn's rebound route,
    // even after the session has selected a different provider for its next turn.
    assert_eq!(child.provider_base_url, None);
    assert_eq!(child.account_alias, None);
    assert_eq!(
        child.provider_rebind_id.as_deref(),
        Some("native-rebind-command")
    );
    let requests = fake_b.requests();
    assert_eq!(requests.len(), if first_request_on_b { 3 } else { 2 });
    assert!(
        requests
            .iter()
            .all(|request| request.max_tokens == rebound_budget && request.model == model)
    );
    drop(connection);
    world.shutdown().await;
}

/// A selection made while the headless parent is running queues the next
/// turn. The child spawned by that request keeps its admitted budget.
#[tokio::test]
async fn running_parent_spawns_child_with_active_budget_after_queued_selection() {
    for startup_selection in [false, true] {
        assert_running_parent_child_budget(startup_selection).await;
    }
}

async fn assert_running_parent_child_budget(startup_selection: bool) {
    use haider_protocol::output_budget::{SessionOutputBudgetSourceV1, SessionOutputBudgetV1};
    let fake_a = Arc::new(FakeProvider::new(if startup_selection {
        Vec::new()
    } else {
        vec![
            FakeStep::Delay { ms: 1_500 },
            FakeStep::EmitToolCall {
                call_id: "active-budget-spawn".into(),
                name: "spawn_subagent".into(),
                args: serde_json::json!({"task":"inherit active budget","prompt":"report"}),
            },
            FakeStep::Finish {
                reason: FinishReason::ToolUse,
            },
            FakeStep::EmitText {
                text: "child report".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
            FakeStep::ExpectToolResult {
                call_id: "active-budget-spawn".into(),
            },
            FakeStep::EmitText {
                text: "parent finished".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]
    }));
    let fake_b = Arc::new(FakeProvider::new(if startup_selection {
        vec![
            FakeStep::EmitText {
                text: "child report".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]
    } else {
        Vec::new()
    }));
    let profiles = [("fake-a", "model-a"), ("fake-b", "model-b")]
        .into_iter()
        .map(|(provider, model)| {
            let mut profile = model_summary(provider, &[model]);
            profile.model_details = vec![
                serde_json::from_value(serde_json::json!({
                    "name":model, "context_window":1_048_576,
                    "max_output_tokens":30_000, "max_output_tokens_source":"declared"
                }))
                .expect("child budget catalog row"),
            ];
            profile
        })
        .collect();
    let world = PairSwitchWorld::boot_with_catalog(
        "active-child-budget",
        fake_a.clone(),
        fake_b.clone(),
        profiles,
    )
    .await;
    let mut active = world.select_command("active-parent-budget");
    active.provider = "fake-a".into();
    active.model = "model-a".into();
    active.request_json = serde_json::json!({
        "session_id": world.session_id,
        "worker_generation": world.store.worker_generation(),
        "model": "model-a",
        "provider": "fake-a",
        "max_tokens": 20_000,
    })
    .to_string();
    active.request_digest = blake3::hash(active.request_json.as_bytes())
        .to_hex()
        .to_string();
    active.output_budget = Some(SessionOutputBudgetV1 {
        max_tokens: 20_000,
        source: SessionOutputBudgetSourceV1::UserSet { requested: 20_000 },
        clamped: None,
    });
    world
        .hub
        .select_session_model(active)
        .await
        .expect("pin parent budget");
    let mut deferred = None;
    let (run_id, disposition) = if startup_selection {
        let run_id = RunId::new("active-parent-run");
        let accepted = world
            .hub
            .accept_internal_turn(TurnAcceptCommand {
                command_id: "active-parent-accept".into(),
                request_digest: "active-parent-accept-digest".into(),
                request_json: "{}".into(),
                session_id: world.session_id.clone(),
                worker_generation: world.store.worker_generation(),
                run_id: run_id.clone(),
                agent_id: None,
                branch_id: None,
                text: "delegate".into(),
                attachments: Vec::new(),
                mode: DeliveryMode::Steer,
                queued_event_id: EventId::new("active-parent-queued"),
                user_event_id: EventId::new("active-parent-user"),
                active_event_id: EventId::new("active-parent-active"),
                device_id: world.device_id.clone(),
            })
            .await
            .expect("accept before queued selection");
        let mut configured = world
            .store
            .read(&world.session_id, 0, 32)
            .await
            .expect("admission journal")
            .into_iter()
            .find(|event| {
                event.run_id.as_ref() == Some(&run_id)
                    && matches!(
                        event.payload.decode_event(),
                        Ok(EventPayload::RunState(RunState::Queued))
                    )
            })
            .expect("queued admission");
        let spec: haider_protocol::headless::HeadlessRunSpecV1 =
            serde_json::from_value(serde_json::json!({
                "provider":"fake-a", "model":"model-a", "max_output_tokens":20_000,
                "fast":false, "permission_overrides":{}, "budget":{},
                "agent_spawn":{"task":"inherit active budget", "prompt":"report", "provider":"fake-b", "model":"model-b"}
            }))
            .expect("accepted headless spec");
        configured.seq = 0;
        configured.event_id = EventId::new("active-parent-configured");
        configured.payload =
            haider_protocol::headless::HeadlessRunEventPayload::HeadlessRunConfigured(spec)
                .to_payload_value()
                .expect("headless config payload")
                .into();
        StoreHandle::append(&world.store, &mut [configured])
            .await
            .expect("durable headless spec before worker pickup");
        let disposition = accepted.disposition;
        deferred = Some(accepted);
        (run_id, disposition)
    } else {
        world
            .submit_turn("active-parent", "delegate", DeliveryMode::Steer)
            .await
    };
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    if !startup_selection {
        timeout(Duration::from_secs(10), async {
            while fake_a.requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active provider request");
    }
    let mut queued = world.select_command("queued-next-budget");
    queued.request_json = serde_json::json!({
        "session_id": world.session_id,
        "worker_generation": world.store.worker_generation(),
        "model": "model-b",
        "provider": "fake-b",
        "max_tokens": 6_000,
    })
    .to_string();
    queued.request_digest = blake3::hash(queued.request_json.as_bytes())
        .to_hex()
        .to_string();
    queued.output_budget = Some(SessionOutputBudgetV1 {
        max_tokens: 6_000,
        source: SessionOutputBudgetSourceV1::UserSet { requested: 6_000 },
        clamped: None,
    });
    let SessionSelectModelOutcome::Committed { selected, .. } = world
        .hub
        .select_session_model(queued)
        .await
        .expect("queue next turn budget")
    else {
        panic!("queued selection must commit");
    };
    if let Some(accepted) = deferred {
        world
            .manager
            .handle()
            .submit(accepted)
            .await
            .expect("worker pickup after queued selection");
    }
    world.await_done(&run_id).await;
    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("parent journal");
    let (spawn_seq, manifest) = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => Some((event.seq, manifest)),
            _ => None,
        })
        .expect("child spawn");
    assert!(
        selected.selected_seq < spawn_seq,
        "the queued budget must commit before the active run spawns its child"
    );
    let child_id = manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("child_session_id"))
        .and_then(serde_json::Value::as_str)
        .expect("child session id");
    let child = world
        .store
        .session_metadata(&SessionId::new(child_id))
        .await
        .expect("child metadata")
        .expect("typed child");
    assert_eq!(child.max_tokens, 20_000);
    assert_eq!(
        child.max_tokens_source,
        Some(SessionOutputBudgetSourceV1::UserSet { requested: 20_000 })
    );
    if startup_selection {
        assert_eq!(
            (child.provider.as_str(), child.model.as_str()),
            ("fake-b", "model-b")
        );
        timeout(Duration::from_secs(10), async {
            while fake_b.requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("spawned child provider request");
        assert_eq!(fake_b.requests()[0].max_tokens, 20_000);
    } else {
        assert_eq!(
            (child.provider.as_str(), child.model.as_str()),
            ("fake-a", "model-a")
        );
    }
    assert_eq!(
        world
            .store
            .session_metadata(&world.session_id)
            .await
            .expect("parent metadata")
            .expect("typed parent")
            .max_tokens,
        6_000
    );
    world.shutdown().await;
}

/// ITEM #3 strand regression: `start_turn` must resolve the immutable Loom
/// revision named by GraphPinned, not the registry's newer current row.
#[tokio::test]
async fn pinned_loom_workflow_runs_its_next_turn_after_registry_edit() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "retained-workflow-green".into(),
            name: "graph_evidence".into(),
            args: serde_json::json!({
                "node": "STEP",
                "verdict": "green",
                "detail": "retained workflow revision completed"
            }),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "retained-workflow-green".into(),
        },
        FakeStep::EmitText {
            text: "retained revision ran".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let world = PairSwitchWorld::boot(
        "retained-workflow-edit",
        Arc::clone(&fake_a),
        Arc::new(FakeProvider::new(Vec::new())),
    )
    .await;
    let first_registration = world
        .store
        .loom_register_workflow("runtime-retained: A -> A\nstep \"one\" :cmd".into())
        .await
        .expect("register rev 1");
    let first = world
        .store
        .loom_workflow("runtime-retained".into())
        .await
        .expect("read rev 1")
        .expect("rev 1 exists");
    let first_digest = haider_protocol::graph::graph_template_digest(&first.template);

    let sink = Arc::new(GraphSelectionSink::default());
    let connection = world
        .hub
        .open_connection(
            BTreeSet::from([Capability::View, Capability::Control]),
            sink.clone(),
            ConnectionTransport::LocalSameUid,
        )
        .expect("graph control connection");
    connection
        .request(
            RequestId::new("retained-workflow-attach"),
            RequestBody::SessionAttach {
                session_id: world.session_id.clone(),
                after_seq: 0,
                mode: AttachMode::Control,
                sealed_replay: false,
            },
        )
        .await
        .expect("attach graph control");
    connection
        .request(
            RequestId::new("retained-workflow-pin"),
            RequestBody::GraphPin {
                command_id: CommandId::new("retained-workflow-pin-command"),
                session_id: world.session_id.clone(),
                worker_generation: world.store.worker_generation(),
                template: "runtime-retained".into(),
                expected_digest: Some(first_digest.clone()),
            },
        )
        .await
        .expect("fenced graph pin routes");
    let Some(ResponseBody::GraphPin { digest, .. }) =
        graph_response(&sink, "retained-workflow-pin")
    else {
        panic!("rev 1 graph pin succeeds")
    };
    assert_eq!(digest, first_digest);

    let revised = world
        .store
        .loom_register_workflow_cas(
            "runtime-retained: A -> A\nstep \"two\" :cmd".into(),
            haider_protocol::loom::LoomRevisionExpectation {
                rev: first_registration.rev,
                digest: Some(first_registration.digest),
            },
        )
        .await
        .expect("register rev 2");
    let haider_core::LoomRegistryMutation::Applied { value: revised, .. } = revised else {
        panic!("current workflow expectation cannot conflict");
    };
    assert_eq!(revised.rev, 2);

    world
        .run_turn(
            "retained-workflow-next-turn",
            "continue the pinned workflow",
        )
        .await;
    let requests = fake_a.requests();
    assert_eq!(
        requests.len(),
        2,
        "the retained workflow must complete its evidence tool round-trip"
    );
    let first_request_text = requests[0]
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::Text { text } => Some(text.to_owned_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        first_request_text.contains("loom runtime-retained rev 1")
            && first_request_text.contains("step \"one\"")
            && !first_request_text.contains("step \"two\""),
        "the next turn must execute the exact retained rev 1 bytes: {first_request_text}"
    );

    connection.close().await.expect("connection closes");
    world.shutdown().await;
}

/// An ordinary RPC create stays unpinned; an in-turn account rotation then
/// advances only that session's route epoch and finishes on the alternate.
#[tokio::test]
async fn rpc_created_unpinned_session_can_rotate_and_commit_its_route_epoch() {
    let first = Arc::new(FakeProvider::new(vec![FakeStep::Error {
        kind: haider_provider::ProviderErrorKind::Authentication,
        message: "first account failed authentication".into(),
        retry_after_ms: None,
    }]));
    let alternate = Arc::new(FakeProvider::new(text_turn("alternate account answered")));
    let mut world = PairSwitchWorld::boot_with_rotation(
        "rpc-rotation-runtime",
        Arc::clone(&first),
        Arc::clone(&alternate),
    )
    .await;
    let archived = world.session_id.clone();
    let sink = Arc::new(GraphSelectionSink::default());
    let connection = world
        .hub
        .open_connection(
            BTreeSet::from([Capability::Control, Capability::View]),
            Arc::clone(&sink) as Arc<dyn FrameSink>,
            ConnectionTransport::LocalSameUid,
        )
        .expect("local RPC connection");
    connection
        .request(
            RequestId::new("rpc-rotation-create"),
            RequestBody::SessionCreateWithPermissionOverrides {
                command_id: CommandId::new("rpc-rotation-create-command"),
                cwd: std::fs::canonicalize(std::env::current_dir().expect("cwd"))
                    .expect("canonical cwd")
                    .to_string_lossy()
                    .into_owned(),
                provider: "fake-a".into(),
                model: "model-a".into(),
                max_tokens: 4_096,
                permission_overrides: None,
                workspace_allocation: None,
                cache_policy: None,
                interaction_mode: Default::default(),
                ssh_scope: None,
                account_alias: None,
                resolve_provider: false,
                resolve_model: false,
                effort: None,
                fast: None,
                expected_catalog_key: None,
            },
        )
        .await
        .expect("RPC create");
    let ResponseBody::SessionCreate {
        session_id,
        metadata: created,
        ..
    } = graph_response(&sink, "rpc-rotation-create").expect("create response")
    else {
        panic!("unexpected create response")
    };
    assert_eq!(created.account_alias, None);
    assert_eq!(created.selection_epoch, Some(0));
    world.session_id = session_id;
    let (run_id, disposition) = world
        .submit_turn(
            "rpc-rotation-turn",
            "rotate and answer",
            DeliveryMode::Steer,
        )
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    let terminal = timeout(Duration::from_secs(10), async {
        loop {
            if let Some((_, state)) = world
                .latest_run_states()
                .await
                .into_iter()
                .find(|(candidate, _)| candidate == &run_id)
                && matches!(
                    state,
                    RunState::Done | RunState::Errored | RunState::Cancelled
                )
            {
                break state;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let journal = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("journal");
    assert!(
        matches!(terminal, Ok(RunState::Done)),
        "rotation did not finish ({terminal:?}): {:?}",
        journal
            .iter()
            .map(|event| event.payload.decode_event())
            .collect::<Vec<_>>()
    );
    assert_eq!(first.requests().len(), 1);
    assert_eq!(alternate.requests().len(), 1);
    let committed = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("session");
    assert_eq!(committed.account_alias, None, "rotation must not pin");
    assert_eq!(
        committed.resolved_route_alias.as_deref(),
        Some("fake-a-account-b")
    );
    assert!(committed.selection_epoch.unwrap_or(0) > 0);
    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("journal");
    assert!(events.iter().any(|event| {
        ModelSelected::from_payload_value(&event.payload).is_some_and(|fact| {
            fact.provider == "fake-a"
                && fact.model == "model-a"
                && fact.selection_epoch == committed.selection_epoch
        })
    }));
    assert!(events.iter().any(|event| {
        event.payload.decode_event().is_ok_and(|payload| {
            matches!(
                payload,
                EventPayload::Rotation(RotationEvent {
                    cause: RotationCause::Error,
                    ..
                })
            )
        })
    }));
    assert_eq!(
        world
            .store
            .session_metadata(&archived)
            .await
            .expect("archived metadata")
            .expect("archived row")
            .selection_epoch,
        Some(0),
        "an unrelated session is untouched"
    );
    connection.close().await.expect("connection closes");
    world.shutdown().await;
}

/// A global default change is lazy: sessions which already served a turn
/// retain their own recorded route and epoch until they serve again.
#[tokio::test]
async fn global_account_switch_does_not_advance_served_sessions() {
    let mut steps = text_turn("first session answered");
    steps.extend(text_turn("second session answered"));
    let fake_a = Arc::new(FakeProvider::new(steps));
    let fake_b = Arc::new(FakeProvider::new(text_turn("unused")));
    let mut world = PairSwitchWorld::boot("switch-served", fake_a, fake_b).await;
    let first = world.session_id.clone();
    world.run_turn("switch-served-first", "hello first").await;

    let second = SessionId::new("switch-served-second-session");
    world
        .hub
        .create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: "switch-served-second-create".into(),
            request_digest: "switch-served-second-digest".into(),
            request_json: "{}".into(),
            session_id: second.clone(),
            cwd: std::fs::canonicalize(std::env::current_dir().expect("cwd"))
                .expect("canonical cwd")
                .to_string_lossy()
                .into_owned(),
            provider: "fake-a".into(),
            model: "model-a".into(),
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new("switch-served-second-created"),
            device_id: world.device_id.clone(),
            model_catalog_key: None,
        })
        .await
        .expect("second session created");
    world.session_id = second.clone();
    world.run_turn("switch-served-second", "hello second").await;

    let mut before_rows = Vec::new();
    for id in [first.clone(), second.clone()] {
        let metadata = world
            .store
            .session_metadata(&id)
            .await
            .expect("metadata read")
            .expect("typed metadata");
        let head = world.store.latest_seq(&id).await.expect("journal head");
        assert!(metadata.resolved_route_seen, "{id} served a turn");
        before_rows.push((id, metadata, head));
    }

    let old = haider_protocol::credential::CredentialDescriptor {
        alias: CredentialAlias::new("old-fake"),
        provider: "fake-a".into(),
        base_url: None,
        auth_method: haider_protocol::credential::AuthMethod::ApiKey,
        identity: "synthetic old".into(),
        status: haider_protocol::credential::CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
        incarnation: 0,
        credential_digest: None,
    };
    let new = haider_protocol::credential::CredentialDescriptor {
        alias: CredentialAlias::new("new-fake"),
        active: false,
        ..old.clone()
    };
    let (login, mut queued) = tokio::sync::mpsc::channel(1);
    world
        .hub
        .install_accounts(crate::accounts::AccountsFacade {
            login: Some(login),
            oauth: None,
            snapshot: Arc::new(Mutex::new(vec![old.clone(), new.clone()])),
            management: crate::accounts::ManagementSnapshot::new(
                0,
                vec![old, new],
                vec![model_summary("fake-a", &["model-a"])],
            ),
            vault_supported: false,
            discovery_disabled: true,
            device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(false),
            sources: Arc::new(Mutex::new(Vec::new())),
            vault: None,
        })
        .expect("accounts installed");
    let sink = Arc::new(GraphSelectionSink::default());
    let connection = world
        .hub
        .open_connection(
            BTreeSet::from([Capability::Control]),
            sink,
            ConnectionTransport::LocalSameUid,
        )
        .expect("switch connection");
    connection
        .request(
            RequestId::new("switch-served-request"),
            RequestBody::AccountSetActive {
                command_id: CommandId::new("switch-served-command"),
                alias: "new-fake".into(),
                confirm_new_epoch: true,
            },
        )
        .await
        .expect("switch preflight");
    assert!(matches!(
        queued.try_recv(),
        Ok(crate::accounts::AccountCommand::SetActive(_))
    ));
    for (id, metadata, head) in before_rows {
        assert_eq!(
            world
                .store
                .session_metadata(&id)
                .await
                .expect("metadata after"),
            Some(metadata),
            "global switch must leave {id}'s route and epoch untouched"
        );
        assert_eq!(world.store.latest_seq(&id).await.expect("head after"), head);
    }
    drop(connection);
    world.shutdown().await;
}

/// An explicit selection can land after a turn started but before its first
/// provider attempt rotates. The old turn may finish on the alternate; its
/// route commit must leave the newer selection's metadata alone.
#[tokio::test]
async fn rotation_after_midturn_model_selection_finishes_without_overwriting_route() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::Delay { ms: 500 },
        FakeStep::Error {
            kind: haider_provider::ProviderErrorKind::Authentication,
            message: "old account rejected".into(),
            retry_after_ms: None,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("rotated turn completed")));
    let world = PairSwitchWorld::boot_with_rotation(
        "midturn-rotation-selection",
        Arc::clone(&fake_a),
        Arc::clone(&fake_b),
    )
    .await;
    let (run_id, disposition) = world
        .submit_turn(
            "midturn-rotation-selection-turn",
            "hello",
            DeliveryMode::Steer,
        )
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    timeout(Duration::from_secs(5), async {
        while fake_a.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first provider request started");
    let SessionSelectModelOutcome::Committed { selected, .. } = world
        .store
        .select_session_model(world.select_command("midturn-rotation-explicit"))
        .await
        .expect("explicit model selection")
    else {
        panic!("new selection must commit");
    };
    world.await_run_state(&run_id, RunState::Done).await;
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed metadata");
    assert_eq!(
        (&*metadata.provider, &*metadata.model),
        ("fake-b", "model-b")
    );
    assert_eq!(metadata.selection_epoch, Some(selected.selected_seq));
    assert_ne!(
        metadata.resolved_route_alias.as_deref(),
        Some("fake-a-account-b")
    );
    assert_eq!(
        fake_b.requests().len(),
        1,
        "rotated attempt served the turn"
    );
    world.shutdown().await;
}

/// LAW: an authentication wall with no within-provider alternate commits the
/// exact receipted pair-selection transaction, surfaces both the cold epoch
/// and human-readable hop reason, and finishes the SAME run on provider B.
///
/// MUTATION CHECK: return the original Stop, store-direct the metadata edit,
/// omit either extension, or defer provider B until the next turn. Expected
/// failure: the run/receipt/fact/request assertions below fail independently.
#[tokio::test]
async fn fallback_chain_switch_is_durable_visible_and_finishes_the_same_turn() {
    let fake_a = Arc::new(FakeProvider::new(vec![FakeStep::Error {
        kind: haider_provider::ProviderErrorKind::Authentication,
        message: "provider A auth wall".into(),
        retry_after_ms: None,
    }]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("same turn answer from b")));
    let world = PairSwitchWorld::boot_with_fallback(
        "fallback-runtime",
        fake_a.clone(),
        fake_b.clone(),
        true,
    )
    .await;

    let run_id = world
        .run_turn("fallback-runtime-turn", "survive provider A")
        .await;
    assert_eq!(fake_a.requests().len(), 1);
    assert_eq!(fake_b.requests().len(), 1, "same run continues on B");
    assert_eq!(fake_b.requests()[0].model, "model-b");

    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(
        (metadata.provider.as_str(), metadata.model.as_str()),
        ("fake-b", "model-b")
    );
    assert_eq!(metadata.account_alias, None, "fallback must stay unpinned");
    assert!(metadata.selection_epoch.unwrap_or(0) > 0);

    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("journal");
    let branch_id = events
        .iter()
        .find(|event| event.run_id.as_ref() == Some(&run_id))
        .expect("run-scoped journal")
        .branch_id
        .clone();
    let request_json = serde_json::json!({
        "automatic": true,
        "session_id": world.session_id,
        "run_id": run_id,
        "branch_id": branch_id,
        "switch_ordinal": 0,
        "source_rebind_seq": 0,
        "target_account": "fake-b-account",
        "worker_generation": world.store.worker_generation(),
        "from_provider": "fake-a",
        "from_model": "model-a",
        "provider": "fake-b",
        "model": "model-b",
        "cause": "fallback_chain",
    })
    .to_string();
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    let command_id = format!(
        "automatic-pair-switch-{}",
        request_digest.get(..24).expect("digest prefix")
    );
    let refusal = world
        .store
        .provider_command_selection(
            command_id.clone(),
            world.session_id.clone(),
            "fake-b".into(),
            false,
        )
        .await
        .expect_err("automatic switch cannot become a provider command");
    assert_eq!(refusal.code, ErrorCode::InvalidArgument);
    let receipt = world
        .store
        .session_select_model_receipt(command_id, request_digest, request_json)
        .await
        .expect("receipt lookup")
        .expect("automatic selection receipt");
    assert_eq!(
        (receipt.provider.as_str(), receipt.model.as_str()),
        ("fake-b", "model-b")
    );

    assert!(events.iter().any(|event| {
        event.run_id.as_ref() == Some(&run_id)
            && event.branch_id == branch_id
            && event
                .payload
                .get("automatic_rebind_seq")
                .and_then(serde_json::Value::as_u64)
                == Some(0)
            && ModelSelected::from_payload_value(&event.payload)
                .is_some_and(|fact| fact.provider == "fake-b" && fact.model == "model-b")
    }));
    let completed_extensions = events.iter().filter_map(|event| {
        let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
            event.payload.decode_event()
        else {
            return None;
        };
        Some(item)
    });
    let extensions = completed_extensions.collect::<Vec<_>>();
    assert!(extensions.iter().any(|item| {
        CacheEpochTransitionV1::from_extension_item(item).is_some_and(|transition| {
            transition.reason == CacheEpochTransitionReason::ConfigurationChanged
                && !transition.planned
                && transition.changed_fields.contains(&"provider".to_owned())
                && transition.changed_fields.contains(&"model".to_owned())
        })
    }));
    assert!(extensions.iter().any(|item| {
        matches!(
            item,
            TurnItem::Extension { kind, data }
                if kind == "provider_pair_switch_v1"
                    && data.get("from_provider").and_then(serde_json::Value::as_str)
                        == Some("fake-a")
                    && data.get("to_provider").and_then(serde_json::Value::as_str)
                        == Some("fake-b")
                    && data.get("why").and_then(serde_json::Value::as_str)
                        == Some("fallback_chain")
                    && data.get("resolved_alias").and_then(serde_json::Value::as_str)
                        == Some("fake-b-account")
        )
    }));

    let mut restored = metadata.clone();
    world
        .hub
        .run_output_pair(&world.session_id, &run_id)
        .await
        .expect("run pair")
        .expect("run")
        .restore_route(&mut restored)
        .expect("complete automatic switch snapshot");
    assert_eq!(
        restored.selection_epoch,
        Some(0),
        "automatic switch cannot borrow the next-turn epoch"
    );
    assert_eq!(
        restored.account_alias, None,
        "a served account does not become an explicit selector"
    );
    assert_eq!(
        restored.resolved_route_alias.as_deref(),
        Some("fake-b-account")
    );
    assert!(restored.resolved_route_seen);
    world.shutdown().await;
}

/// Core's trigger fence is authoritative: even a resolver willing to switch
/// is never consulted for a request-shape failure.
#[tokio::test]
async fn invalid_request_never_engages_the_fallback_chain() {
    let fake_a = Arc::new(FakeProvider::new(vec![FakeStep::Error {
        kind: haider_provider::ProviderErrorKind::InvalidRequest,
        message: "bad request belongs to this pair".into(),
        retry_after_ms: None,
    }]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("must stay unused")));
    let world = PairSwitchWorld::boot_with_fallback(
        "fallback-invalid",
        fake_a.clone(),
        fake_b.clone(),
        true,
    )
    .await;
    let (run_id, disposition) = world
        .submit_turn(
            "fallback-invalid-turn",
            "do not switch",
            DeliveryMode::Steer,
        )
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    world.await_run_state(&run_id, RunState::Errored).await;
    assert_eq!(fake_a.requests().len(), 1);
    assert!(fake_b.requests().is_empty());
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed metadata");
    assert_eq!(
        (metadata.provider.as_str(), metadata.model.as_str()),
        ("fake-a", "model-a")
    );
    let model_facts = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("journal")
        .into_iter()
        .filter_map(|event| ModelSelected::from_payload_value(&event.payload))
        .collect::<Vec<_>>();
    assert_eq!(
        model_facts.iter().filter(|fact| !fact.route_only).count(),
        0
    );
    assert_eq!(
        model_facts.iter().filter(|fact| fact.route_only).count(),
        1,
        "first request publishes one serving-route fact"
    );
    world.shutdown().await;
}

/// LAW (pair_switch_is_receipted_and_next_turn_resolves_the_new_provider):
/// turn 1 lands on provider A; a committed selection of the (B, model-b)
/// pair is receipted, replays idempotently, and turn 2's provider request
/// lands on B with the selected model — with no worker restart in between.
///
/// MUTATION CHECK: drop the per-turn metadata re-read (`fresh_turn_metadata`
/// → the supervisor's spawn snapshot). Expected runtime failure: turn 2
/// lands on provider A again. Executed post-commit — see the F1 mutation
/// notes.
#[tokio::test]
async fn pair_switch_is_receipted_and_next_turn_resolves_the_new_provider() {
    let fake_a = Arc::new(FakeProvider::new(text_turn("answer from a")));
    let fake_b = Arc::new(FakeProvider::new(text_turn("answer from b")));
    let world = PairSwitchWorld::boot("f1-switch", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-switch-one", "first question").await;
    assert_eq!(fake_a.requests().len(), 1, "turn 1 lands on provider A");
    assert_eq!(fake_a.requests()[0].model, "model-a");
    assert!(fake_b.requests().is_empty());

    // The switch commits between turns…
    let command = world.select_command("f1-switch-select");
    let SessionSelectModelOutcome::Committed { selected, envelope } = world
        .store
        .select_session_model(command.clone())
        .await
        .expect("select model")
    else {
        panic!("first selection must commit");
    };
    assert_eq!(selected.provider, "fake-b");
    assert_eq!(selected.model, "model-b");
    assert_eq!(envelope.seq, selected.selected_seq);
    let fact = ModelSelected::from_payload_value(&envelope.payload)
        .expect("committed envelope carries the model_selected fact");
    assert_eq!(fact.provider, "fake-b");
    assert_eq!(fact.model, "model-b");

    // …is receipted (same-command replay returns the same coordinates and
    // appends nothing)…
    let receipt = world
        .store
        .session_select_model_receipt(
            command.command_id.clone(),
            command.request_digest.clone(),
            command.request_json.clone(),
        )
        .await
        .expect("receipt lookup")
        .expect("committed receipt");
    assert_eq!(receipt, selected);
    let SessionSelectModelOutcome::IdempotentReplay { selected: replayed } = world
        .store
        .select_session_model(command)
        .await
        .expect("replay selection")
    else {
        panic!("same-command retry must replay, not re-commit");
    };
    assert_eq!(replayed, selected);
    let facts = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read journal")
        .into_iter()
        .filter_map(|event| ModelSelected::from_payload_value(&event.payload))
        .collect::<Vec<_>>();
    assert_eq!(
        facts.iter().filter(|fact| !fact.route_only).count(),
        1,
        "replay must not append a second model selection"
    );
    assert_eq!(
        facts.iter().filter(|fact| fact.route_only).count(),
        1,
        "first request publishes one serving-route fact"
    );

    // …and the durable metadata is the new pair.
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.provider, "fake-b");
    assert_eq!(metadata.model, "model-b");

    // The NEXT turn resolves through the new pair: provider B's request.
    world.run_turn("f1-switch-two", "second question").await;
    assert_eq!(fake_b.requests().len(), 1, "turn 2 lands on provider B");
    assert_eq!(fake_b.requests()[0].model, "model-b");
    assert_eq!(fake_a.requests().len(), 1, "provider A saw only turn 1");
    assert_eq!(
        *world
            .cache_reconciliations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![
            (world.session_id.clone(), "fake-a".to_owned()),
            (world.session_id.clone(), "fake-b".to_owned()),
        ],
        "each ordinary turn reconciles session-owned explicit cache resources after pair resolution"
    );

    world.shutdown().await;
}

/// LAW (child_inherits_the_parents_current_pair_by_default, runtime half):
/// a child spawned AFTER a mid-session pair switch runs on the NEW pair —
/// the manifest's model_profile, the child session's metadata, and the
/// child's own provider request all say so.
///
/// MUTATION CHECK: hard-code the child's provider in the dispatcher's
/// `SpawnCoordinates` back to the supervisor snapshot. Expected runtime
/// failure: the child's request lands on provider A. Executed post-commit —
/// see the F1 mutation notes.
#[tokio::test]
async fn spawn_after_pair_switch_inherits_the_new_pair() {
    let fake_a = Arc::new(FakeProvider::new(text_turn("turn one on a")));
    let fake_b = Arc::new(FakeProvider::new(vec![
        // Parent turn 2: spawn with NO selector — pure inheritance.
        FakeStep::EmitToolCall {
            call_id: "inherit-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"inherit","prompt":"report the pair you run on"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        // Child turn.
        FakeStep::EmitText {
            text: "child report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        // Parent resumption with the child report.
        FakeStep::ExpectToolResult {
            call_id: "inherit-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent merged".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let world = PairSwitchWorld::boot("f1-inherit", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-inherit-one", "warm up on a").await;
    world
        .store
        .select_session_model(world.select_command("f1-inherit-select"))
        .await
        .expect("select model");
    world.run_turn("f1-inherit-two", "now delegate").await;

    // Parent turn 2, the child's turn, and the parent resumption all landed
    // on provider B under the switched model.
    let b_requests = fake_b.requests();
    assert_eq!(b_requests.len(), 3, "provider B serves parent+child+resume");
    assert!(b_requests.iter().all(|request| request.model == "model-b"));
    assert_eq!(fake_a.requests().len(), 1, "provider A saw only turn 1");

    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read parent journal");
    let manifest = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => Some(manifest),
            _ => None,
        })
        .expect("spawn manifest");
    assert_eq!(
        manifest.model_profile, "model-b",
        "the chip renders the child's INHERITED model"
    );
    let child_session = manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("child_session_id"))
        .and_then(serde_json::Value::as_str)
        .map(|id| SessionId::new(id.to_owned()))
        .expect("child session coordinates");
    let child_metadata = world
        .store
        .session_metadata(&child_session)
        .await
        .expect("child metadata read")
        .expect("child typed metadata");
    assert_eq!(child_metadata.provider, "fake-b");
    assert_eq!(child_metadata.model, "model-b");

    world.shutdown().await;
}

/// LAW (explicit_model_resolves_cross_provider_and_the_child_runs_it): a
/// parent on provider A names an explicit (model-b, fake-b) pair for its
/// child; the child's request lands on provider B while the parent stays on
/// A, and the manifest/model_profile reflects the child's model.
#[tokio::test]
async fn explicit_selector_spawns_the_child_cross_provider() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "cross-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({
                "task": "cross",
                "prompt": "run on the other provider",
                "model": "model-b",
                "provider": "fake-b",
            }),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "cross-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent merged".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("child report")));
    let world = PairSwitchWorld::boot("f1-cross", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-cross-one", "delegate across").await;

    let a_requests = fake_a.requests();
    assert_eq!(a_requests.len(), 2, "parent turn + resumption stay on A");
    assert!(a_requests.iter().all(|request| request.model == "model-a"));
    let b_requests = fake_b.requests();
    assert_eq!(b_requests.len(), 1, "the child runs on provider B");
    assert_eq!(b_requests[0].model, "model-b");

    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read parent journal");
    let manifest = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => Some(manifest),
            _ => None,
        })
        .expect("spawn manifest");
    assert_eq!(manifest.model_profile, "model-b");
    let child_session = manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("child_session_id"))
        .and_then(serde_json::Value::as_str)
        .map(|id| SessionId::new(id.to_owned()))
        .expect("child session coordinates");
    let child_metadata = world
        .store
        .session_metadata(&child_session)
        .await
        .expect("child metadata read")
        .expect("child typed metadata");
    assert_eq!(child_metadata.provider, "fake-b");
    assert_eq!(child_metadata.model, "model-b");
    let parent_metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("parent metadata read")
        .expect("parent typed metadata");
    assert_eq!(parent_metadata.provider, "fake-a", "the parent never moves");
    assert_eq!(parent_metadata.model, "model-a");

    world.shutdown().await;
}

/// OWNER REGRESSION: a separator/case-fuzzy bare selector resolves against
/// the fixture inventory before establishment, and every durable/runtime
/// child coordinate receives the catalog's canonical slug.
#[tokio::test]
async fn fuzzy_bare_selector_spawns_on_the_single_canonical_catalog_row() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "fuzzy-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({
                "task": "fuzzy",
                "prompt": "run on the catalog match",
                "model": "GLM4.7 flashx",
            }),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "fuzzy-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent merged".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("child report")));
    let mut destination = model_summary("fake-b", &["glm-4.7-flashx"]);
    destination.model_details = vec![
        serde_json::from_value(serde_json::json!({
            "name":"glm-4.7-flashx", "context_window":1_048_576,
            "max_output_tokens":8192, "max_output_tokens_source":"declared"
        }))
        .expect("declared child row"),
    ];
    let world = PairSwitchWorld::boot_with_catalog(
        "modelcat-fuzzy",
        fake_a.clone(),
        fake_b.clone(),
        vec![model_summary("fake-a", &["model-a"]), destination],
    )
    .await;

    let mut parent_budget = world.select_command("fuzzy-child-parent-budget");
    parent_budget.provider = "fake-a".into();
    parent_budget.model = "model-a".into();
    parent_budget.output_budget = Some(haider_protocol::output_budget::SessionOutputBudgetV1 {
        max_tokens: 20_000,
        source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
            requested: 20_000,
        },
        clamped: None,
    });
    parent_budget.request_json = serde_json::json!({
        "session_id": world.session_id, "worker_generation": world.store.worker_generation(),
        "provider":"fake-a", "model":"model-a", "max_tokens":20_000,
    })
    .to_string();
    parent_budget.request_digest = blake3::hash(parent_budget.request_json.as_bytes())
        .to_hex()
        .to_string();
    world
        .hub
        .select_session_model(parent_budget)
        .await
        .expect("set parent budget");

    world.run_turn("modelcat-fuzzy-turn", "delegate").await;

    let b_requests = fake_b.requests();
    assert_eq!(b_requests.len(), 1, "exactly one child request uses B");
    assert_eq!(b_requests[0].model, "glm-4.7-flashx");
    assert_eq!(b_requests[0].max_tokens, 8_192);
    assert!(
        fake_a
            .requests()
            .iter()
            .all(|request| request.model == "model-a")
    );

    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read parent journal");
    let manifest = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => Some(manifest),
            _ => None,
        })
        .expect("spawn manifest");
    assert_eq!(manifest.model_profile, "glm-4.7-flashx");
    assert_eq!(manifest.provider(), Some("fake-b"));
    assert_eq!(
        manifest.coordinates.as_ref().expect("coordinates")["output_budget"],
        serde_json::json!({
            "max_tokens":8192,
            "source":{"kind":"user_set","requested":20000},
            "clamped":{"requested":20000,"max_output_tokens":8192}
        })
    );
    let child_session = manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("child_session_id"))
        .and_then(serde_json::Value::as_str)
        .map(|id| SessionId::new(id.to_owned()))
        .expect("child session coordinates");
    let child = world
        .store
        .session_metadata(&child_session)
        .await
        .expect("child metadata read")
        .expect("child metadata");
    assert_eq!(
        (child.provider.as_str(), child.model.as_str()),
        ("fake-b", "glm-4.7-flashx")
    );

    world.shutdown().await;
}

/// LAW (stale_generation_select_is_refused_and_mutates_nothing): a
/// selection carrying a stale worker generation is refused with
/// `SingleWriterViolation` and commits NOTHING — the durable metadata keeps
/// the old pair, no `model_selected` fact is appended, and the next turn
/// still lands on the old provider.
///
/// MUTATION CHECK (review-of-record RM1): delete the generation fence in
/// `Store::select_session_model`. Expected runtime failure: the stale
/// selection commits, and turn 2 lands on provider B. Executed post-commit —
/// see the F1 review mutation notes.
#[tokio::test]
async fn stale_generation_select_is_refused_and_mutates_nothing() {
    let fake_a = Arc::new(FakeProvider::new(
        [text_turn("first on a"), text_turn("second still on a")].concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("f1-stale", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-stale-one", "first question").await;

    let stale =
        world.select_command_at_generation("f1-stale-select", world.store.worker_generation() + 1);
    let error = world
        .store
        .select_session_model(stale.clone())
        .await
        .expect_err("a stale worker generation must be refused");
    assert_eq!(error.code, ErrorCode::SingleWriterViolation);

    // Nothing committed: no receipt, no fact, unchanged durable metadata.
    let receipt = world
        .store
        .session_select_model_receipt(
            stale.command_id.clone(),
            stale.request_digest.clone(),
            stale.request_json.clone(),
        )
        .await
        .expect("receipt lookup");
    assert!(
        receipt.is_none(),
        "a refused selection must not be receipted"
    );
    let facts = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read journal")
        .into_iter()
        .filter_map(|event| ModelSelected::from_payload_value(&event.payload))
        .collect::<Vec<_>>();
    assert_eq!(
        facts.iter().filter(|fact| !fact.route_only).count(),
        0,
        "a refused selection must not append a model selection"
    );
    assert_eq!(
        facts.iter().filter(|fact| fact.route_only).count(),
        1,
        "first request publishes one serving-route fact"
    );
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.provider, "fake-a");
    assert_eq!(metadata.model, "model-a");

    // The next turn still resolves through the old pair.
    world.run_turn("f1-stale-two", "second question").await;
    assert_eq!(fake_a.requests().len(), 2, "both turns land on provider A");
    assert!(fake_b.requests().is_empty(), "provider B never serves");

    world.shutdown().await;
}

/// LAW (manual_compaction_follows_the_current_selection): manual compaction
/// is provider work between turns — after a committed pair switch, the
/// summarization request lands on the NEW provider with the selected model,
/// exactly like the next turn would.
///
/// MUTATION CHECK (review-of-record RM2): feed `perform_manual_compaction`
/// the supervisor's spawn snapshot instead of `fresh_turn_metadata`.
/// Expected runtime failure: the summarization request lands on provider A.
/// Executed post-commit — see the F1 review mutation notes.
#[tokio::test]
async fn manual_compaction_follows_the_current_selection() {
    let fake_a = Arc::new(FakeProvider::new(text_turn("history built on a")));
    let fake_b = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitText {
            text: "summary from b".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let world = PairSwitchWorld::boot("f1-compact", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-compact-one", "build history").await;
    world
        .store
        .select_session_model(world.select_command("f1-compact-select"))
        .await
        .expect("select model");

    // Bounded retry through the post-Done Busy window (gate27 hygiene
    // class) so the assert exercises pair pickup, not the settle race.
    let mut attempt = 0;
    loop {
        match world
            .manager
            .handle()
            .compact(
                world.session_id.clone(),
                "f1-compact-command".into(),
                world.store.worker_generation(),
                None,
            )
            .await
        {
            Ok(_) => break,
            Err(error) if error.code == ErrorCode::Busy && attempt < 40 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("manual compaction failed: {error:?}"),
        }
    }

    let b_requests = fake_b.requests();
    assert_eq!(
        b_requests.len(),
        1,
        "the summarization request lands on provider B"
    );
    assert_eq!(b_requests[0].model, "model-b");
    assert_eq!(fake_a.requests().len(), 1, "provider A saw only turn 1");

    world.shutdown().await;
}

/// A fresh manual compaction and native workflow selection have one durable
/// order. Compaction-first makes the session nonterminal and the switch is
/// Busy; switch-first commits its new pin before the compaction run appears.
#[tokio::test]
async fn manual_compaction_and_graph_switch_cannot_cross_the_idle_boundary() {
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("history for graph race"),
            vec![
                FakeStep::Delay { ms: 50 },
                FakeStep::EmitText {
                    text: "summary after ordered graph selection".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
        ]
        .concat(),
    ));
    let world = PairSwitchWorld::boot(
        "compact-graph-switch",
        fake_a,
        Arc::new(FakeProvider::new(Vec::new())),
    )
    .await;
    world
        .run_turn("compact-graph-history", "build history")
        .await;

    let sink = Arc::new(GraphSelectionSink::default());
    let connection = world
        .hub
        .open_connection(
            BTreeSet::from([Capability::View, Capability::Control]),
            sink.clone(),
            ConnectionTransport::LocalSameUid,
        )
        .expect("graph control connection");
    connection
        .request(
            RequestId::new("compact-graph-attach"),
            RequestBody::SessionAttach {
                session_id: world.session_id.clone(),
                after_seq: 0,
                mode: AttachMode::Control,
                sealed_replay: false,
            },
        )
        .await
        .expect("attach graph control");
    connection
        .request(
            RequestId::new("compact-graph-pin"),
            RequestBody::GraphPin {
                command_id: CommandId::new("compact-graph-pin-command"),
                session_id: world.session_id.clone(),
                worker_generation: world.store.worker_generation(),
                template: haider_protocol::graph::SHIP_LOOP_TEMPLATE.into(),
                expected_digest: None,
            },
        )
        .await
        .expect("initial graph pin routes");
    let Some(ResponseBody::GraphPin {
        graph_id: old_graph_id,
        ..
    }) = graph_response(&sink, "compact-graph-pin")
    else {
        panic!("initial graph pin succeeds while the session is idle")
    };

    let manager = world.manager.handle();
    let compact = manager.compact(
        world.session_id.clone(),
        "compact-graph-command".into(),
        world.store.worker_generation(),
        None,
    );
    let switch = async {
        connection
            .request(
                RequestId::new("compact-graph-switch"),
                RequestBody::GraphSwitch {
                    command_id: CommandId::new("compact-graph-switch-command"),
                    session_id: world.session_id.clone(),
                    worker_generation: world.store.worker_generation(),
                    old_graph_id,
                    template: haider_protocol::graph::STAGGERED_TEMPLATE.into(),
                    expected_digest: None,
                },
            )
            .await
            .expect("graph switch routes");
        graph_response(&sink, "compact-graph-switch").expect("graph switch response")
    };
    // Cache reconciliation may delete a provider cache over the network.
    // Pause that actual factory await after durable compaction admission;
    // graph selection must be able to take the fence and report Busy.
    let (accepted, switched) = {
        let pause = Arc::new(CacheReconciliationPause::default());
        *world
            .cache_reconciliation_pause
            .lock()
            .expect("cache reconciliation pause") = Some(Arc::clone(&pause));
        let race = async { tokio::join!(compact, switch) };
        tokio::pin!(race);
        tokio::select! {
            reached = timeout(Duration::from_secs(10), pause.reached.notified()) => {
                reached.expect("compaction cache reconciliation paused");
            }
            result = &mut race => panic!("compaction completed before cache pause: {result:?}"),
        }
        let selection = timeout(
            Duration::from_secs(10),
            world.hub.lock_workflow_selection(&world.session_id),
        )
        .await
        .expect("selection fence available during compaction cache network work");
        drop(selection);
        pause.release.notify_one();
        race.await
    };
    let accepted = accepted.expect("manual compaction remains admissible");
    match switched {
        ResponseBody::Error { code, .. } => {
            assert_eq!(
                code,
                haider_rpc::ERROR_CODE_BUSY,
                "compaction-first makes graph selection nonterminal"
            );
        }
        ResponseBody::GraphSwitch { pinned_seq, .. } => {
            assert!(
                pinned_seq < accepted.accepted_seq,
                "switch-first must commit before compaction admission"
            );
        }
        other => panic!("unexpected compact/switch race response: {other:?}"),
    }

    connection.close().await.expect("graph connection closes");
    world.shutdown().await;
}

/// LAW (submit_during_manual_compaction_queues_and_runs_after, F3): a
/// Queue-mode submission arriving while manual compaction holds the session
/// is admitted `Queued`, produces NO provider work inside the compaction
/// window, and runs to Done after the compaction lands — strictly ordered
/// behind the compaction's terminal in the journal.
#[tokio::test]
async fn submit_during_manual_compaction_queues_and_runs_after() {
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("history on a"),
            vec![
                // The held summarizer: compaction stays open ~1.5 s.
                FakeStep::Delay { ms: 1500 },
                FakeStep::EmitText {
                    text: "summary on a".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
            text_turn("queued turn answer"),
        ]
        .concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("f3-queue", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f3-queue-one", "build history").await;
    let compaction = world
        .start_compaction_and_await_window("f3-queue-compact")
        .await;
    timeout(Duration::from_secs(10), async {
        while fake_a.requests().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("summarizer request starts inside compaction window");

    // INSIDE the window: the submission queues and no provider work leaks.
    let (queued_run, disposition) = world
        .submit_turn(
            "f3-queue-two",
            "queued while compacting",
            DeliveryMode::Queue,
        )
        .await;
    assert_eq!(
        disposition,
        TurnAdmissionDisposition::Queued,
        "a submission during compaction must queue"
    );
    assert_eq!(
        fake_a.requests().len(),
        2,
        "inside the window the provider saw turn 1 + the summarizer only"
    );

    compaction.await.expect("compaction task");
    world.await_done(&queued_run).await;

    // The queued turn ran (its request reached the provider)…
    let requests = fake_a.requests();
    assert_eq!(requests.len(), 3, "the queued turn ran after compaction");
    // …and the journal orders the compaction terminal strictly before the
    // queued turn's first non-queued activity.
    let events = world
        .store
        .read(&world.session_id, 0, 2048)
        .await
        .expect("read journal");
    let compaction_done_seq = events
        .iter()
        .filter(|event| {
            event.run_id.as_ref().is_some_and(|id| id != &queued_run)
                && event.payload.decode_event().is_ok_and(
                    |payload| matches!(payload, EventPayload::RunState(state) if state.is_terminal()),
                )
        })
        .map(|event| event.seq)
        .max()
        .expect("compaction terminal committed");
    let queued_active_seq = events
        .iter()
        .filter(|event| {
            event.run_id.as_ref() == Some(&queued_run)
                && event.payload.decode_event().is_ok_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::RunState(state)
                            if !matches!(state, RunState::Queued) && !state.is_terminal()
                    )
                })
        })
        .map(|event| event.seq)
        .min()
        .expect("queued turn eventually went active");
    assert!(
        compaction_done_seq < queued_active_seq,
        "queued turn activity (seq {queued_active_seq}) must follow the \
         compaction terminal (seq {compaction_done_seq})"
    );

    world.shutdown().await;
}

/// LAW (steer_during_manual_compaction_blocks_and_never_reaches_the_summarizer,
/// F3): a Steer-mode submission during manual compaction is proper blocking —
/// its text NEVER appears in the summarization request, and it runs after the
/// compaction lands. "Queue steered but doesn't send until it's done."
#[tokio::test]
async fn steer_during_manual_compaction_blocks_and_never_reaches_the_summarizer() {
    let steer_text = "STEER_DURING_COMPACTION_c4f1";
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("history on a"),
            vec![
                FakeStep::Delay { ms: 1500 },
                FakeStep::EmitText {
                    text: "summary on a".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
            text_turn("post-compaction answer"),
        ]
        .concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("f3-steer", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f3-steer-one", "build history").await;
    let compaction = world
        .start_compaction_and_await_window("f3-steer-compact")
        .await;

    let (steer_run, disposition) = world
        .submit_turn("f3-steer-two", steer_text, DeliveryMode::Steer)
        .await;
    assert_ne!(
        disposition,
        TurnAdmissionDisposition::Started,
        "a steer during compaction must not start immediately"
    );

    compaction.await.expect("compaction task");
    world.await_done(&steer_run).await;

    let requests = fake_a.requests();
    assert_eq!(requests.len(), 3, "turn 1 + summarizer + steered turn");
    let request_text = |index: usize| -> String {
        requests[index]
            .messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                Block::Text { text } => Some(text.to_owned_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        !request_text(1).contains(steer_text),
        "the summarization request must never carry the steered text"
    );
    assert!(
        request_text(2).contains(steer_text),
        "the steered text delivers in the first post-compaction request"
    );

    world.shutdown().await;
}

/// A fenced promotion crosses the live harness before the session actor can
/// accept a competing terminal append. The exact submitted bytes appear in
/// the next provider request once, while a response-loss retry is stale and
/// cannot enqueue a second steer.
///
/// MUTATION CHECK: remove the actor-to-supervisor promotion barrier or move
/// it after the actor completes the command. Expected runtime failure: the
/// promoted request is absent or `live_delivered` is false under the forced
/// finish race.
#[tokio::test]
async fn queue_promote_delivers_verbatim_as_exactly_one_live_steer() {
    let promoted_text = "  PROMOTED_STEER\nverbatim  ";
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::Delay { ms: 1000 },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::EmitText {
            text: "promotion received".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("queue-promote-live", fake_a.clone(), fake_b).await;
    let (active_run, disposition) = world
        .submit_turn(
            "queue-promote-active",
            "hold the live turn",
            DeliveryMode::Queue,
        )
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    timeout(Duration::from_secs(5), async {
        while fake_a.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active provider request starts");

    let (queued_run, disposition) = world
        .submit_turn("queue-promote-held", promoted_text, DeliveryMode::Queue)
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Queued);
    let snapshot = world
        .hub
        .queue_snapshot(world.session_id.clone())
        .await
        .expect("held snapshot");
    let command = QueuePromoteCommand {
        session_id: world.session_id.clone(),
        id: EventId::new("queue-promote-held-user"),
        revision: snapshot.revision,
        expected_active_run_id: None,
        cancelling_event_id: EventId::new("queue-promote-live-cancelling"),
        delivery_event_id: EventId::new("queue-promote-live-delivery"),
        delta_event_id: EventId::new("queue-promote-live-delta"),
        device_id: world.device_id.clone(),
    };
    let (promoted, live_delivered) = world
        .hub
        .queue_promote_steer(command.clone())
        .await
        .expect("promotion commits and delivers");
    assert!(live_delivered, "promotion crosses the live harness barrier");
    assert_eq!(promoted.text, promoted_text);

    let stale = world
        .hub
        .queue_promote_steer(command)
        .await
        .expect_err("response-loss retry is stale");
    assert!(matches!(
        stale,
        SessionHubError::Store(ref error) if error.code == ErrorCode::RevisionConflict
    ));
    world.await_done(&active_run).await;
    world
        .await_run_state(&queued_run, RunState::Cancelled)
        .await;

    let requests = fake_a.requests();
    assert_eq!(requests.len(), 2, "promotion creates one steer round");
    let promoted_copies = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter(|block| matches!(block, Block::Text { text } if text == promoted_text))
        .count();
    assert_eq!(promoted_copies, 1, "provider receives verbatim text once");

    world.shutdown().await;
}

/// A crash after `Consumed` commits but before `start_turn` must resume the
/// already-owned run, not mistake its missing row for a remove/promote win.
/// This plants that exact durable prefix, then hands it to the normal queued
/// recovery path and requires provider delivery.
///
/// MUTATION CHECK: treat `queue_consume == None` as unconditional skip in the
/// supervisor. Expected runtime failure: the recovered run never reaches
/// Done and the provider receives no request.
#[tokio::test]
async fn consumed_before_start_recovers_and_delivers_after_the_crash_boundary() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    hub.install_creatable_providers(BTreeSet::from(["fake-a".to_owned(), "fake-b".to_owned()]))
        .expect("install creatable providers");
    let session_id = SessionId::new("queue-consume-crash-session");
    let device_id = DeviceId::new("queue-consume-crash-device");
    let generation = store.worker_generation();
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
        .expect("canonical cwd")
        .to_string_lossy()
        .into_owned();
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-queue-consume-crash".into(),
        request_digest: "create-queue-consume-crash-digest".into(),
        request_json: r#"{"session":"queue-consume-crash"}"#.into(),
        session_id: session_id.clone(),
        cwd,
        provider: "fake-a".into(),
        model_catalog_key: None,
        model: "model-a".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
        event_id: EventId::new("created-queue-consume-crash"),
        device_id: device_id.clone(),
    })
    .await
    .expect("create session");

    let active_run = RunId::new("queue-consume-crash-active");
    hub.accept_internal_turn(TurnAcceptCommand {
        command_id: "accept-queue-consume-crash-active".into(),
        request_digest: "accept-queue-consume-crash-active-digest".into(),
        request_json: r#"{"turn":"active"}"#.into(),
        session_id: session_id.clone(),
        worker_generation: generation,
        run_id: active_run.clone(),
        agent_id: None,
        branch_id: None,
        text: "prior active turn".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new("queue-consume-crash-active-queued"),
        user_event_id: EventId::new("queue-consume-crash-active-user"),
        active_event_id: EventId::new("queue-consume-crash-active-session"),
        device_id: device_id.clone(),
    })
    .await
    .expect("accept active turn");
    let state_envelope = |event_id: &str, run_id: RunId, state: RunState| EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(event_id),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(run_id),
        agent_id: None,
        device_id: device_id.clone(),
        authority_epoch: 0,
        worker_generation: generation,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(state))
            .expect("state payload")
            .into(),
    };
    let mut thinking = [state_envelope(
        "queue-consume-crash-thinking",
        active_run.clone(),
        RunState::Thinking,
    )];
    hub.append(&mut thinking).await.expect("active turn starts");

    let queued_text = "deliver after consumed crash";
    let queued_run = RunId::new("queue-consume-crash-held");
    let queued = hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "accept-queue-consume-crash-held".into(),
            request_digest: "accept-queue-consume-crash-held-digest".into(),
            request_json: r#"{"turn":"held"}"#.into(),
            session_id: session_id.clone(),
            worker_generation: generation,
            run_id: queued_run.clone(),
            agent_id: None,
            branch_id: None,
            text: queued_text.into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("queue-consume-crash-held-queued"),
            user_event_id: EventId::new("queue-consume-crash-held-user"),
            active_event_id: EventId::new("queue-consume-crash-held-session"),
            device_id: device_id.clone(),
        })
        .await
        .expect("accept held turn");
    assert_eq!(queued.disposition, TurnAdmissionDisposition::Queued);
    store
        .queue_consume(QueueConsumeCommand {
            session_id: session_id.clone(),
            run_id: queued_run.clone(),
            delta_event_id: EventId::new("queue-consume-crash-delta"),
            device_id: device_id.clone(),
        })
        .await
        .expect("consume boundary commits")
        .expect("held row exists");
    let mut done = [state_envelope(
        "queue-consume-crash-active-done",
        active_run,
        RunState::Done,
    )];
    hub.append(&mut done).await.expect("prior run completes");

    let fake_a = Arc::new(FakeProvider::new(text_turn("recovered answer")));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(RoutingProviderFactory {
                providers: HashMap::from([
                    ("fake-a".to_owned(), fake_a.clone()),
                    ("fake-b".to_owned(), fake_b),
                ]),
                cache_reconciliations: Arc::new(Mutex::new(Vec::new())),
                cache_reconciliation_pause: Arc::new(Mutex::new(None)),
                fallback_enabled: false,
                rotation_enabled: false,
            }),
            tool_factory: Arc::new(BrokerToolFactory),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    manager
        .handle()
        .recover_queued(queued, 0)
        .await
        .expect("recovery handoff");
    timeout(Duration::from_secs(10), async {
        loop {
            let events = store.read(&session_id, 0, 1024).await.expect("journal");
            if events.iter().any(|event| {
                event.run_id.as_ref() == Some(&queued_run)
                    && event
                        .payload
                        .decode_event()
                        .is_ok_and(|payload| payload == EventPayload::RunState(RunState::Done))
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("consumed run recovers to Done");
    let requests = fake_a.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].messages.iter().any(|message| {
        message
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Text { text } if text == queued_text))
    }));

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// A request freezes the selection epoch before provider I/O. A selection
/// committed while that request is waiting cannot turn its later footprint
/// into current truth; the next request carries the newly committed epoch.
#[tokio::test]
async fn in_flight_request_footprint_keeps_its_begin_selection_epoch() {
    let usage = Usage {
        input: 100,
        output: 10,
        reasoning: 0,
        cached: 0,
        source: UsageSource::ProviderReported,
        account: None,
        accounts: Vec::new(),
        normalized: None,
        scope: None,
        cache_cost: None,
        request: None,
    };
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::Delay { ms: 1500 },
        FakeStep::EmitText {
            text: "old request completed".into(),
        },
        FakeStep::EmitUsage {
            usage: usage.clone(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitText {
            text: "new request completed".into(),
        },
        FakeStep::EmitUsage { usage },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let world = PairSwitchWorld::boot("inflight-epoch", fake_a.clone(), fake_b).await;
    let (old_run, disposition) = world
        .submit_turn(
            "inflight-epoch-old",
            "start before selection",
            DeliveryMode::Queue,
        )
        .await;
    assert_eq!(disposition, TurnAdmissionDisposition::Started);
    timeout(Duration::from_secs(5), async {
        while fake_a.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old provider request started");

    let SessionSelectModelOutcome::Committed { selected, .. } = world
        .hub
        .select_session_model(world.select_command("inflight-epoch-select"))
        .await
        .expect("selection during old request")
    else {
        panic!("new pair must commit");
    };
    assert!(selected.selected_seq > 0);
    world.await_done(&old_run).await;
    let old_footprint = world
        .store
        .read(&world.session_id, 0, 512)
        .await
        .expect("old request journal")
        .into_iter()
        .filter(|event| event.seq > selected.selected_seq)
        .filter_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) => {
                ContextFootprint::from_extension_item(&item)
            }
            _ => None,
        })
        .next_back()
        .expect("old request footprint committed after selection");
    assert_eq!(old_footprint.selection_epoch, Some(0));

    let new_run = world
        .run_turn("inflight-epoch-new", "start after selection")
        .await;
    let new_footprint = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("new request journal")
        .into_iter()
        .filter(|event| event.run_id.as_ref() == Some(&new_run))
        .filter_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) => {
                ContextFootprint::from_extension_item(&item)
            }
            _ => None,
        })
        .next_back()
        .expect("new request footprint");
    assert_eq!(new_footprint.selection_epoch, Some(selected.selected_seq));
    world.shutdown().await;
}

/// LAW (switch_during_manual_compaction_lands_after_it, F3): a pair switch
/// COMMITS while manual compaction is in flight (and the journal visibly says
/// `Compacting` inside the window); the compaction itself finishes on the
/// pair it started with, and the first post-compaction turn resolves through
/// the NEW pair. Directly answers the owner's "can we switch while the
/// compaction is happening?".
#[tokio::test]
async fn switch_during_manual_compaction_lands_after_it() {
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("history on a"),
            vec![
                FakeStep::Delay { ms: 1500 },
                FakeStep::EmitText {
                    text: "summary on a".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
        ]
        .concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(text_turn("first answer on b")));
    let world = PairSwitchWorld::boot("f3-switch", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f3-switch-one", "build history").await;
    let compaction = world
        .start_compaction_and_await_window("f3-switch-compact")
        .await;

    // INSIDE the window: the session visibly compacts, and the switch commits
    // through the ACTOR (the real wire path — a store-direct select would
    // desync the actor's head and stage an impossible client).
    assert!(
        world
            .latest_run_states()
            .await
            .iter()
            .any(|(_, state)| matches!(state, RunState::Compacting)),
        "the session state is Compacting inside the window"
    );
    let SessionSelectModelOutcome::Committed { selected, .. } = world
        .hub
        .select_session_model(world.select_command("f3-switch-select"))
        .await
        .expect("selection during compaction must commit")
    else {
        panic!("selection during compaction must commit, not replay");
    };
    assert_eq!(selected.provider, "fake-b");

    compaction.await.expect("compaction task");

    // The compaction finished on the OLD pair (it was in-flight provider
    // work), and provider B never served the summarizer.
    assert_eq!(
        fake_a.requests().len(),
        2,
        "compaction summarized on the pair it started with"
    );
    assert_eq!(fake_a.requests()[1].model, "model-a");
    assert!(fake_b.requests().is_empty());
    let reset = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("compaction journal")
        .into_iter()
        .filter_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) => {
                ContextFootprint::from_extension_item(&item)
            }
            _ => None,
        })
        .next_back()
        .expect("in-flight compaction reset footprint");
    assert_eq!(reset.selection_epoch, Some(0));
    assert!(selected.selected_seq > 0);

    // The FIRST post-compaction turn resolves through the new pair.
    world
        .run_turn("f3-switch-two", "first post-compaction turn")
        .await;
    assert_eq!(fake_b.requests().len(), 1, "next turn lands on provider B");
    assert_eq!(fake_b.requests()[0].model, "model-b");

    world.shutdown().await;
}

/// LAW (unavailable_is_typed, spawn half): naming a pair whose provider is
/// not creatable rejects with a typed, provider-readable tool result — the
/// turn CONTINUES, no child exists, and the rejection names the kind.
#[tokio::test]
async fn unavailable_spawn_selector_is_a_typed_continuable_rejection() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "bad-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({
                "task": "bad",
                "prompt": "spawn on a provider that does not exist",
                "model": "model-c",
                "provider": "fake-c",
            }),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "bad-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent continued".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("f1-refused", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("f1-refused-one", "try the bad pair").await;

    let a_requests = fake_a.requests();
    assert_eq!(a_requests.len(), 2, "the rejection continues the turn");
    let resumption_carries_typed_rejection = a_requests[1].messages.iter().any(|message| {
        message.blocks.iter().any(|block| {
            matches!(
                block,
                Block::ToolResult { call_id, preview, .. }
                    if call_id == "bad-spawn"
                        && preview.contains("provider_unavailable")
                        && preview.contains("fake-c")
            )
        })
    });
    assert!(
        resumption_carries_typed_rejection,
        "the model must see the typed refusal: {a_requests:?}"
    );
    assert!(fake_b.requests().is_empty(), "no child ever ran");
    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read parent journal");
    assert!(
        !events.iter().any(|event| matches!(
            event.payload.decode_event(),
            Ok(EventPayload::AgentSpawned(_))
        )),
        "a refused selector must never create a child"
    );

    world.shutdown().await;
}

/// LAW (LE1, effort_and_fast_persist): an effort selection and a fast toggle
/// commit through the ACTOR with the `select_model` law set — the committed
/// fact rides the envelope, the receipt replays the exact coordinates
/// (appending nothing), the durable metadata carries the tuning, and a
/// stale-generation command is refused mutating nothing.
///
/// MUTATION CHECK (executed — see the G3 mutation notes): skip the
/// `meta_json` update in `select_session_config`. Expected runtime failure:
/// the metadata assertions below read `None`/`false`.
#[tokio::test]
async fn effort_and_fast_select_are_receipted_and_persist() {
    let fake_a = Arc::new(FakeProvider::new(text_turn("answer from a")));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("g3-persist", fake_a.clone(), fake_b.clone()).await;

    // Effort commits with its fact…
    let command = world.effort_command("g3-persist-effort", Some("xhigh"));
    let SessionSelectEffortOutcome::Committed { selected, envelope } = world
        .hub
        .select_session_effort(command.clone())
        .await
        .expect("select effort")
    else {
        panic!("first effort selection must commit");
    };
    assert_eq!(selected.effort.as_deref(), Some("xhigh"));
    assert_eq!(envelope.seq, selected.selected_seq);
    let fact = EffortSelected::from_payload_value(&envelope.payload)
        .expect("committed envelope carries the effort_selected fact");
    assert_eq!(fact.effort.as_deref(), Some("xhigh"));

    // …replays idempotently under the same command id…
    let SessionSelectEffortOutcome::IdempotentReplay { selected: replayed } = world
        .hub
        .select_session_effort(command)
        .await
        .expect("replay effort selection")
    else {
        panic!("same-command retry must replay, not re-commit");
    };
    assert_eq!(replayed, selected);
    let effort_facts = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read journal")
        .into_iter()
        .filter(|event| EffortSelected::from_payload_value(&event.payload).is_some())
        .count();
    assert_eq!(effort_facts, 1, "replay must not append a second fact");

    // …the fast toggle commits with its own fact…
    let SessionSelectFastOutcome::Committed { envelope, .. } = world
        .hub
        .select_session_fast(world.fast_command("g3-persist-fast", true))
        .await
        .expect("select fast")
    else {
        panic!("fast toggle must commit");
    };
    let fact = FastModeSelected::from_payload_value(&envelope.payload)
        .expect("committed envelope carries the fast_mode_selected fact");
    assert!(fact.enabled);

    // …and the durable metadata carries BOTH tunings.
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.effort.as_deref(), Some("xhigh"));
    assert!(metadata.fast);

    // Reverting effort to the provider default persists None.
    world
        .hub
        .select_session_effort(world.effort_command("g3-persist-revert", None))
        .await
        .expect("revert effort");
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.effort, None);
    assert!(metadata.fast, "the revert touches effort only");

    // A stale worker generation is refused and mutates nothing.
    let mut stale = world.effort_command("g3-persist-stale", Some("low"));
    stale.worker_generation += 1;
    let stale_json = serde_json::json!({
        "session_id": world.session_id,
        "worker_generation": stale.worker_generation,
        "effort": "low",
    })
    .to_string();
    stale.request_digest = blake3::hash(stale_json.as_bytes()).to_hex().to_string();
    stale.request_json = stale_json;
    let error = world
        .hub
        .select_session_effort(stale)
        .await
        .expect_err("stale generation must refuse");
    let crate::session_hub::SessionHubError::Store(error) = error else {
        panic!("stale generation surfaces as a store error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::SingleWriterViolation);
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.effort, None, "a refused selection mutates nothing");

    world.shutdown().await;
}

/// LAW (LE5, runtime half — extending switch_during_manual_compaction): an
/// effort selection COMMITS through the actor while manual compaction is in
/// flight, and the compaction still lands — the `effort_selected` fact moved
/// the journal, not the tree, so the head CAS tolerates it instead of
/// wedging.
#[tokio::test]
async fn effort_select_during_manual_compaction_lands_after_it() {
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("history on a"),
            vec![
                FakeStep::Delay { ms: 1500 },
                FakeStep::EmitText {
                    text: "summary on a".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
        ]
        .concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("g3-compact", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("g3-compact-one", "build history").await;
    let compaction = world
        .start_compaction_and_await_window("g3-compact-compact")
        .await;

    assert!(
        world
            .latest_run_states()
            .await
            .iter()
            .any(|(_, state)| matches!(state, RunState::Compacting)),
        "the session state is Compacting inside the window"
    );
    let SessionSelectEffortOutcome::Committed { selected, .. } = world
        .hub
        .select_session_effort(world.effort_command("g3-compact-select", Some("max")))
        .await
        .expect("effort selection during compaction must commit")
    else {
        panic!("effort selection during compaction must commit, not replay");
    };
    assert_eq!(selected.effort.as_deref(), Some("max"));

    // The compaction still lands: the config-fact delta did not wedge the
    // head CAS.
    compaction.await.expect("compaction task");
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("typed metadata");
    assert_eq!(metadata.effort.as_deref(), Some("max"));

    world.shutdown().await;
}

/// LAW (LE6, subagent inheritance): a child spawned with NO selector
/// inherits the parent's CURRENT effort and fast tuning through the
/// metadata clone — the child session's durable metadata carries both.
///
/// MUTATION CHECK (executed — see the G3 mutation notes): reset
/// `child.effort`/`child.fast` in `resolve_child_metadata`. Expected
/// runtime failure: the child metadata assertions below read the defaults.
#[tokio::test]
async fn spawned_child_inherits_parent_effort_and_fast() {
    let fake_a = Arc::new(FakeProvider::new(
        [
            text_turn("turn one on a"),
            vec![
                FakeStep::EmitToolCall {
                    call_id: "tuning-spawn".into(),
                    name: "spawn_subagent".into(),
                    args: serde_json::json!({
                        "task": "inherit tuning",
                        "prompt": "report the tuning you run with"
                    }),
                },
                FakeStep::Finish {
                    reason: FinishReason::ToolUse,
                },
                FakeStep::EmitText {
                    text: "child report".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
                FakeStep::ExpectToolResult {
                    call_id: "tuning-spawn".into(),
                },
                FakeStep::EmitText {
                    text: "parent merged".into(),
                },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ],
        ]
        .concat(),
    ));
    let fake_b = Arc::new(FakeProvider::new(Vec::new()));
    let world = PairSwitchWorld::boot("g3-inherit", fake_a.clone(), fake_b.clone()).await;

    world.run_turn("g3-inherit-one", "warm up").await;
    world
        .hub
        .select_session_effort(world.effort_command("g3-inherit-effort", Some("xhigh")))
        .await
        .expect("select effort");
    world
        .hub
        .select_session_fast(world.fast_command("g3-inherit-fast", true))
        .await
        .expect("select fast");
    world.run_turn("g3-inherit-two", "now delegate").await;

    let events = world
        .store
        .read(&world.session_id, 0, 1024)
        .await
        .expect("read parent journal");
    let manifest = events
        .iter()
        .find_map(|event| match event.payload.decode_event() {
            Ok(EventPayload::AgentSpawned(manifest)) => Some(manifest),
            _ => None,
        })
        .expect("spawn manifest");
    let child_session = manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("child_session_id"))
        .and_then(serde_json::Value::as_str)
        .map(|id| SessionId::new(id.to_owned()))
        .expect("child session coordinates");
    let child_metadata = world
        .store
        .session_metadata(&child_session)
        .await
        .expect("child metadata read")
        .expect("child typed metadata");
    assert_eq!(child_metadata.effort.as_deref(), Some("xhigh"));
    assert!(child_metadata.fast, "the child inherits the fast flag");

    world.shutdown().await;
}

/// LAW (LT3, cross-provider strip): after a model switch to a different
/// provider family, NO foreign provider-opaque facts reach the request — the
/// journaled continuation state of the OLD family (here an anthropic
/// thinking fact) is stripped at prompt assembly, while the switch-target's
/// request keeps the surrounding conversation intact.
///
/// The unit half pins the tag table and the empty-message sweep directly.
///
/// MUTATION CHECK (executed — see the G3 mutation notes): skip the strip in
/// `start_turn`. Expected runtime failure: the foreign-opaque scan below
/// finds the anthropic fact in provider B's request.
#[tokio::test]
async fn cross_provider_switch_strips_foreign_opaque_facts() {
    let fake_a = Arc::new(FakeProvider::new(vec![
        // Turn 1 on provider A mints an "anthropic"-tagged opaque fact that
        // the journal keeps as provider-opaque continuation state.
        FakeStep::EmitProviderOpaque {
            provider: "anthropic".into(),
            data: serde_json::json!({
                "type": "thinking",
                "thinking": "family-local state",
                "signature": "sig-a",
            }),
        },
        FakeStep::EmitText {
            text: "answer from a".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let fake_b = Arc::new(FakeProvider::new(text_turn("answer from b")));
    let world = PairSwitchWorld::boot("g3-strip", fake_a.clone(), fake_b.clone()).await;

    world
        .run_turn("g3-strip-one", "mint continuation state")
        .await;
    world
        .hub
        .select_session_model(world.select_command("g3-strip-select"))
        .await
        .expect("switch to provider B");
    world
        .run_turn("g3-strip-two", "run on the new family")
        .await;

    let b_requests = fake_b.requests();
    assert_eq!(b_requests.len(), 1, "turn 2 lands on provider B");
    let foreign_opaque = b_requests[0].messages.iter().any(|message| {
        message.blocks.iter().any(|block| {
            matches!(
                block,
                Block::ProviderOpaque { provider, .. } if provider == "anthropic"
            )
        })
    });
    assert!(
        !foreign_opaque,
        "no anthropic thinking fact may reach the openai-family request: {b_requests:?}"
    );
    // The strip removes the FACT, not the conversation: provider B still
    // sees turn 1's user text and assistant answer.
    let history_survives = b_requests[0].messages.iter().any(|message| {
        message
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Text { text } if text == "answer from a"))
    });
    assert!(
        history_survives,
        "the surrounding history must survive the strip: {b_requests:?}"
    );

    world.shutdown().await;
}

/// LAW (LT3, unit half): the tag table maps every session provider to the
/// ONE opaque tag its wire accepts, and the strip drops foreign blocks plus
/// any message they leave empty while passing same-family blocks verbatim.
#[test]
fn opaque_tag_table_and_strip_are_exact() {
    use crate::worker::{accepted_opaque_provider, strip_foreign_provider_opaque};

    for (provider, accepted) in [
        ("anthropic", "anthropic"),
        ("anthropic-oauth", "anthropic"),
        ("openai", "openai"),
        ("openai-oauth", "openai"),
        ("gemini", "gemini"),
        ("openai-compatible", "openai-compatible"),
        ("kimi-oauth", "openai-compatible"),
        ("deepseek", "openai-compatible"),
        ("xai", "openai-compatible"),
        ("grok-oauth", "openai-compatible"),
        ("custom-lab", "openai-compatible"),
    ] {
        assert_eq!(accepted_opaque_provider(provider), accepted, "{provider}");
    }

    let anthropic_fact = Block::ProviderOpaque {
        provider: "anthropic".into(),
        data: serde_json::json!({"type": "thinking"}).into(),
    };
    let openai_fact = Block::ProviderOpaque {
        provider: "openai".into(),
        data: serde_json::json!({"type": "reasoning"}).into(),
    };
    let mut messages = vec![
        haider_provider::Message::user_text("hello"),
        haider_provider::Message::assistant(vec![openai_fact.clone()]),
        haider_provider::Message::assistant(vec![
            anthropic_fact.clone(),
            Block::Text {
                text: "kept".into(),
            },
        ]),
    ];
    strip_foreign_provider_opaque(&mut messages, "anthropic-oauth");
    assert_eq!(
        messages.len(),
        2,
        "the emptied foreign-only assistant message is swept"
    );
    assert_eq!(
        messages[1].blocks,
        vec![
            anthropic_fact,
            Block::Text {
                text: "kept".into()
            }
        ],
        "same-family facts and text pass through verbatim"
    );
}

/// Cache boundaries are coordinates in the post-strip provider projection.
/// Removing a foreign-opaque-only message remaps every later boundary while
/// leaving the surviving signed/native blocks byte-exact.
#[test]
fn cache_boundaries_remap_across_foreign_opaque_removal() {
    use crate::worker::strip_foreign_provider_opaque_projection;
    use haider_core::CompiledPromptProjection;

    let kept = Block::ProviderOpaque {
        provider: "anthropic".into(),
        data: serde_json::json!({"type": "thinking", "signature": "exact"}).into(),
    };
    let mut projection = CompiledPromptProjection {
        messages: vec![
            haider_provider::Message::user_text("summary"),
            haider_provider::Message::assistant(vec![Block::ProviderOpaque {
                provider: "openai".into(),
                data: serde_json::json!({"type": "reasoning", "encrypted": "exact"}).into(),
            }]),
            haider_provider::Message::assistant(vec![
                kept.clone(),
                Block::Text {
                    text: "stable answer".into(),
                },
            ]),
            haider_provider::Message::user_text("current"),
        ],
        stable_history_end: 3,
        current_user_start: 3,
        latest_compaction_summary_end: Some(1),
    };
    strip_foreign_provider_opaque_projection(&mut projection, "anthropic-oauth");
    assert_eq!(projection.stable_history_end, 2);
    assert_eq!(projection.current_user_start, 2);
    assert_eq!(projection.latest_compaction_summary_end, Some(1));
    assert_eq!(projection.messages.len(), 3);
    assert_eq!(projection.messages[1].blocks[0], kept);
}

/// WH4 daemon half — DeepSeek's adapter already splits prompt misses and
/// cache hits, so the core must not subtract cache reads from uncached input
/// a second time. OpenAI remains subset-shaped to make this mutation-killable.
#[test]
fn wh4_deepseek_cache_usage_is_disjoint_at_the_worker_boundary() {
    assert!(!super::cached_input_is_subset_for_provider("deepseek"));
    assert!(super::cached_input_is_subset_for_provider("openai"));
}

/// rev933b finding 7 MUTATION CHECK: drop the `expected_pair` comparison in
/// `select_session_model` (apply unconditionally). Expected RUNTIME failure:
/// the stale automatic switch overwrites the user's explicit selection
/// instead of refusing with RevisionConflict.
#[tokio::test]
async fn automatic_switch_cas_refuses_when_the_pair_moved_underneath_it() {
    let fake_a = Arc::new(FakeProvider::new(text_turn("answer from a")));
    let fake_b = Arc::new(FakeProvider::new(text_turn("answer from b")));
    let world = PairSwitchWorld::boot("f7-cas", fake_a.clone(), fake_b.clone()).await;

    // The user's explicit selection moves the durable pair to (fake-b,
    // model-b); explicit commands are unconditional (expected_pair: None).
    let explicit = world.select_command("f7-cas-explicit");
    assert!(matches!(
        world
            .store
            .select_session_model(explicit)
            .await
            .expect("explicit selection"),
        SessionSelectModelOutcome::Committed { .. }
    ));

    // An automatic switch that still believes the session runs (fake-a,
    // model-a) must refuse rather than overwrite the newer explicit word.
    let mut stale = world
        .select_command_at_generation("f7-cas-automatic-stale", world.store.worker_generation());
    stale.expected_pair = Some(("fake-a".to_owned(), "model-a".to_owned()));
    let refusal = world
        .store
        .select_session_model(stale)
        .await
        .expect_err("stale CAS must refuse");
    assert_eq!(refusal.code, ErrorCode::RevisionConflict);

    // The pair the CLI committed survives untouched.
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata read")
        .expect("session metadata");
    assert_eq!(metadata.provider, "fake-b");
    assert_eq!(metadata.model, "model-b");

    // A CAS that observed the CURRENT pair applies normally.
    let mut fresh = world
        .select_command_at_generation("f7-cas-automatic-fresh", world.store.worker_generation());
    fresh.expected_pair = Some(("fake-b".to_owned(), "model-b".to_owned()));
    assert!(matches!(
        world
            .store
            .select_session_model(fresh)
            .await
            .expect("fresh CAS applies"),
        SessionSelectModelOutcome::Committed { .. }
    ));
}

/// The automatic writer participates in the same session order as RPC
/// selection, even when its expected pair has not changed yet.
#[tokio::test]
async fn automatic_pair_switch_waits_for_session_selection_fence() {
    use haider_core::ProviderPairSwitchCommitter as _;
    let world = PairSwitchWorld::boot(
        "automatic-lock",
        Arc::new(FakeProvider::new(Vec::new())),
        Arc::new(FakeProvider::new(Vec::new())),
    )
    .await;
    let run = RunId::new("automatic-lock-run");
    world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "automatic-lock-accept".into(),
            request_digest: "automatic-lock-accept".into(),
            request_json: "{}".into(),
            session_id: world.session_id.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: "automatic selection boundary".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("automatic-lock-queued"),
            user_event_id: EventId::new("automatic-lock-user"),
            active_event_id: EventId::new("automatic-lock-active"),
            device_id: world.device_id.clone(),
        })
        .await
        .expect("accept active run");
    let lease = world
        .hub
        .acquire_worker_lease(world.session_id.clone())
        .await
        .expect("lease");
    super::append_payloads(
        &lease,
        &world.device_id,
        &run,
        None,
        &EventIdGenerator::new("automatic-lock-start"),
        vec![EventPayload::RunState(RunState::Thinking)],
    )
    .await
    .expect("start active run");
    let committer = super::DaemonProviderPairSwitchCommitter {
        store: lease,
        branch_id: None,
        device_id: world.device_id.clone(),
        event_ids: Arc::new(haider_core::EventIdGenerator::new("automatic-lock-events")),
        turn_selection: Arc::new(tokio::sync::Mutex::new(
            world
                .store
                .session_metadata(&world.session_id)
                .await
                .expect("metadata")
                .expect("typed"),
        )),
    };
    let held = world.hub.lock_workflow_selection(&world.session_id).await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let mut commit = tokio::spawn(async move {
        let _ = started_tx.send(());
        committer
            .commit(&haider_core::ProviderPairSwitch {
                model_catalog_key: None,
                output_budget: None,
                run_id: RunId::new("automatic-lock-run"),
                switch_ordinal: 1,
                source_rebind_seq: 0,
                target_account: "promoted-account".into(),
                from_provider: "fake-a".into(),
                from_model: "model-a".into(),
                to_provider: "fake-b".into(),
                to_model: "model-b".into(),
                cause: ProviderPairSwitchCause::FallbackChain,
            })
            .await
    });
    started_rx.await.expect("automatic writer scheduled");
    assert!(
        timeout(Duration::from_secs(1), &mut commit).await.is_err(),
        "automatic writer must wait for the session selection fence"
    );
    drop(held);
    commit
        .await
        .expect("committer task")
        .expect("committed after release");
    let metadata = world
        .store
        .session_metadata(&world.session_id)
        .await
        .expect("metadata")
        .expect("typed");
    assert_eq!(
        (metadata.provider.as_str(), metadata.model.as_str()),
        ("fake-b", "model-b")
    );
    world.shutdown().await;
}
