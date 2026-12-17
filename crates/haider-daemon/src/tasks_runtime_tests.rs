#![allow(clippy::expect_used)]
//! W-A daemon-level background task laws.
//!
//! LT1 (immediate return + foreground unchanged), LT2 daemon half (bounded
//! completion fact + CAS artifact), LT3 daemon half (idle completion fact
//! carries the prompt notice), LT4 (active-run steer with the nudge COUNT
//! asserted — the W6 vacuous-pin lesson), LT5 (brokered kill journaling +
//! bounded cursor reads), LT6 (restart adoption via the injected liveness
//! seam), LT7 (concurrency cap + session-close/shutdown fences).

use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::tasks::{TaskFacade, TaskLiveState};
use crate::worker::{
    BrokerToolFactory, ProviderFactory, ResolvedTurnProvider, TurnToolFactory, WorkerDependencies,
    WorkerManager, WorkerToolContext,
};
use async_trait::async_trait;
use haider_core::{
    CancelToken, EventIdGenerator, SessionCreateCommand, SqliteStoreHandle, StoreHandle,
    ToolDispatchResult, ToolDispatcher, TurnAcceptCommand,
};
use haider_protocol::DeliveryMode;
use haider_protocol::EventPayload;
use haider_protocol::effect::{AuthorizationVerdict, EffectOutcome, EffectPhase};
use haider_protocol::envelope::{PromptRender, RawEnvelope};
use haider_protocol::ids::{DeviceId, EventId, ItemId, RunId, SessionId, TaskId};
use haider_protocol::provider::{Block, CapabilityDoc, FinishReason};
use haider_protocol::session::{
    SessionInteractionModeV1, SessionMetadataV1, SessionPermissionOverridesV1,
};
use haider_protocol::state::RunState;
use haider_protocol::task::{
    TASK_CONCURRENCY_CAP, TaskCompleted, TaskCompletionDelivery, TaskEventPayload, TaskStarted,
    TaskTerminalState,
};
use haider_provider::{FakeProvider, Provider, ProviderError, ProviderStream, TurnRequest};
use haider_tools::PidLiveness;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Duration, timeout};

fn overrides() -> Option<SessionPermissionOverridesV1> {
    Some(SessionPermissionOverridesV1 {
        read_only: false,
        allow_writes: true,
        allow_exec: true,
        allow_mobile: false,
        auto_allow: false,
    })
}

fn task_metadata(cwd: &str) -> SessionMetadataV1 {
    SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: cwd.to_owned(),
        provider: "fake".into(),
        account_alias: None,
        model_catalog_key: None,
        model: "fake-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
        permission_overrides: overrides(),
        interaction_mode: Default::default(),
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    }
}

pub(crate) async fn create_task_session(hub: &SessionHub, name: &str, cwd: &str) -> SessionId {
    let session_id = SessionId::new(name.to_owned());
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: format!("create-{name}"),
        request_digest: format!("create-{name}-digest"),
        request_json: format!("{{\"session\":\"{name}\"}}"),
        session_id: session_id.clone(),
        cwd: cwd.to_owned(),
        provider: "fake".into(),
        model_catalog_key: None,
        model: "fake-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        permission_overrides: overrides(),
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
        event_id: EventId::new(format!("created-{name}")),
        device_id: DeviceId::new(format!("{name}-device")),
    })
    .await
    .expect("create task session");
    session_id
}

/// Gives the tool run durable accepted state (production dispatch happens
/// inside an accepted, nonterminal run — broker effect phases append through
/// the worker lease and the store rejects terminal runs). The run stays
/// Queued, which the idle/active law deliberately does NOT treat as
/// steerable — a queued run has no live harness.
pub(crate) async fn prepare_tool_run(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    label: &str,
) {
    hub.accept_internal_turn(TurnAcceptCommand {
        command_id: format!("submit-{label}"),
        request_digest: format!("submit-{label}-digest"),
        request_json: format!(r#"{{"turn":"{label}"}}"#),
        session_id: session_id.clone(),
        worker_generation: hub.worker_generation(),
        run_id: run_id.clone(),
        agent_id: None,
        branch_id: None,
        text: format!("tool coordinates for {label}"),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new(format!("queued-{label}")),
        user_event_id: EventId::new(format!("user-{label}")),
        active_event_id: EventId::new(format!("active-{label}")),
        device_id: DeviceId::new(format!("{label}-device")),
    })
    .await
    .expect("accept tool run");
}

/// Terminalizes the tool run so the session is durably IDLE (and deletable).
async fn terminalize_tool_run(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    label: &str,
) {
    let mut terminal = [haider_protocol::envelope::EventEnvelope {
        schema_version: haider_protocol::envelope::SCHEMA_VERSION,
        event_id: EventId::new(format!("done-{label}")),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(run_id.clone()),
        agent_id: None,
        device_id: DeviceId::new(format!("{label}-device")),
        authority_epoch: 0,
        worker_generation: hub.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: haider_protocol::envelope::RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Done))
            .expect("done payload")
            .into(),
    }];
    hub.append(&mut terminal)
        .await
        .expect("terminalize tool run");
}

pub(crate) async fn task_dispatcher(
    hub: &SessionHub,
    session_id: &SessionId,
    cwd: &str,
    label: &str,
    context_run: &RunId,
) -> Arc<dyn ToolDispatcher> {
    task_dispatcher_with_grant(hub, session_id, cwd, label, context_run, None).await
}

pub(crate) async fn task_dispatcher_with_grant(
    hub: &SessionHub,
    session_id: &SessionId,
    cwd: &str,
    label: &str,
    context_run: &RunId,
    grant: Option<haider_protocol::agent::Grant>,
) -> Arc<dyn ToolDispatcher> {
    task_dispatcher_with_grant_and_deadline(hub, session_id, cwd, label, context_run, grant, None)
        .await
}

pub(crate) async fn task_dispatcher_with_grant_and_deadline(
    hub: &SessionHub,
    session_id: &SessionId,
    cwd: &str,
    label: &str,
    context_run: &RunId,
    grant: Option<haider_protocol::agent::Grant>,
    run_deadline: Option<tokio::time::Instant>,
) -> Arc<dyn ToolDispatcher> {
    let lease = hub
        .acquire_worker_lease(session_id.clone())
        .await
        .expect("task tool lease");
    task_dispatcher_on_lease(lease, cwd, label, context_run, grant, run_deadline).await
}

pub(crate) async fn task_dispatcher_on_lease(
    lease: crate::session_hub::HubStoreHandle,
    cwd: &str,
    label: &str,
    context_run: &RunId,
    grant: Option<haider_protocol::agent::Grant>,
    run_deadline: Option<tokio::time::Instant>,
) -> Arc<dyn ToolDispatcher> {
    let hub = lease.hub().clone();
    TurnToolFactory::create(
        &BrokerToolFactory,
        WorkerToolContext {
            lockdown: None,
            diagnostics: None,
            metadata: task_metadata(cwd),
            store: lease,
            run_id: context_run.clone(),
            turn_ordinal: 1,
            provider_request_ordinals: haider_provider::ProviderRequestOrdinal::new(0),
            turn_trace: None,
            run_deadline,
            branch_id: None,
            device_id: DeviceId::new(format!("{label}-tool-device")),
            event_ids: Arc::new(EventIdGenerator::new(format!("{label}-tool-event"))),
            delegation: crate::delegation::DelegationHandle::new(hub.clone()),
            tasks: TaskFacade::with_kill_grace(hub.clone(), Duration::from_millis(300)),
            agent_id: None,
            session_context_tail: String::new(),
            grant,
            mobile_use_active: false,
            cli_scope: None,
            typed_workflow_execution: None,
            loom_provider_fenced: false,
            orchestration_child_tools: Vec::new(),
            web_search: None,
        },
    )
    .await
    .expect("create tool dispatcher")
    .expect("dispatcher available")
}

async fn task_dispatcher_with_monitor_policy(
    hub: &SessionHub,
    session_id: &SessionId,
    cwd: &str,
    label: &str,
    context_run: &RunId,
    permission_overrides: Option<SessionPermissionOverridesV1>,
    interaction_mode: SessionInteractionModeV1,
) -> Arc<dyn ToolDispatcher> {
    let lease = hub
        .acquire_worker_lease(session_id.clone())
        .await
        .expect("monitor policy tool lease");
    let mut metadata = task_metadata(cwd);
    metadata.permission_overrides = permission_overrides;
    metadata.interaction_mode = interaction_mode;
    TurnToolFactory::create(
        &BrokerToolFactory,
        WorkerToolContext {
            lockdown: None,
            diagnostics: None,
            metadata,
            store: lease,
            run_id: context_run.clone(),
            turn_ordinal: 1,
            provider_request_ordinals: haider_provider::ProviderRequestOrdinal::new(0),
            turn_trace: None,
            run_deadline: None,
            branch_id: None,
            device_id: DeviceId::new(format!("{label}-tool-device")),
            event_ids: Arc::new(EventIdGenerator::new(format!("{label}-tool-event"))),
            delegation: crate::delegation::DelegationHandle::new(hub.clone()),
            tasks: TaskFacade::with_kill_grace(hub.clone(), Duration::from_millis(300)),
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
    .expect("create monitor policy dispatcher")
    .expect("monitor policy dispatcher available")
}

fn monitor_marker_command(marker: &std::path::Path) -> String {
    let marker = marker
        .file_name()
        .expect("monitor marker has a file name")
        .to_string_lossy();
    #[cfg(unix)]
    {
        format!("printf authorized > '{marker}.tmp' && mv '{marker}.tmp' '{marker}'")
    }
    #[cfg(windows)]
    {
        let marker = marker.replace('\'', "''");
        format!(
            "[IO.File]::WriteAllBytes('{marker}.tmp',[byte[]](97,117,116,104,111,114,105,122,101,100)); \
             [IO.File]::Move('{marker}.tmp','{marker}')"
        )
    }
}

fn monitor_process_args(marker: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "operation": "register",
        "source": {
            "kind": "process",
            "command": monitor_marker_command(marker),
            "restart": "never"
        },
        "action": {"report": true},
        "occurrence": "once",
        "lifetime": {"kind": "timeout", "timeout_ms": 5_000}
    })
}

async fn process_effect_phases(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
) -> Vec<EffectPhase> {
    read_all(store, session_id)
        .await
        .into_iter()
        .filter_map(|envelope| envelope.payload.decode_event().ok())
        .filter_map(|payload| match payload {
            EventPayload::Effect(phase) => Some(phase),
            _ => None,
        })
        .collect()
}

/// The production monitor dispatcher must honor interactive Ask and both
/// autonomous/explicit Allow before a daemon-owned command can start.
#[tokio::test]
async fn monitor_command_dispatch_waits_for_durable_broker_authorization() {
    let profile = tempfile::tempdir().expect("monitor dispatcher profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("monitor dispatcher store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("monitor hub");

    let ask_session = create_task_session(&hub, "monitor-dispatch-ask", &cwd).await;
    let ask_run = RunId::new("monitor-dispatch-ask-run");
    prepare_tool_run(&hub, &ask_session, &ask_run, "monitor-dispatch-ask").await;
    let ask_dispatcher = task_dispatcher_with_monitor_policy(
        &hub,
        &ask_session,
        &cwd,
        "monitor-dispatch-ask",
        &ask_run,
        None,
        SessionInteractionModeV1::Interactive,
    )
    .await;
    let ask_marker = workspace.path().join("ask-marker");
    let ask = ask_dispatcher
        .execute(
            &ask_run,
            &ItemId::new("monitor-dispatch-ask-item"),
            "monitor-dispatch-ask-call",
            "monitor",
            monitor_process_args(&ask_marker),
            &CancelToken::new(),
        )
        .await
        .expect("Ask is a parked tool result");
    match ask {
        ToolDispatchResult::ApprovalRequired(_) => {}
        ToolDispatchResult::Completed(result) => {
            panic!("Ask completed instead of parking: {}", result.preview)
        }
        ToolDispatchResult::Deferred(_) => panic!("Ask became a deferred tool result"),
    }
    assert!(!ask_marker.exists(), "Ask started the monitor command");
    let ask_phases = process_effect_phases(&store, &ask_session).await;
    assert!(ask_phases.iter().any(|phase| matches!(
        phase,
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Ask { .. },
            ..
        }
    )));
    assert!(
        !ask_phases
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
    );
    ask_dispatcher
        .cancel()
        .await
        .expect("cancel parked Ask dispatcher");

    let autonomous_session = create_task_session(&hub, "monitor-dispatch-autonomous", &cwd).await;
    let autonomous_run = RunId::new("monitor-dispatch-autonomous-run");
    prepare_tool_run(
        &hub,
        &autonomous_session,
        &autonomous_run,
        "monitor-dispatch-autonomous",
    )
    .await;
    let autonomous_dispatcher = task_dispatcher_with_monitor_policy(
        &hub,
        &autonomous_session,
        &cwd,
        "monitor-dispatch-autonomous",
        &autonomous_run,
        None,
        SessionInteractionModeV1::Autonomous,
    )
    .await;
    let autonomous_marker = workspace.path().join("autonomous-marker");
    let autonomous = autonomous_dispatcher
        .execute(
            &autonomous_run,
            &ItemId::new("monitor-dispatch-autonomous-item"),
            "monitor-dispatch-autonomous-call",
            "monitor",
            monitor_process_args(&autonomous_marker),
            &CancelToken::new(),
        )
        .await
        .expect("autonomous Ask resolves to Allow");
    assert!(matches!(autonomous, ToolDispatchResult::Completed(_)));
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !autonomous_marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("autonomous monitor command did not start");
    let autonomous_phases = process_effect_phases(&store, &autonomous_session).await;
    assert!(autonomous_phases.iter().any(|phase| matches!(
        phase,
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Allow,
            ..
        }
    )));
    assert!(
        autonomous_phases
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
    );
    assert_eq!(
        std::fs::read(&autonomous_marker).expect("read autonomous marker"),
        b"authorized"
    );
    autonomous_dispatcher
        .close()
        .await
        .expect("close autonomous dispatcher");

    let allow_session = create_task_session(&hub, "monitor-dispatch-allow", &cwd).await;
    let allow_run = RunId::new("monitor-dispatch-allow-run");
    prepare_tool_run(&hub, &allow_session, &allow_run, "monitor-dispatch-allow").await;
    let allow_dispatcher = task_dispatcher_with_monitor_policy(
        &hub,
        &allow_session,
        &cwd,
        "monitor-dispatch-allow",
        &allow_run,
        overrides(),
        SessionInteractionModeV1::Interactive,
    )
    .await;
    let allow_marker = workspace.path().join("allow-marker");
    let allowed = allow_dispatcher
        .execute(
            &allow_run,
            &ItemId::new("monitor-dispatch-allow-item"),
            "monitor-dispatch-allow-call",
            "monitor",
            monitor_process_args(&allow_marker),
            &CancelToken::new(),
        )
        .await
        .expect("Allow monitor dispatch");
    assert!(matches!(allowed, ToolDispatchResult::Completed(_)));
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !allow_marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("authorized monitor command did not start");
    let allow_phases = process_effect_phases(&store, &allow_session).await;
    let authorized = allow_phases
        .iter()
        .position(|phase| {
            matches!(
                phase,
                EffectPhase::Authorized {
                    verdict: AuthorizationVerdict::Allow,
                    ..
                }
            )
        })
        .expect("durable Allow phase");
    let dispatched = allow_phases
        .iter()
        .position(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
        .expect("durable Dispatched phase");
    assert!(authorized < dispatched);
    assert_eq!(
        std::fs::read(&allow_marker).expect("read authorized marker"),
        b"authorized"
    );

    allow_dispatcher
        .close()
        .await
        .expect("close allowed dispatcher");
    hub.shutdown()
        .await
        .expect("monitor dispatcher hub shutdown");
    // Join all monitor owners before the final negative observation, so a
    // delayed erroneous dispatch cannot pass merely by running after Ask.
    assert!(
        !ask_marker.exists(),
        "Ask dispatched before joined shutdown"
    );
    assert!(
        !process_effect_phases(&store, &ask_session)
            .await
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
    );
    store.close().await.expect("monitor dispatcher store close");
}

/// E1d dispatch fence: even a forged/unadvertised write call is rejected
/// before the broker can create an effect or permission menu.
#[tokio::test]
async fn e1d_dispatch_rejects_tool_above_child_grant_ceiling() {
    use haider_protocol::agent::Grant;
    use haider_protocol::effect::EffectClass;
    use haider_protocol::tool::ToolResultStatus;

    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "e1-grant-dispatch", &cwd).await;
    let run_id = RunId::new("e1-grant-dispatch-run");
    prepare_tool_run(&hub, &session_id, &run_id, "e1-grant-dispatch").await;
    let dispatcher = task_dispatcher_with_grant(
        &hub,
        &session_id,
        &cwd,
        "e1-grant-dispatch",
        &run_id,
        Some(Grant {
            tools: vec!["fs_read".into()],
            effect_ceiling: vec![EffectClass::FsRead],
        }),
    )
    .await;
    let outcome = dispatcher
        .execute(
            &run_id,
            &ItemId::new("e1-grant-dispatch-item"),
            "e1-grant-dispatch-call",
            "fs_write",
            serde_json::json!({"path": "forbidden.txt", "content": "no"}),
            &CancelToken::new(),
        )
        .await
        .expect("surface-and-continue result");
    let ToolDispatchResult::Completed(result) = outcome else {
        panic!("grant violation must be a completed dispatch result");
    };
    assert_eq!(result.status, ToolResultStatus::Rejected);
    assert!(result.preview.contains("grant_ceiling_violation"));
    assert!(!std::path::Path::new(&cwd).join("forbidden.txt").exists());

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

pub(crate) async fn dispatch(
    dispatcher: &Arc<dyn ToolDispatcher>,
    run_id: &RunId,
    call_id: &str,
    name: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let result = dispatcher
        .execute(
            run_id,
            &ItemId::new(format!("{call_id}-item")),
            call_id,
            name,
            args,
            &CancelToken::new(),
        )
        .await
        .expect("tool dispatch");
    let ToolDispatchResult::Completed(result) = result else {
        panic!("tool `{name}` must complete, got a non-completed dispatch");
    };
    serde_json::from_str(result.payload_text()).expect("tool preview is JSON")
}

pub(crate) async fn read_all(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
) -> Vec<RawEnvelope> {
    let mut envelopes = Vec::new();
    let mut cursor = 0;
    loop {
        let page = StoreHandle::read(store, session_id, cursor, 256)
            .await
            .expect("read session journal");
        if page.is_empty() {
            return envelopes;
        }
        cursor = page.last().map_or(cursor, |envelope| envelope.seq);
        envelopes.extend(page);
    }
}

pub(crate) fn task_facts(envelopes: &[RawEnvelope]) -> Vec<(RawEnvelope, TaskEventPayload)> {
    envelopes
        .iter()
        .filter_map(|envelope| {
            TaskEventPayload::from_payload_value(&envelope.payload)
                .map(|fact| (envelope.clone(), fact))
        })
        .collect()
}

fn completed_fact(
    envelopes: &[RawEnvelope],
    task: &TaskId,
) -> Option<(RawEnvelope, TaskCompleted)> {
    task_facts(envelopes)
        .into_iter()
        .find_map(|(envelope, fact)| match fact {
            TaskEventPayload::TaskCompleted(completed) if completed.task == *task => {
                Some((envelope, completed))
            }
            _ => None,
        })
}

pub(crate) fn started_fact(
    envelopes: &[RawEnvelope],
    task: &TaskId,
) -> Option<(RawEnvelope, TaskStarted)> {
    task_facts(envelopes)
        .into_iter()
        .find_map(|(envelope, fact)| match fact {
            TaskEventPayload::TaskStarted(started) if started.task == *task => {
                Some((envelope, started))
            }
            _ => None,
        })
}

pub(crate) async fn wait_for_completed(
    hub: &SessionHub,
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    task: &TaskId,
) -> (RawEnvelope, TaskCompleted) {
    // Subscribe before scanning: a post-commit wake can precede the scan's
    // return, but cannot disappear between the scan and this receiver.
    let mut committed = hub.subscribe_completion_reconcile();
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let envelopes = read_all(store, session_id).await;
            if let Some(found) = completed_fact(&envelopes, task) {
                return found;
            }
            match committed.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("commit notifications closed before task completion");
                }
            }
        }
    })
    .await
    .expect("task completion fact journals")
}

pub(crate) fn pgid_dead(pid: i32) -> bool {
    haider_tools::probe_group_liveness(pid) == PidLiveness::Dead
}

pub(crate) async fn wait_for_pgid_death(pid: i32) {
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !pgid_dead(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("process group dies");
}

pub(crate) fn workspace() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("workspace");
    let canonical = std::fs::canonicalize(dir.path()).expect("canonical workspace");
    let text = canonical.to_string_lossy().into_owned();
    (dir, text)
}

/// MUTATION CHECK (LT1 + LT5): make the background dispatch wait for the
/// child, skip the started fact, drop the kill effect journaling, or signal
/// only the leader. Expected RUNTIME failure: the dispatch no longer returns
/// a running receipt while the child is explicitly held, the durable facts
/// and effect phases
/// below disappear, or the group probe stays alive after the kill.
#[tokio::test]
async fn background_dispatch_is_immediate_and_kill_is_brokered_end_to_end() {
    let profile = tempfile::tempdir().expect("profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-e2e-session", &cwd).await;
    let run_id = RunId::new("task-e2e-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-e2e").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-e2e", &run_id).await;

    // Release on unwind before hub/dispatcher teardown, including when a
    // mutant incorrectly waits for child completion inside dispatch.
    struct ReleaseChild(std::path::PathBuf);
    impl Drop for ReleaseChild {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"release");
        }
    }
    let release_path = workspace.path().join("task-e2e-release");
    let _release_child = ReleaseChild(release_path.clone());
    let command = "printf ready; while [ ! -f task-e2e-release ]; do sleep 0.02; done";
    let receipt = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        dispatch(
            &dispatcher,
            &run_id,
            "task-e2e-spawn",
            "process_exec",
            serde_json::json!({
                "command": command,
                "background": true,
            }),
        ),
    )
    .await
    .expect("background dispatch returns while its child is held");
    assert!(!release_path.exists(), "the child has not been released");
    assert_eq!(receipt["state"], "running");
    assert_eq!(receipt["name"], "printf");
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));

    let envelopes = read_all(&store, &session_id).await;
    let (started_envelope, started_payload) =
        started_fact(&envelopes, &task).expect("durable task_started fact");
    assert!(started_envelope.render.ui && started_envelope.render.durable);
    assert_eq!(started_envelope.render.prompt, PromptRender::Verbatim);
    assert_eq!(started_payload.command, command);
    assert!(!pgid_dead(started_payload.pid), "the task group is alive");

    // Live bounded reads: tail without a cursor, then a cursor page (LT5).
    let tail = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let output = dispatch(
                &dispatcher,
                &run_id,
                "task-e2e-output",
                "task_output",
                serde_json::json!({"task_id": task.as_str()}),
            )
            .await;
            if output["tail"] == "ready" {
                return output;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("live tail reflects child output");
    assert_eq!(tail["state"], "running");
    assert_eq!(tail["output_bytes"], 5);
    let page = dispatch(
        &dispatcher,
        &run_id,
        "task-e2e-cursor",
        "task_output",
        serde_json::json!({"task_id": task.as_str(), "cursor": 2}),
    )
    .await;
    assert_eq!(page["chunk"], "ady");
    assert_eq!(page["next_cursor"], 5);
    assert_eq!(page["exhausted"], true);

    // Brokered kill: intent + Ok outcome journal, and the pgid dies.
    let killed = dispatch(
        &dispatcher,
        &run_id,
        "task-e2e-kill",
        "task_kill",
        serde_json::json!({"task_id": task.as_str()}),
    )
    .await;
    assert_eq!(killed["status"], "killed");
    assert_eq!(killed["state"]["state"], "killed");
    wait_for_pgid_death(started_payload.pid).await;

    let envelopes = read_all(&store, &session_id).await;
    let kill_intent = envelopes
        .iter()
        .find_map(|envelope| match envelope.payload.decode_event() {
            Ok(EventPayload::Effect(EffectPhase::Intent(intent)))
                if intent.summary.starts_with("kill background task") =>
            {
                Some(intent)
            }
            _ => None,
        })
        .expect("kill effect intent journals");
    assert!(
        envelopes.iter().any(|envelope| {
            matches!(
                envelope.payload.decode_event(),
                Ok(EventPayload::Effect(EffectPhase::Outcome {
                    effect,
                    outcome: EffectOutcome::Ok,
                    ..
                })) if effect == kill_intent.effect
            )
        }),
        "kill effect terminalizes Ok"
    );
    let (_, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(completed.state, TaskTerminalState::Killed);

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK (LT1 foreground regression): route the plain foreground
/// shape through the task registry or journal task facts for it. Expected
/// RUNTIME failure: the foreground dispatch stops returning the completed
/// process result inline, or a task fact appears for a foreground command.
#[tokio::test]
async fn foreground_process_exec_is_unchanged_and_journals_no_task_facts() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-foreground-session", &cwd).await;
    let run_id = RunId::new("task-foreground-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-foreground").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-foreground", &run_id).await;

    let result = dispatch(
        &dispatcher,
        &run_id,
        "task-foreground-call",
        "process_exec",
        serde_json::json!({"command": "printf foreground-done"}),
    )
    .await;
    assert_eq!(result["exit_code"], 0, "foreground blocks to completion");
    assert_eq!(result["status"], "completed");
    assert_eq!(
        result["transcript_digest"],
        format!("blake3:{}", blake3::hash(b"foreground-done").to_hex())
    );
    assert!(result["process_signal"]["effect_id"].is_string());
    assert!(result["subject_digest"].is_string());
    let envelopes = read_all(&store, &session_id).await;
    assert!(
        task_facts(&envelopes).is_empty(),
        "a foreground command must never journal task facts"
    );
    let signals = envelopes
        .iter()
        .filter_map(|envelope| {
            envelope
                .payload
                .decode_event()
                .ok()
                .and_then(|payload| match payload {
                    EventPayload::ProcessSignalRecorded(signal) => Some(signal),
                    _ => None,
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        signals.len(),
        1,
        "foreground exec records one trusted signal"
    );
    assert_eq!(signals[0].run_id, run_id);
    assert_eq!(signals[0].exit_code, Some(0));
    assert_eq!(
        Some(signals[0].subject_digest.as_str()),
        result["subject_digest"].as_str()
    );

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// LAW E1a background half: a nonzero background exit is Failed, never the
/// green Completed state. MUTATION: map every observed exit code to Completed
/// and this assertion fails.
#[tokio::test]
async fn e1a_background_nonzero_exit_is_failed() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "e1-background-fail", &cwd).await;
    let run_id = RunId::new("e1-background-fail-run");
    prepare_tool_run(&hub, &session_id, &run_id, "e1-background-fail").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "e1-background-fail", &run_id).await;

    let receipt = dispatch(
        &dispatcher,
        &run_id,
        "e1-background-fail-call",
        "process_exec",
        serde_json::json!({
            "command": "exit 7",
            "background": true,
            "name": "failing",
        }),
    )
    .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    let (_, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Failed {
            reason: "process exited with code 7".into()
        }
    );

    let signal_receipt = dispatch(
        &dispatcher,
        &run_id,
        "e1-background-signal-call",
        "process_exec",
        serde_json::json!({
            "command": "kill -9 $$",
            "background": true,
            "name": "signalled",
        }),
    )
    .await;
    let signal_task = TaskId::new(signal_receipt["task_id"].as_str().expect("task id"));
    let (_, signalled) = wait_for_completed(&hub, &store, &session_id, &signal_task).await;
    assert!(matches!(
        signalled.state,
        TaskTerminalState::Failed { ref reason }
            if reason.contains("signal 9") && reason.contains("out-of-memory")
    ));

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// 972-ax-digest regression (cross-report finding #1): a background-task
/// completion event must ARRIVE with a digest — outcome, a bounded
/// deterministic reduced view of the secret-redacted output, byte counts,
/// and the paging handle — instead of a bare pointer that costs the model a
/// wake-up read before any decision (report A's `tail`-first pattern,
/// report B's forced `task_output` round trip).
#[tokio::test]
async fn completion_event_arrives_with_digest_and_paging_handle() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-digest-session", &cwd).await;
    let run_id = RunId::new("task-digest-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-digest").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-digest", &run_id).await;

    let receipt = dispatch(
        &dispatcher,
        &run_id,
        "task-digest-spawn",
        "process_exec",
        serde_json::json!({
            "command": "i=0; while [ $i -lt 800 ]; do echo repeated-line; i=$((i+1)); done; \
                        echo done-marker",
            "background": true,
            "name": "digested",
        }),
    )
    .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    terminalize_tool_run(&hub, &session_id, &run_id, "task-digest").await;
    let (_envelope, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );

    // The completion event the model sees: the queued fact renders through
    // this exact function and the steer path injects the same text.
    let notice =
        haider_core::task_event_notice(&TaskEventPayload::TaskCompleted(completed.clone()));
    assert!(
        notice.contains("exited with code 0"),
        "outcome arrives with the event: {notice}"
    );
    assert!(
        notice.contains("11212 output bytes"),
        "byte count arrives with the event: {notice}"
    );
    // The digest is the SAME reduced inline view a foreground process_exec
    // result would show for these bytes (single reduction path — here the
    // generic adapter collapses the repeated lines), never a bare pointer.
    assert!(
        notice.contains("output digest:"),
        "digest section arrives with the event: {notice}"
    );
    assert!(
        notice.contains("repeated-line [repeated 800×]"),
        "reduced view arrives with the event: {notice}"
    );
    assert!(
        notice.contains("done-marker"),
        "causal ending arrives with the event: {notice}"
    );
    // The paging handle arrives IN the event (reduced view ⇒ pointer earned)
    // and resolves without a preparatory status read.
    let hint = format!(
        "task_output({{\"cursor\":0,\"task_id\":\"{}\"}})",
        task.as_str()
    );
    assert!(
        notice.contains(&hint),
        "paging handle arrives with the event: {notice}"
    );
    let artifact_bytes = store
        .get(&completed.artifact.clone().expect("completion artifact"))
        .await
        .expect("read completion artifact");
    let mut cursor = 0;
    let mut paged = String::new();
    let mut pages = 0;
    loop {
        let page = dispatch(
            &dispatcher,
            &run_id,
            &format!("task-digest-page-{pages}"),
            "task_output",
            serde_json::json!({"task_id": task.as_str(), "cursor": cursor}),
        )
        .await;
        paged.push_str(page["chunk"].as_str().expect("page chunk"));
        pages += 1;
        if page["exhausted"] == true {
            break;
        }
        let next = page["next_cursor"].as_u64().expect("next cursor");
        assert!(next > cursor, "paging cursor advances");
        cursor = next;
    }
    assert!(pages >= 2, "fixture crosses the paging boundary");
    assert_eq!(
        paged,
        String::from_utf8_lossy(&artifact_bytes),
        "the event's handle pages the full secret-redacted capture"
    );

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// Runs one background task to its journaled completion in a fresh session
/// and returns the completed fact plus its CAS artifact bytes.
async fn run_task_to_completion(label: &str, command: &str) -> (TaskCompleted, Vec<u8>) {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, &format!("{label}-session"), &cwd).await;
    let run_id = RunId::new(format!("{label}-tool-run"));
    prepare_tool_run(&hub, &session_id, &run_id, label).await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, label, &run_id).await;
    let receipt = dispatch(
        &dispatcher,
        &run_id,
        &format!("{label}-spawn"),
        "process_exec",
        serde_json::json!({
            "command": command,
            "background": true,
            "name": "digest-probe",
        }),
    )
    .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    terminalize_tool_run(&hub, &session_id, &run_id, label).await;
    let (_envelope, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    let bytes = match completed.artifact.as_ref() {
        Some(artifact) => store.get(artifact).await.expect("artifact bytes"),
        None => Vec::new(),
    };
    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    let reloaded = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reload hub");
    let facade = TaskFacade::with_kill_grace(reloaded.clone(), Duration::from_millis(200));
    facade
        .adopt_session_with_probe(&session_id, |_| PidLiveness::Dead)
        .await
        .expect("reload task");
    assert!(
        reloaded.task_registry().get(&session_id, &task).is_none(),
        "completed tasks stay lazy after adoption"
    );
    let status = facade
        .task_output(&session_id, task.as_str(), None)
        .await
        .expect("reload task status");
    let entry = reloaded
        .task_registry()
        .get(&session_id, &task)
        .expect("reloaded task");
    assert_eq!(
        entry.command, command,
        "durable command survives task reload"
    );
    let status: serde_json::Value =
        serde_json::from_str(status.payload_text()).expect("reloaded status JSON");
    assert_eq!(
        status["digest"].as_str(),
        completed.output_digest.as_deref(),
        "completion digest survives lazy reload"
    );
    reloaded.shutdown().await.expect("shutdown reloaded hub");
    store.close().await.expect("store close");
    (completed, bytes)
}

/// 972-ax-digest regressions: the digest is byte-identical across identical
/// runs in different sessions (no volatile ids or timestamps in digest
/// content), it is EXACTLY the single-consumer inline reduction of the
/// secret-redacted capture bytes (never a second reduction path), and a
/// completely displayed output earns no paging pointer (row-63 policy).
#[tokio::test]
async fn completion_digest_is_deterministic_and_matches_the_inline_reduction() {
    let command =
        "i=0; while [ $i -lt 800 ]; do echo repeated-line; i=$((i+1)); done; echo done-marker";
    let (first, first_bytes) = run_task_to_completion("task-digest-a", command).await;
    let (second, _) = run_task_to_completion("task-digest-b", command).await;
    assert_ne!(
        first.task, second.task,
        "distinct sessions produce distinct task handles"
    );
    let digest = first.output_digest.clone().expect("digest journaled");
    assert_eq!(
        Some(digest.as_str()),
        second.output_digest.as_deref(),
        "digest content is byte-identical across identical runs"
    );
    assert!(
        !digest.contains("effect-session-"),
        "no volatile effect handle inside digest content: {digest}"
    );
    // Consistency: the digest is exactly what the reduced inline view would
    // show for the same secret-redacted bytes — the shared consumer, with
    // its adapter marker, not a second reduction path.
    let expected = haider_tools::reduce_tool_output(
        "process_exec",
        &String::from_utf8_lossy(&first_bytes),
        false,
    )
    .text;
    assert_eq!(digest, expected, "digest == inline reduction");
    assert!(
        digest.contains("\"scope\":\"process_output_adapter:generic\""),
        "the shared adapter accounting marker is present: {digest}"
    );
    assert!(
        !first.output_digest_complete,
        "a reduced view is not a complete display"
    );

    // A sub-window unique output is displayed whole: digest == the entire
    // secret-redacted capture, and the notice carries no paging pointer.
    let (complete, complete_bytes) =
        run_task_to_completion("task-digest-c", "printf 'alpha\\nbeta\\n'").await;
    let complete_digest = complete.output_digest.clone().expect("digest journaled");
    assert_eq!(complete_digest.as_bytes(), complete_bytes.as_slice());
    assert!(complete.output_digest_complete);
    let notice = haider_core::task_event_notice(&TaskEventPayload::TaskCompleted(complete.clone()));
    assert!(
        notice.contains("output digest:\nalpha\nbeta\n"),
        "complete output arrives whole with the event: {notice}"
    );
    assert!(
        !notice.contains("task_output("),
        "a complete display earns no paging pointer: {notice}"
    );
}

/// MUTATION CHECK (LT2 + LT3 daemon halves): drop the CAS artifact, stop
/// marking truncation, or journal the idle completion with `Omit`. Expected
/// RUNTIME failure: the completed fact loses its artifact/tail/truncation
/// truth or its Verbatim prompt render for the next turn.
#[tokio::test]
async fn idle_completion_fact_is_bounded_with_cas_artifact_and_prompt_notice() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-idle-session", &cwd).await;
    let run_id = RunId::new("task-idle-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-idle").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-idle", &run_id).await;

    let receipt = dispatch(
        &dispatcher,
        &run_id,
        "task-idle-spawn",
        "process_exec",
        serde_json::json!({
            "command": "sleep 0.5; printf idle-task-output",
            "background": true,
            "name": "emitter",
        }),
    )
    .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    assert_eq!(receipt["name"], "emitter");
    // The session is durably IDLE before the task completes: the completion
    // must deliver queued, with the fact carrying the prompt notice.
    terminalize_tool_run(&hub, &session_id, &run_id, "task-idle").await;

    let (envelope, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    assert_eq!(completed.delivery, TaskCompletionDelivery::DeliveredQueued);
    assert_eq!(completed.output_bytes, 16);
    assert_eq!(completed.tail, "idle-task-output");
    assert!(!completed.truncated, "under-cap output is not truncated");
    assert!(envelope.render.ui && envelope.render.durable);
    assert_eq!(
        envelope.render.prompt,
        PromptRender::Verbatim,
        "the idle (queued) completion fact carries the next-turn prompt notice"
    );
    let artifact = completed.artifact.expect("completion artifact in the CAS");
    let bytes = store
        .get(&artifact)
        .await
        .expect("read completion artifact");
    assert_eq!(bytes, b"idle-task-output");

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

struct FixedProviderFactory {
    provider: Arc<dyn Provider>,
}

#[async_trait]
impl ProviderFactory for FixedProviderFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, haider_protocol::error::HaiderError> {
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: self.provider.clone(),
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: None,
            account_alias: None,
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}

/// Effect-phase sink for the steer test's standalone broker: the four-phase
/// law is pinned elsewhere (tools + e2e dispatch tests); LT4's subject is
/// steer delivery only.
pub(crate) struct DropJournal;

#[async_trait]
impl haider_tools::JournalSink for DropJournal {
    async fn append(&mut self, _payload: EventPayload) -> haider_tools::ToolResult<()> {
        Ok(())
    }
}

struct GatedProvider {
    requests: Mutex<Vec<TurnRequest>>,
    request_count: AtomicUsize,
    requests_changed: Notify,
    gate_started: Arc<Notify>,
    release_gate: Arc<Notify>,
}

impl GatedProvider {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            request_count: AtomicUsize::new(0),
            requests_changed: Notify::new(),
            gate_started: Arc::new(Notify::new()),
            release_gate: Arc::new(Notify::new()),
        }
    }

    fn requests(&self) -> Vec<TurnRequest> {
        self.requests.lock().expect("request lock").clone()
    }

    async fn wait_for_requests(&self, count: usize) {
        timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            loop {
                let changed = self.requests_changed.notified();
                if self.requests().len() >= count {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("provider request receipt arrives");
    }
}

#[async_trait]
impl Provider for GatedProvider {
    async fn capabilities(&self) -> CapabilityDoc {
        FakeProvider::new(Vec::new()).capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().expect("request lock").push(request);
        self.requests_changed.notify_waiters();
        let request_index = self.request_count.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel(4);
        if request_index == 0 {
            self.gate_started.notify_one();
            let release_gate = Arc::clone(&self.release_gate);
            tokio::spawn(async move {
                release_gate.notified().await;
                let _ = sender
                    .send(Ok(haider_protocol::provider::StreamEvent::Finish {
                        reason: FinishReason::EndTurn,
                    }))
                    .await;
            });
        } else {
            tokio::spawn(async move {
                let _ = sender
                    .send(Ok(haider_protocol::provider::StreamEvent::TextDelta {
                        text: "notice incorporated".into(),
                    }))
                    .await;
                let _ = sender
                    .send(Ok(haider_protocol::provider::StreamEvent::Finish {
                        reason: FinishReason::EndTurn,
                    }))
                    .await;
            });
        }
        Ok(receiver.into())
    }
}

/// MUTATION CHECK (LT4 — assert the COUNT, the W6 vacuous-pin lesson):
/// deliver the active-run completion as queued, skip the durable steer, or
/// double-inject it. Expected RUNTIME failure: the completion notice is
/// missing from the steered provider round, the durable steer count is not
/// EXACTLY one, the fact's delivery is not `delivered_steer`, or a second
/// prompt copy leaks (the steer-delivered fact must render `Omit`).
#[tokio::test]
async fn active_run_completion_steers_mid_turn_with_exactly_one_durable_nudge() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    // This fixture journals the background effect to `DropJournal`, outside
    // the session store. Use a repository receipt so the no-op workspace path
    // remains precise and does not fabricate provenance for that absent effect.
    std::fs::create_dir(std::path::Path::new(&cwd).join(".git")).expect("repository marker");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let provider = Arc::new(GatedProvider::new());
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: Arc::new(BrokerToolFactory),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    let session_id = create_task_session(&hub, "task-steer-session", &cwd).await;

    // A REAL provider turn, gated open so the run stays active.
    let live_run = RunId::new("task-steer-live-run");
    let accept_json = r#"{"turn":"task-steer-live"}"#;
    let accepted = hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "task-steer-live-turn".into(),
            request_digest: crate::delegation::digest_bytes(accept_json.as_bytes()),
            request_json: accept_json.into(),
            session_id: session_id.clone(),
            worker_generation: hub.worker_generation(),
            branch_id: None,
            run_id: live_run.clone(),
            agent_id: None,
            text: "hold this turn open".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("task-steer-live-queued"),
            user_event_id: EventId::new("task-steer-live-user"),
            active_event_id: EventId::new("task-steer-live-active"),
            device_id: DeviceId::new("task-steer-device"),
        })
        .await
        .expect("accept live turn");
    hub.submit_internal_turn(accepted)
        .await
        .expect("submit live turn");
    timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        provider.gate_started.notified(),
    )
    .await
    .expect("live turn reaches the provider");

    // A fast task completes WHILE the run is active. The spawn goes through
    // the facade with its own broker: acquiring a second worker lease here
    // would supersede (fence) the live supervisor's lease — in production
    // the dispatcher shares the turn's lease, which a test cannot borrow.
    let facade = TaskFacade::with_kill_grace(hub.clone(), Duration::from_millis(300));
    let mut broker = haider_tools::EffectBroker::new(
        Box::new(DropJournal),
        &cwd,
        session_id.clone(),
        hub.worker_generation(),
    )
    .expect("test broker");
    // The precise no-op above must not be pre-empted by the production 500 ms
    // receipt budget on a loaded machine: an assumed mutation has no durable
    // intent here, so its completion fact would be rejected.
    broker.set_workspace_receipt_wall_time_for_tests(haider_tools::TEST_RECEIPT_WALL_TIME);
    let mut policy = haider_tools::PermissionPolicy::default();
    policy.allow(haider_protocol::effect::EffectClass::ProcessExec);
    let spawn_result = facade
        .spawn_background(
            crate::tasks::TaskSpawnContext {
                session_id: session_id.clone(),
                run_id: live_run.clone(),
                branch_id: None,
                agent_id: None,
                call_id: "task-steer-spawn".into(),
            },
            "printf steer-payload".into(),
            None,
            Some("steered".into()),
            &mut broker,
            &policy,
        )
        .await
        .expect("background spawn while the run is live");
    let receipt: serde_json::Value =
        serde_json::from_str(&spawn_result.preview).expect("running receipt");
    assert_eq!(receipt["state"], "running");
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    let (envelope, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(completed.delivery, TaskCompletionDelivery::DeliveredSteer);
    assert_eq!(
        envelope.render.prompt,
        PromptRender::Omit,
        "the steer user message owns the ONE prompt copy"
    );

    provider.release_gate.notify_one();
    provider.wait_for_requests(2).await;
    let requests = provider.requests();
    let notice_in_round = |request: &TurnRequest| {
        request.messages.iter().any(|message| {
            message.blocks.iter().any(|block| {
                matches!(
                    block,
                    Block::Text { text }
                        if text.contains("[background task finished] steered")
                            && text.contains("steer-payload")
                )
            })
        })
    };
    assert!(
        notice_in_round(&requests[1]),
        "the completion notice reaches the steered round mid-turn"
    );

    // THE COUNT: exactly one durable steer user message carries the notice.
    let envelopes = read_all(&store, &session_id).await;
    let durable_steers = envelopes
        .iter()
        .filter(|envelope| {
            matches!(
                envelope.payload.decode_event(),
                Ok(EventPayload::UserMessage { text, mode: DeliveryMode::Steer, .. })
                    if text.contains("[background task finished] steered")
            )
        })
        .count();
    assert_eq!(durable_steers, 1, "steer delivery journals EXACTLY once");

    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let envelopes = read_all(&store, &session_id).await;
            let done = envelopes.iter().any(|envelope| {
                envelope.run_id.as_ref() == Some(&live_run)
                    && matches!(
                        envelope.payload.decode_event(),
                        Ok(EventPayload::RunState(RunState::Done))
                    )
            });
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("live turn completes after the steer");

    let _ = broker.close().await;
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK (LT7 cap + shutdown fence): drop the concurrency cap or
/// let the daemon exit without killing running pgids. Expected RUNTIME
/// failure: the ninth task starts instead of the typed refusal, or a group
/// survives `shutdown_background_tasks` / loses its Killed completion fact.
#[tokio::test]
async fn ninth_task_is_refused_and_shutdown_fence_kills_running_groups() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-cap-session", &cwd).await;
    let run_id = RunId::new("task-cap-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-cap").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-cap", &run_id).await;

    let mut tasks = Vec::new();
    for index in 0..TASK_CONCURRENCY_CAP {
        let receipt = dispatch(
            &dispatcher,
            &run_id,
            &format!("task-cap-spawn-{index}"),
            "process_exec",
            serde_json::json!({"command": "sleep 30", "background": true}),
        )
        .await;
        assert_eq!(receipt["state"], "running");
        tasks.push(TaskId::new(receipt["task_id"].as_str().expect("task id")));
    }
    assert_eq!(hub.task_registry().running_count(&session_id), 8);
    let refused = dispatch(
        &dispatcher,
        &run_id,
        "task-cap-spawn-9",
        "process_exec",
        serde_json::json!({"command": "sleep 30", "background": true}),
    )
    .await;
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["kind"], "task_cap_reached");
    assert_eq!(refused["running"], 8);
    assert_eq!(refused["cap"], 8);

    let envelopes = read_all(&store, &session_id).await;
    let pids = tasks
        .iter()
        .map(|task| started_fact(&envelopes, task).expect("started fact").1.pid)
        .collect::<Vec<_>>();
    hub.shutdown_background_tasks().await;
    for pid in &pids {
        wait_for_pgid_death(*pid).await;
    }
    assert_eq!(hub.task_registry().running_count(&session_id), 0);
    let envelopes = read_all(&store, &session_id).await;
    for task in &tasks {
        let (_, completed) = completed_fact(&envelopes, task).expect("killed completion fact");
        assert_eq!(completed.state, TaskTerminalState::Killed);
    }

    // The refusal is not sticky: capacity freed, a new task starts.
    let receipt = dispatch(
        &dispatcher,
        &run_id,
        "task-cap-after",
        "process_exec",
        serde_json::json!({"command": "printf freed", "background": true}),
    )
    .await;
    assert_eq!(receipt["state"], "running");
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    let (_, completed) = wait_for_completed(&hub, &store, &session_id, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );

    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// Historical reads retain terminal output after restart, while adoption
/// leaves unrelated completed tasks out of the live registry.
#[tokio::test]
async fn restart_adoption_loads_terminal_output_only_when_requested() {
    let profile = tempfile::tempdir().expect("task history profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("task history store");
    let hub =
        SessionHub::new(store.clone(), SessionHubConfig::default()).expect("task history hub");
    let session = create_task_session(&hub, "task-history-session", &cwd).await;
    let prior_run = RunId::new("task-history-prior-run");
    let output = b"retained task output\n";
    let artifact = hub
        .put_internal_artifact(output.to_vec())
        .await
        .expect("task output artifact");
    let mut facts = Vec::new();
    for id in 0..100 {
        let task = TaskId::new(format!("historic-{id}"));
        let started = TaskStarted {
            task: task.clone(),
            name: format!("started-{id}"),
            command: "printf retained".into(),
            pid: 999_999_990,
            started_at_ms: 1,
        };
        let mut completed: TaskCompleted = serde_json::from_value(serde_json::json!({
            "task":task,"name":format!("completed-{id}"),
            "state":{"state":"completed","exit_code":0},"elapsed_ms":2,
            "output_bytes":output.len(),"tail":"retained task output\n",
            "truncated":false,"delivery":"delivered_queued"
        }))
        .expect("terminal task fixture");
        completed.artifact = Some(artifact.clone());
        for (kind, payload) in [
            (
                "start",
                started.to_payload_value().expect("task start payload"),
            ),
            (
                "complete",
                completed
                    .to_payload_value()
                    .expect("task completion payload"),
            ),
        ] {
            facts.push(crate::tasks::test_task_fact_envelope(
                &hub,
                &session,
                &prior_run,
                &format!("task-history-{kind}-{id}"),
                payload,
            ));
        }
    }
    hub.append(&mut facts).await.expect("historic task journal");
    hub.shutdown().await.expect("prior hub shutdown");
    store.close().await.expect("prior store close");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("reopened task store");
    let hub =
        SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reopened task hub");
    let facade = TaskFacade::new(hub.clone());
    let probed = Arc::new(AtomicUsize::new(0));
    let ledger = Arc::clone(&probed);
    facade
        .adopt_session_with_probe(&session, move |_| {
            ledger.fetch_add(1, Ordering::SeqCst);
            PidLiveness::Dead
        })
        .await
        .expect("bounded terminal history adoption");
    assert_eq!(
        probed.load(Ordering::SeqCst),
        0,
        "completed tasks must never be reaped"
    );
    for id in 0..100 {
        assert!(
            hub.task_registry()
                .get(&session, &TaskId::new(format!("historic-{id}")))
                .is_none(),
            "adoption must not materialize terminal task {id}"
        );
    }
    let run = RunId::new("task-history-current-run");
    prepare_tool_run(&hub, &session, &run, "task-history-current").await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, "task-history-current", &run).await;
    let status = dispatch(
        &dispatcher,
        &run,
        "task-history-status",
        "task_output",
        serde_json::json!({"task_id":"historic-99"}),
    )
    .await;
    assert_eq!(status["name"], "completed-99");
    assert_eq!(status["state"]["state"], "completed");
    assert_eq!(status["tail"], "retained task output\n");
    let page = dispatch(
        &dispatcher,
        &run,
        "task-history-page",
        "task_output",
        serde_json::json!({"task_id":"historic-99","cursor":9}),
    )
    .await;
    assert_eq!(page["chunk"], "task output\n");
    assert_eq!(page["next_cursor"], output.len());
    assert_eq!(page["exhausted"], true);
    let killed = dispatch(
        &dispatcher,
        &run,
        "task-history-kill",
        "task_kill",
        serde_json::json!({"task_id":"historic-99"}),
    )
    .await;
    assert_eq!(killed["status"], "already_terminal");
    let unknown = dispatch(
        &dispatcher,
        &run,
        "task-history-unknown",
        "task_output",
        serde_json::json!({"task_id":"absent"}),
    )
    .await;
    assert_eq!(unknown["status"], "unknown_task");
    assert!(
        hub.task_registry()
            .get(&session, &TaskId::new("historic-0"))
            .is_none()
    );
    assert!(hub.task_registry().observe_tasks(&session).is_empty());
    dispatcher
        .close()
        .await
        .expect("task history dispatcher close");
    hub.shutdown().await.expect("task history hub close");
    store.close().await.expect("task history store close");
}

/// MUTATION CHECK (LT6): ignore the injected liveness seam, skip the stale
/// pgid kill, or journal nothing for an orphan. Expected RUNTIME failure:
/// the fake probe is never consulted (probe ledger), the live stale group
/// survives adoption, the orphan completion fact is missing, or a second
/// adoption duplicates it.
#[tokio::test]
async fn restart_adoption_reaps_stale_pgids_through_the_liveness_seam() {
    use std::os::unix::process::CommandExt as _;
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-adopt-session", &cwd).await;
    let facade = TaskFacade::with_kill_grace(hub.clone(), Duration::from_millis(200));

    // Prior-life state: a REAL still-running group and a long-dead pid, each
    // with a started fact and no completed fact.
    let mut stale = std::process::Command::new("/bin/sh");
    stale.arg("-c").arg("sleep 30");
    stale.process_group(0);
    let mut stale = stale.spawn().expect("spawn stale fixture");
    let stale_pid = i32::try_from(stale.id()).expect("stale pid fits");
    let spawn_run = RunId::new("task-adopt-prior-run");
    let mut facts = Vec::new();
    for (event_id, task, name, pid) in [
        (
            "task-started-task-adopt-live",
            "task-adopt-live",
            "stale-live",
            stale_pid,
        ),
        (
            "task-started-task-adopt-dead",
            "task-adopt-dead",
            "stale-dead",
            999_999_990,
        ),
    ] {
        let started = TaskStarted {
            task: TaskId::new(task),
            name: name.into(),
            command: "sleep 30".into(),
            pid,
            started_at_ms: 1,
        };
        facts.push(crate::tasks::test_task_fact_envelope(
            &hub,
            &session_id,
            &spawn_run,
            event_id,
            started.to_payload_value().expect("payload"),
        ));
    }
    hub.append(&mut facts)
        .await
        .expect("append prior-life facts");

    let probed = Arc::new(Mutex::new(Vec::<i32>::new()));
    let ledger = Arc::clone(&probed);
    facade
        .adopt_session_with_probe(&session_id, move |pid| {
            ledger.lock().expect("probe ledger").push(pid);
            if pid == stale_pid {
                PidLiveness::Alive
            } else {
                PidLiveness::Dead
            }
        })
        .await
        .expect("adoption");
    {
        let probed = probed.lock().expect("probe ledger");
        assert!(probed.contains(&stale_pid), "the seam judges the live pid");
        assert!(
            probed.contains(&999_999_990),
            "the seam judges the dead pid"
        );
    }
    let status = stale.wait().expect("reap stale fixture zombie");
    assert!(!status.success(), "the stale group was killed by adoption");
    wait_for_pgid_death(stale_pid).await;

    let envelopes = read_all(&store, &session_id).await;
    let (live_envelope, live_completed) =
        completed_fact(&envelopes, &TaskId::new("task-adopt-live")).expect("live orphan fact");
    assert_eq!(
        live_completed.state,
        TaskTerminalState::Failed {
            reason: "orphaned by daemon restart; stale process group termination requested".into()
        }
    );
    assert_eq!(
        live_completed.delivery,
        TaskCompletionDelivery::DeliveredQueued
    );
    assert_eq!(live_envelope.render.prompt, PromptRender::Verbatim);
    let (_, dead_completed) =
        completed_fact(&envelopes, &TaskId::new("task-adopt-dead")).expect("dead orphan fact");
    assert_eq!(
        dead_completed.state,
        TaskTerminalState::Failed {
            reason: "orphaned by daemon restart (reaper reported already dead; output lost)".into()
        }
    );
    for task in ["task-adopt-live", "task-adopt-dead"] {
        let entry = hub
            .task_registry()
            .get(&session_id, &TaskId::new(task))
            .expect("adopted registry entry");
        assert!(matches!(entry.state, TaskLiveState::Terminal(_)));
    }

    // Adoption is once-per-life: a second call must not duplicate facts.
    facade
        .adopt_session_with_probe(&session_id, |_| PidLiveness::Alive)
        .await
        .expect("idempotent adoption");
    let envelopes = read_all(&store, &session_id).await;
    let completed_count = task_facts(&envelopes)
        .into_iter()
        .filter(|(_, fact)| matches!(fact, TaskEventPayload::TaskCompleted(_)))
        .count();
    assert_eq!(completed_count, 2, "no duplicate orphan completions");

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK (LT7 fence): let session deletion leave the pgid running,
/// or let turn end (dispatcher close) kill a background task. Expected
/// RUNTIME failure: the group survives `delete_session`, dies at dispatcher
/// close, or the registry keeps the deleted session's projection.
#[tokio::test]
async fn session_delete_fence_kills_the_running_group() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "task-delete-session", &cwd).await;
    let run_id = RunId::new("task-delete-tool-run");
    prepare_tool_run(&hub, &session_id, &run_id, "task-delete").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "task-delete", &run_id).await;
    let receipt = dispatch(
        &dispatcher,
        &run_id,
        "task-delete-spawn",
        "process_exec",
        serde_json::json!({"command": "sleep 30", "background": true}),
    )
    .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    let envelopes = read_all(&store, &session_id).await;
    let pid = started_fact(&envelopes, &task).expect("started fact").1.pid;
    assert!(!pgid_dead(pid));

    terminalize_tool_run(&hub, &session_id, &run_id, "task-delete").await;
    // Turn end (dispatcher close) must NOT kill the task — esc/turn end and
    // session delete are different fences.
    dispatcher.close().await.expect("dispatcher close");
    assert!(
        !pgid_dead(pid),
        "turn end must never kill a background task"
    );

    hub.delete_session(session_id.clone())
        .await
        .expect("delete session");
    wait_for_pgid_death(pid).await;
    assert!(hub.task_registry().get(&session_id, &task).is_none());
    assert!(
        store
            .session_metadata(&session_id)
            .await
            .expect("read deleted metadata")
            .is_none()
    );

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[derive(Default)]
struct ActivityReadSink(Mutex<Vec<haider_rpc::WireFrame>>);
impl crate::session_hub::FrameSink for ActivityReadSink {
    fn try_send(
        &self,
        frame: haider_rpc::WireFrame,
    ) -> Result<(), crate::session_hub::FrameSendError> {
        self.0.lock().expect("activity frames").push(frame);
        Ok(())
    }
}

#[tokio::test]
async fn activity_observe_reads_live_process_output_without_journaling_or_cross_session_leaks() {
    use haider_rpc::{RequestBody, RequestId, ResponseBody, WireFrame};
    let profile = tempfile::tempdir().expect("profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session_id = create_task_session(&hub, "activity-running", &cwd).await;
    let other_id = create_task_session(&hub, "activity-other", &cwd).await;
    let run_id = RunId::new("activity-run");
    prepare_tool_run(&hub, &session_id, &run_id, "activity").await;
    let dispatcher = task_dispatcher(&hub, &session_id, &cwd, "activity", &run_id).await;
    let receipt = dispatch(&dispatcher, &run_id, "activity-spawn", "process_exec", serde_json::json!({
        "command":"printf 'checking crate\\n'; while [ ! -f activity-finish ]; do sleep 0.02; done",
        "background":true,
    })).await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if hub
                .task_registry()
                .observe_tasks(&session_id)
                .iter()
                .any(|task| task.last_line.as_deref() == Some("checking crate"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("real child publishes live output");
    let head = store.latest_seq(&session_id).await.expect("head");
    let sink = Arc::new(ActivityReadSink::default());
    let connection = hub
        .open_connection(
            std::collections::BTreeSet::from([haider_rpc::Capability::View]),
            sink.clone(),
            crate::accounts::ConnectionTransport::LocalSameUid,
        )
        .expect("view connection");
    connection
        .request(
            RequestId::new("activity-batch"),
            RequestBody::SessionObserveBatch {
                session_ids: vec![session_id.clone(), other_id],
                last_event_limit: 0,
                metadata_only: false,
            },
        )
        .await
        .expect("observe batch");
    let digests = sink
        .0
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match frame {
            WireFrame::Response {
                body: ResponseBody::SessionObserveBatch { digests },
                ..
            } => Some(digests.clone()),
            _ => None,
        })
        .expect("batch response");
    let live = digests[0].tasks.as_ref().expect("live task read");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].task_id, task);
    assert_eq!(live[0].last_line.as_deref(), Some("checking crate"));
    assert_eq!(live[0].bytes, 15);
    assert_eq!(digests[1].tasks, Some(vec![]), "tasks stay session scoped");
    assert_eq!(digests[0].shells.expect("shell inventory").count, 1);
    assert_eq!(
        store
            .latest_seq(&session_id)
            .await
            .expect("head after reads"),
        head,
        "activity reads must not write the journal"
    );
    connection
        .request(
            RequestId::new("activity-metadata"),
            RequestBody::SessionObserve {
                session_id: session_id.clone(),
                last_event_limit: 0,
                metadata_only: true,
            },
        )
        .await
        .expect("metadata read");
    let metadata = sink
        .0
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match frame {
            WireFrame::Response {
                body: ResponseBody::SessionObserve { digest },
                ..
            } => Some(digest.clone()),
            _ => None,
        })
        .expect("metadata response");
    assert_eq!(metadata.tasks, None);
    assert_eq!(metadata.shells, None);
    std::fs::write(workspace.path().join("activity-finish"), b"done").expect("release child");
    wait_for_completed(&hub, &store, &session_id, &task).await;
    assert!(hub.task_registry().observe_tasks(&session_id).is_empty());
    assert_eq!(hub.shell_registry().inventory().count, 0);
    connection.close().await.expect("connection close");
    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn activity_real_interleaved_pipes_cannot_split_pem_redaction() {
    let profile = tempfile::tempdir().expect("profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "activity-streams", &cwd).await;
    let run = RunId::new("activity-stream-run");
    prepare_tool_run(&hub, &session, &run, "activity-streams").await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, "activity-streams", &run).await;
    let receipt = dispatch(&dispatcher, &run, "activity-stream-spawn", "process_exec", serde_json::json!({
        "command": concat!(
            "printf '%s' '-----BEGIN '; ",
            "while [ ! -f stream-stderr ]; do sleep 0.02; done; printf 'diagnostic\\n' >&2; ",
            "while [ ! -f stream-stdout ]; do sleep 0.02; done; printf 'PRIVATE KEY-----\\nAA==\\n'; ",
            "while [ ! -f stream-finish ]; do sleep 0.02; done"
        ),
        "background":true
    })).await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    let safe_pem_bytes = u64::try_from(
        "diagnostic\n".len()
            + haider_tools::redact_output_text("-----BEGIN\x20PRIVATE KEY-----\nAA==\n").len(),
    )
    .expect("small safe capture length");
    for (expected_bytes, expected_line, release) in [
        (11, None, "stream-stderr"),
        (22, Some("diagnostic"), "stream-stdout"),
        (
            safe_pem_bytes,
            Some("[REDACTED:private_key]"),
            "stream-finish",
        ),
    ] {
        timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            loop {
                let tasks = hub.task_registry().observe_tasks(&session);
                if let Some(live) = tasks.first() {
                    assert!(!live.last_line.as_deref().unwrap_or("").contains("AA=="));
                    if live.bytes == expected_bytes {
                        assert_eq!(live.last_line.as_deref(), expected_line);
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("supervisor captures gated stream phase");
        std::fs::write(workspace.path().join(release), b"release").expect("release pipe phase");
    }
    wait_for_completed(&hub, &store, &session, &task).await;
    dispatcher.close().await.expect("dispatcher close");
    hub.shutdown().await.expect("hub close");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn background_capture_redacts_before_paging_and_completion_journaling() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let original = format!(
        "{}\n-----BEGIN\x20PRIVATE KEY-----\nAA==\n-----END PRIVATE KEY-----\nsk-abcdefghijklmnopQRSTUV",
        (0..6000)
            .map(|i| format!("line {i}: orchestration evidence\n"))
            .collect::<String>()
    );
    let original = format!("{}{original}", redaction_repair_fixture());
    std::fs::write(std::path::Path::new(&cwd).join("capture.txt"), &original).expect("fixture");
    let safe = haider_tools::redact_output_text(&original);
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "background-safe-session", &cwd).await;
    let run = RunId::new("background-safe-run");
    prepare_tool_run(&hub, &session, &run, "background-safe").await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, "background-safe", &run).await;
    let spawned = dispatch(
        &dispatcher,
        &run,
        "background-safe-spawn",
        "process_exec",
        serde_json::json!({"command": "cat capture.txt", "background": true}),
    )
    .await;
    let task = TaskId::new(spawned["task_id"].as_str().expect("task id"));
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(completed.output_bytes, safe.len() as u64);
    assert!(completed.tail.ends_with("[REDACTED:api_key]"));
    assert!(!completed.tail.contains("AA=="));
    let mut cursor = 0;
    let mut full = String::new();
    let mut pages = 0;
    loop {
        let page = dispatch(
            &dispatcher,
            &run,
            &format!("background-safe-page-{pages}"),
            "task_output",
            serde_json::json!({"task_id": task, "cursor": cursor}),
        )
        .await;
        full.push_str(page["chunk"].as_str().expect("chunk"));
        pages += 1;
        if page["exhausted"] == true {
            break;
        }
        let next = page["next_cursor"].as_u64().expect("cursor");
        assert!(next > cursor);
        cursor = next;
    }
    assert!(pages >= 3);
    assert_eq!(full, safe);
    assert_repair_secrets_absent(&full);
    assert_repair_carriers_present(&full);
    for envelope in read_all(&store, &session).await {
        let text = serde_json::to_string(&envelope).expect("journal JSON");
        assert!(!text.contains("sk-abcdefghijklmnopQRSTUV"));
        assert!(!text.contains("AA=="));
        assert_repair_secrets_absent(&text);
    }
    eprintln!(
        "background capture: safe_bytes={} pages={pages}; completion journal and pages contain no synthetic secrets",
        safe.len()
    );
    dispatcher.close().await.expect("close dispatcher");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close store");
}

/// Real shell, daemon dispatcher, journal and CAS; only synthetic credentials.
#[tokio::test]
async fn foreground_capture_pages_are_complete_secret_safe_and_session_scoped() {
    use base64::Engine as _;
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let api_key = "api_key=sk-abcdefghijklmnopQRSTUV";
    let original = format!(
        "{}\n{api_key}\n-----BEGIN\x20PRIVATE KEY-----\nAA==\n-----END PRIVATE KEY-----\nlast line\n",
        (0..6000)
            .map(|i| format!("line {i}: orchestration evidence\n"))
            .collect::<String>()
    );
    let original = format!("{}{original}", redaction_repair_fixture());
    std::fs::write(std::path::Path::new(&cwd).join("capture.txt"), &original).expect("fixture");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "capture-session", &cwd).await;
    let run = RunId::new("capture-run");
    prepare_tool_run(&hub, &session, &run, "capture").await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, "capture", &run).await;
    let outcome = dispatcher
        .execute(
            &run,
            &ItemId::new("capture-item"),
            "capture-call",
            "process_exec",
            serde_json::json!({"command": "cat capture.txt"}),
            &CancelToken::new(),
        )
        .await
        .expect("capture process");
    let ToolDispatchResult::Completed(bounded) = outcome else {
        panic!("foreground process must complete");
    };
    let result: serde_json::Value =
        serde_json::from_str(bounded.payload_text()).expect("result JSON");
    // The core normally appends this result after the process signal. Persist
    // that same fact here to exercise the restart lookup without the cache.
    let mut facts = [crate::tasks::test_task_fact_envelope(
        &hub,
        &session,
        &run,
        "capture-tool-result",
        serde_json::to_value(EventPayload::ToolResult {
            call_id: "capture-call".into(),
            result: bounded,
        })
        .expect("tool result event"),
    )];
    hub.append(&mut facts).await.expect("persist result");
    assert_eq!(result["exit_code"], 0);
    assert_repair_secrets_absent(&result.to_string());
    assert_repair_carriers_present(result["output"].as_str().expect("preview"));
    let handle = format!("capture:{}", result["effect_id"].as_str().expect("effect"));
    let preview_output = result["output"].as_str().expect("output");
    assert!(preview_output.contains("task_output("));
    assert!(preview_output.contains("omitted_bytes"));
    // ROW-63: the provider-facing paging pointer names the deterministic
    // conversation-local alias; the volatile effect handle stays only in the
    // durable envelope's `capture` field.
    assert!(
        preview_output.contains("cap:capture-call"),
        "{preview_output:?}"
    );
    assert!(
        !preview_output.contains("capture:effect"),
        "{preview_output:?}"
    );
    assert_eq!(result["capture"].as_str(), Some(handle.as_str()));
    let mut cursor = 0;
    let mut full = String::new();
    let mut pages = 0;
    loop {
        let page = dispatch(
            &dispatcher,
            &run,
            &format!("capture-page-{pages}"),
            "task_output",
            serde_json::json!({"task_id": handle, "cursor": cursor}),
        )
        .await;
        full.push_str(page["chunk"].as_str().expect("chunk"));
        pages += 1;
        if page["exhausted"] == true {
            break;
        }
        let next = page["next_cursor"].as_u64().expect("cursor");
        assert!(next > cursor);
        cursor = next;
    }
    assert!(pages >= 3);
    assert_eq!(full, haider_tools::redact_output_text(&original));
    assert!(full.contains("api_key=[REDACTED:api_key]"));
    assert_ne!(
        original.len(),
        full.len(),
        "fixture must prove byte accounting across a length-changing redaction"
    );
    let footer_suffix = "-byte secret-redacted capture is retained";
    let footer_end = preview_output
        .find(footer_suffix)
        .expect("capture-size footer");
    let advertised_bytes = preview_output[..footer_end]
        .rsplit_once("the ")
        .expect("capture-size prefix")
        .1
        .parse::<usize>()
        .expect("numeric capture size");
    assert_eq!(
        advertised_bytes,
        full.len(),
        "footer byte count must equal the redacted bytes paged to exhaustion"
    );
    assert!(!full.contains("sk-"));
    assert!(!full.contains("AA=="));
    assert_repair_secrets_absent(&full);
    assert_repair_carriers_present(&full);
    // The deterministic `cap:<call_id>` alias pages the same capture bytes.
    let alias_page = dispatch(
        &dispatcher,
        &run,
        "capture-alias-page",
        "task_output",
        serde_json::json!({"task_id": "cap:capture-call", "cursor": 0}),
    )
    .await;
    assert_eq!(alias_page["task_id"], "cap:capture-call");
    assert!(full.starts_with(alias_page["chunk"].as_str().expect("alias chunk")));
    // One unbounded turn can issue more captures than the 256-entry cache.
    // Each process signal and result is journaled before paging the first.
    for index in 0..260 {
        let call_id = format!("evict-{index}");
        let outcome = dispatcher
            .execute(
                &run,
                &ItemId::new(format!("evict-item-{index}")),
                &call_id,
                "process_exec",
                serde_json::json!({"command": format!("printf capture-{index}")}),
                &CancelToken::new(),
            )
            .await
            .expect("extra capture");
        let ToolDispatchResult::Completed(bounded) = outcome else {
            panic!("extra process must complete");
        };
        let mut facts = [crate::tasks::test_task_fact_envelope(
            &hub,
            &session,
            &run,
            &format!("evict-result-{index}"),
            serde_json::to_value(EventPayload::ToolResult {
                call_id,
                result: bounded,
            })
            .expect("result event"),
        )];
        hub.append(&mut facts).await.expect("persist extra capture");
    }
    assert!(hub.task_registry().capture(&session, &handle).is_none());
    assert!(
        hub.task_registry()
            .capture(&session, "cap:capture-call")
            .is_none()
    );
    let evicted_page = dispatch(
        &dispatcher,
        &run,
        "evicted-page",
        "task_output",
        serde_json::json!({"task_id": handle, "cursor": 0}),
    )
    .await;
    assert!(full.starts_with(evicted_page["chunk"].as_str().expect("evicted chunk")));
    let facade = TaskFacade::new(hub.clone());
    let restored = facade
        .restore_foreground_capture(&session, &handle)
        .await
        .expect("journal capture lookup");
    assert_eq!(Some(restored.as_str()), result["artifact"].as_str());
    // The alias also survives restart through the journal scan.
    let restored_alias = facade
        .restore_foreground_capture(&session, "cap:capture-call")
        .await
        .expect("journal alias lookup");
    assert_eq!(restored_alias, restored);
    eprintln!(
        "foreground capture: raw_bytes={} redacted_bytes={} pages={pages}; preview and journal secrets absent; durable lookup succeeded",
        original.len(),
        full.len()
    );
    let foreign = create_task_session(&hub, "capture-foreign", &cwd).await;
    assert!(
        TaskFacade::new(hub.clone())
            .foreground_capture_page(&foreign, &handle, Some(0))
            .await
            .is_err()
    );
    assert!(
        TaskFacade::new(hub.clone())
            .foreground_capture_page(&foreign, "cap:capture-call", Some(0))
            .await
            .is_err(),
        "alias must stay session-scoped"
    );
    for envelope in read_all(&store, &session).await {
        assert_repair_secrets_absent(&serde_json::to_string(&envelope).expect("journal"));
        if let Ok(EventPayload::Item(haider_protocol::item::ItemEvent::Delta {
            delta: haider_protocol::item::ItemDelta::CommandOutput { chunk_b64, .. },
            ..
        })) = envelope.payload.decode_event()
        {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(chunk_b64)
                .expect("journal chunk");
            let text = String::from_utf8(bytes).expect("UTF8");
            assert!(!text.contains("sk-abcdefghijklmnopQRSTUV"));
            assert!(!text.contains("AA=="));
            assert_repair_secrets_absent(&text);
        }
    }
    dispatcher.close().await.expect("close dispatcher");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close store");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("reopen store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("restart hub");
    let restarted = TaskFacade::new(hub.clone())
        .foreground_capture_page(&session, &handle, Some(0))
        .await
        .expect("capture survives restart");
    let restarted: serde_json::Value =
        serde_json::from_str(&restarted.preview).expect("restart page JSON");
    assert!(full.starts_with(restarted["chunk"].as_str().expect("restart chunk")));
    hub.shutdown().await.expect("restart shutdown");
    store.close().await.expect("restart store close");
}

fn redaction_repair_fixture() -> &'static str {
    concat!(
        "https://owner:fixturepass@example.test/repo\n",
        "postgres://owner:p%40ssw0rd@db.test/app\n",
        "password=\"abc\\\"SYNTHETICTAIL987\"\n",
        "password='abc\\'SYNTHETICTAIL987'\n",
        "password=\"abc\\\\SYNTHETICTAIL987\"\n",
        "password='abc\\\\SYNTHETICTAIL987'\n",
        "password=\"abc\nSYNTHETICTAIL987\" after\n",
        "password='abc\nSYNTHETICTAIL987' after\n",
        "password=\"abc\\\nSYNTHETICTAIL987\" after\n",
        "password='abc\\\r\nSYNTHETICTAIL987' after\n",
        "HEAD:752dfaa79475887978ffeb8eaa73134d7a933c7d\n",
        "urn:uuid:01a0e893-52bc-7def-89ab-0123456789cd\n",
        "thread-01a0e893-52bc-7def-89ab-0123456789cd\n",
        "01a0e893-52bc-7def-89ab-0123456789cd.result.md\n",
        "QmYwAPJzv5CZsnAzt8auVZRnGi2CQCqK4HCb2jdPrFAgDq\n",
        "run_id=aB3dE5fG7hI9jK1mN3pQ5rS7tU9vW1xY\n",
    )
}

fn assert_repair_secrets_absent(text: &str) {
    for secret in ["fixturepass", "p%40ssw0rd", "SYNTHETICTAIL987"] {
        assert!(!text.contains(secret), "secret {secret} leaked");
    }
}

fn assert_repair_carriers_present(text: &str) {
    for carrier in redaction_repair_fixture()
        .lines()
        .skip_while(|line| !line.starts_with("HEAD:"))
    {
        assert!(text.contains(carrier), "carrier {carrier} lost");
    }
    for authority in [
        "https://owner:[REDACTED:password]@",
        "postgres://owner:[REDACTED:password]@",
    ] {
        assert!(
            text.contains(authority),
            "username/authority lost: {authority}"
        );
    }
}

/// AX-1 wishlist #4 — `test_run` end-to-end through the ONE process
/// pipeline: same broker dispatch, same foreground capture retention, same
/// redaction consumer, same journal facts as `process_exec`; only the
/// provider-facing presentation differs (deterministic counts + verbatim
/// failures + `cap:<call_id>` alias). MUTATION CHECK: grow a second
/// execution path and the effect phases, capture handle, or redaction
/// assertions below break.
#[tokio::test]
async fn test_run_dispatch_summarizes_through_the_shared_process_pipeline() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let padding = (0..200)
        .map(|index| format!("test tests::pad_{index:03} ... ok\n"))
        .collect::<String>();
    let transcript = format!(
        "running 201 tests\n{padding}test tests::boom ... FAILED\n\nfailures:\n\n---- tests::boom stdout ----\ntoken=sk-abcdefghijklmnopQRSTUV\nassertion `left == right` failed: fixture defect\n  left: 1\n right: 2\n\nfailures:\n    tests::boom\n\ntest result: FAILED. 200 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s\n"
    );
    assert!(transcript.len() > 2_048, "must exceed the inline window");
    std::fs::write(
        std::path::Path::new(&cwd).join("fake-tests.txt"),
        &transcript,
    )
    .expect("fixture transcript");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "testrun-session", &cwd).await;
    let run = RunId::new("testrun-run");
    prepare_tool_run(&hub, &session, &run, "testrun").await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, "testrun", &run).await;
    let outcome = dispatcher
        .execute(
            &run,
            &ItemId::new("testrun-item"),
            "testrun-call",
            "test_run",
            serde_json::json!({"command": "cat fake-tests.txt; exit 101"}),
            &CancelToken::new(),
        )
        .await
        .expect("test_run dispatch");
    let ToolDispatchResult::Completed(bounded) = outcome else {
        panic!("test_run must complete under the explicit exec override");
    };
    assert_eq!(
        bounded.status,
        haider_protocol::tool::ToolResultStatus::Failed
    );
    let value: serde_json::Value =
        serde_json::from_str(bounded.payload_text()).expect("envelope JSON");
    assert_eq!(value["exit_code"], 101);
    let output = value["output"].as_str().expect("summary output");
    assert!(
        output.contains("test_run summary (format=cargo_test): 200 passed, 1 failed, 0 ignored"),
        "{output:?}"
    );
    assert!(output.contains("--- tests::boom ---"));
    // The single shared redaction consumer already scrubbed the capture;
    // the verbatim failure carries the standard marker, never the secret.
    assert!(output.contains("[REDACTED"), "{output:?}");
    assert!(!output.contains("sk-abcdefghijklmnopQRSTUV"));
    assert!(
        output.contains("assertion `left == right` failed: fixture defect"),
        "{output:?}"
    );
    // Row-63 discipline: deterministic alias only in provider-facing text;
    // the volatile handle stays in the durable envelope's capture field.
    assert!(output.contains("cap:testrun-call"), "{output:?}");
    assert!(!output.contains("capture:effect"), "{output:?}");
    let handle = value["capture"]
        .as_str()
        .expect("capture handle")
        .to_owned();
    assert!(handle.starts_with("capture:"), "{handle:?}");
    assert_eq!(value["test_summary"]["format"], "cargo_test");
    assert_eq!(value["test_summary"]["failing_tests"][0], "tests::boom");
    // The full secret-redacted transcript pages through the SAME capture
    // consumer via the deterministic alias.
    let mut cursor = 0;
    let mut full = String::new();
    loop {
        let page = dispatch(
            &dispatcher,
            &run,
            &format!("testrun-page-{cursor}"),
            "task_output",
            serde_json::json!({"task_id": "cap:testrun-call", "cursor": cursor}),
        )
        .await;
        full.push_str(page["chunk"].as_str().expect("chunk"));
        if page["exhausted"] == true {
            break;
        }
        cursor = page["next_cursor"].as_u64().expect("cursor");
    }
    assert_eq!(full, haider_tools::redact_output_text(&transcript));
    assert!(!full.contains("sk-abcdefghijklmnopQRSTUV"));
    // The brokered effect phases exist exactly as for process_exec: the
    // affordance is not a second execution path.
    let phases = process_effect_phases(&store, &session).await;
    assert!(
        phases
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. })),
        "test_run must dispatch through the effect broker"
    );
    dispatcher.close().await.expect("close dispatcher");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close store");
}

/// Permission parity: without the explicit exec override an interactive
/// session parks BOTH `process_exec` and `test_run` on the same ProcessExec
/// Ask class — neither runs, both journal an Ask verdict, and a typed grant
/// without the ProcessExec effect refuses `test_run` at the ceiling.
#[tokio::test]
async fn test_run_permission_parity_with_process_exec() {
    let profile = tempfile::tempdir().expect("profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "testrun-ask", &cwd).await;
    let run = RunId::new("testrun-ask-run");
    prepare_tool_run(&hub, &session, &run, "testrun-ask").await;
    let dispatcher = task_dispatcher_with_monitor_policy(
        &hub,
        &session,
        &cwd,
        "testrun-ask",
        &run,
        None,
        SessionInteractionModeV1::Interactive,
    )
    .await;
    let marker = workspace.path().join("testrun-ask-marker");
    let marker_command = monitor_marker_command(&marker);
    for (call, tool) in [
        ("testrun-ask-call", "test_run"),
        ("testrun-ask-process-call", "process_exec"),
    ] {
        let outcome = dispatcher
            .execute(
                &run,
                &ItemId::new(format!("{call}-item")),
                call,
                tool,
                serde_json::json!({"command": marker_command}),
                &CancelToken::new(),
            )
            .await
            .expect("Ask is a parked tool result");
        match outcome {
            ToolDispatchResult::ApprovalRequired(_) => {}
            ToolDispatchResult::Completed(result) => {
                panic!(
                    "{tool} Ask completed instead of parking: {}",
                    result.preview
                )
            }
            ToolDispatchResult::Deferred(_) => panic!("{tool} Ask became deferred"),
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!marker.exists(), "Ask must not start the command");
    let phases = process_effect_phases(&store, &session).await;
    assert!(phases.iter().any(|phase| matches!(
        phase,
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Ask { .. },
            ..
        }
    )));
    assert!(
        !phases
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
    );
    dispatcher.cancel().await.expect("cancel parked dispatcher");

    // A grant that names the tool but lacks the ProcessExec effect is a
    // completed ceiling refusal — identical to process_exec's fence.
    let fenced_session = create_task_session(&hub, "testrun-fence", &cwd).await;
    let fenced_run = RunId::new("testrun-fence-run");
    prepare_tool_run(&hub, &fenced_session, &fenced_run, "testrun-fence").await;
    let fenced = task_dispatcher_with_grant(
        &hub,
        &fenced_session,
        &cwd,
        "testrun-fence",
        &fenced_run,
        Some(haider_protocol::agent::Grant {
            tools: vec!["test_run".into()],
            effect_ceiling: vec![haider_protocol::effect::EffectClass::FsRead],
        }),
    )
    .await;
    let outcome = fenced
        .execute(
            &fenced_run,
            &ItemId::new("testrun-fence-item"),
            "testrun-fence-call",
            "test_run",
            serde_json::json!({"command": "echo fenced"}),
            &CancelToken::new(),
        )
        .await
        .expect("ceiling refusal is a completed result");
    let ToolDispatchResult::Completed(result) = outcome else {
        panic!("grant violation must be a completed dispatch result");
    };
    assert_eq!(
        result.status,
        haider_protocol::tool::ToolResultStatus::Rejected
    );
    assert!(result.preview.contains("grant_ceiling_violation"));
    fenced.close().await.expect("close fenced dispatcher");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close store");
}

fn cargo_output_fixture(body: &str) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("Cargo fixture directory");
    let program = directory.path().join("cargo");
    std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).expect("Cargo fixture");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("executable Cargo fixture");
    let quoted = format!("'{}'", program.to_string_lossy().replace('\'', "'\\''"));
    (directory, quoted)
}

#[tokio::test]
async fn unframed_shell_test_completion_uses_wave_output_route() {
    // The program produces test output before any libtest framing. The
    // recorded command still invokes Cargo in program position.
    let (_fixture, cargo) = cargo_output_fixture(
        "i=0; while [ $i -lt 80 ]; do printf 'error[E0308]: background_%s\\n --> src/lib.rs:%s:59\\n' $i $i; i=$((i+1)); done",
    );
    let command = format!("{cargo} bench");
    let (completed, bytes) = run_task_to_completion("unframed-bench", &command).await;
    let digest = completed.output_digest.expect("digest");
    assert!(
        !digest.lines().any(|line| line.starts_with("rust:")),
        "{digest}"
    );
    assert!(digest.contains("error[E0308]") && digest.contains("src/lib.rs:"));
    assert!(digest.contains("omitted") && digest.contains("task_output"));
    let expected = haider_tools::task_completion_digest_for_command(&command, &bytes, false)
        .expect("digest")
        .0;
    assert_eq!(digest, expected);
}

#[tokio::test]
async fn shell_output_route_survives_background_completion() {
    let (_fixture, cargo) =
        cargo_output_fixture("printf 'error[E0308]: mismatched types\\n --> src/lib.rs:2:43\\n'");
    for (name, command) in [
        (
            "compiler-framing",
            format!("printf 'running 1 test\\n'; {cargo} check"),
        ),
        (
            "unknown-framing",
            "printf 'running 1 test\\nerror[E0308]: printed example\\n --> src/lib.rs:2:43\\n'".to_owned(),
        ),
        (
            "test-command",
            format!("{cargo} test"),
        ),
        (
            "wrapped-test",
            "cargo() { printf 'error[E0308]: printed example\\n --> src/lib.rs:2:43\\n'; }; wrapper() { cargo test; }; wrapper cargo test".to_owned(),
        ),
    ] {
        let (completed, bytes) = run_task_to_completion(name, &command).await;
        let digest = completed.output_digest.expect("digest");
        let expected = haider_tools::task_completion_digest_for_command(&command, &bytes, false)
            .expect("digest")
            .0;
        assert_eq!(digest, expected, "{name}");
        assert!(!digest.lines().any(|line| line.starts_with("rust:")), "{digest}");
    }
}
