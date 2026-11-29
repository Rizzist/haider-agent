#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::*;
use haider_core::{BranchCreateCommand, SessionCreateCommand, SqliteStoreHandle};
use haider_protocol::EventPayload;
use haider_protocol::ids::DeviceId;
use haider_protocol::state::{RunState, WaitReason};
use std::sync::atomic::AtomicUsize;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::{oneshot as tokio_oneshot, watch as tokio_watch};
use tokio::time::timeout;

const MONITOR_REPORT_WAIT: Duration = haider_platform::TEST_WAIT_TIMEOUT;

fn monitor_report_wait() -> Duration {
    #[cfg(windows)]
    {
        // Test timing law: the outer observer covers the source interval,
        // coalescing, durable queue I/O, and delivery scheduling. Keep the
        // established three-second Unix budget, then add the monitor
        // catalog's existing ten-second delivery-attempt budget for loaded
        // Windows runners. This changes no production interval or timeout.
        MONITOR_REPORT_WAIT.saturating_add(MONITOR_DELIVERY_ATTEMPT_TIMEOUT)
    }
    #[cfg(not(windows))]
    {
        MONITOR_REPORT_WAIT
    }
}

fn monitor_retry_report_wait() -> Duration {
    monitor_report_wait().saturating_add(MONITOR_DELIVERY_RETRY_MIN)
}

#[test]
fn monitor_event_payload_rejects_unknown_variant_fields() {
    let error = serde_json::from_value::<MonitorEventPayload>(serde_json::json!({
        "kind": "process",
        "line": "ready",
        "unexpected": true,
    }))
    .expect_err("unknown process payload field must be rejected");
    assert!(error.to_string().contains("unexpected"));
}

#[tokio::test]
async fn missing_registered_agent_emits_terminal_digest() {
    let root = tempfile::tempdir().expect("store root");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(
        store.clone(),
        crate::session_hub::SessionHubConfig::default(),
    )
    .expect("hub");
    let mut watch = registration(None);
    watch.source = MonitorSource::Agent {
        agent_id: "agent-disappeared".into(),
    };
    let service = MonitorService::default();
    service.activate(hub.downgrade());
    service
        .inner
        .registry
        .insert(&watch.owner_session_id, watch.clone());
    let mut subscription = service.source_hub().subscribe(MonitorSourceKind::Agent);
    let (_cancel, cancelled) = tokio_oneshot::channel();
    let task = tokio::spawn(run_monitor_source(service.clone(), watch, cancelled));
    let event = timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("agent monitor did not publish")
        .expect("agent source closed");
    let MonitorEventPayload::Agent { payload } = event.payload else {
        panic!("missing registered child must publish an agent event");
    };
    let digest: serde_json::Value = serde_json::from_str(&payload).expect("typed digest");
    assert_eq!(digest["kind"], "child_record_missing");
    assert_eq!(digest["agent"], "agent-disappeared");
    assert_eq!(digest["terminal"], true);
    task.await.expect("agent runner ended after terminal event");
    service.shutdown().await.expect("monitor shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_task_monitor_reads_durable_fact_after_reopen() {
    let world = MonitorWorld::new("completed-task-reopen").await;
    let completed = haider_protocol::task::TaskCompleted {
        completion_consumer: None,
        task: TaskId::new("completed-task-reopen"),
        name: "durable-completion".into(),
        state: haider_protocol::task::TaskTerminalState::Completed { exit_code: Some(0) },
        elapsed_ms: 1,
        output_bytes: 20,
        output_sha256: None,
        tail: "durable-monitor-tail".into(),
        output_digest: None,
        output_digest_complete: false,
        artifact: None,
        full_output_unavailable: false,
        truncated: false,
        delivery: haider_protocol::task::TaskCompletionDelivery::DeliveredQueued,
        workspace_mutation: None,
    };
    let started = haider_protocol::task::TaskStarted {
        task: completed.task.clone(),
        name: completed.name.clone(),
        command: "fixture completed task".into(),
        pid: i32::MAX,
        started_at_ms: 1,
    };
    let mut facts = [
        monitor_envelope(
            &world.session,
            Some(&world.run),
            None,
            None,
            "completed-task-reopen-start",
            world.hub.device_id(),
            world.hub.worker_generation(),
            started.to_payload_value().unwrap(),
        ),
        monitor_envelope(
            &world.session,
            Some(&world.run),
            None,
            None,
            "completed-task-reopen-end",
            world.hub.device_id(),
            world.hub.worker_generation(),
            completed.to_payload_value().unwrap(),
        ),
    ];
    world.hub.append(&mut facts).await.unwrap();
    // Leave an independent live start for the next daemon life to recover.
    let orphan = haider_protocol::task::TaskStarted {
        task: TaskId::new("monitor-reopen-orphan"),
        name: "recovering orphan".into(),
        command: "fixture orphan".into(),
        pid: 999_999_990,
        started_at_ms: 1,
    };
    let mut orphan_facts = [monitor_envelope(
        &world.session,
        Some(&world.run),
        None,
        None,
        "monitor-reopen-orphan-start",
        world.hub.device_id(),
        world.hub.worker_generation(),
        orphan.to_payload_value().unwrap(),
    )];
    world.hub.append(&mut orphan_facts).await.unwrap();
    let MonitorWorld {
        store,
        hub,
        session,
        lease,
        _root: root,
        ..
    } = world;
    drop(lease);
    hub.shutdown().await.unwrap();
    drop(hub);
    store.close().await.unwrap();

    let store = SqliteStoreHandle::open(root.path()).await.unwrap();
    let hub = SessionHub::new(
        store.clone(),
        crate::session_hub::SessionHubConfig::default(),
    )
    .unwrap();
    let gate = crate::task_recovery_test_support::RecoveryGate::default();
    let worker_gate = gate.clone();
    let facade = crate::tasks::TaskFacade::new(hub.clone());
    let worker_facade = facade.clone();
    let recovery_session = session.clone();
    let recovery = tokio::spawn(async move {
        worker_facade
            .adopt_session_with_probe(&recovery_session, move |pid| worker_gate.probe(pid))
            .await
    });
    timeout(monitor_report_wait(), gate.entered.notified())
        .await
        .expect("orphan recovery entered");
    let owned = timeout(
        monitor_report_wait(),
        facade.owns_task(&session, &completed.task),
    )
    .await;
    assert!(hub.task_registry().get(&session, &completed.task).is_none());
    let service = MonitorService::default();
    service.activate(hub.downgrade());
    let mut watch = registration(None);
    watch.owner_session_id = session.clone();
    watch.source = MonitorSource::Task {
        task_id: completed.task.to_string(),
    };
    service.inner.registry.insert(&session, watch.clone());
    let mut subscription = service.source_hub().subscribe(MonitorSourceKind::Task);
    let (cancel, cancelled) = tokio_oneshot::channel();
    let runner = tokio::spawn(run_monitor_source(service.clone(), watch, cancelled));
    let observed = timeout(monitor_report_wait(), subscription.recv()).await;
    let _ = cancel.send(());
    timeout(monitor_report_wait(), runner)
        .await
        .unwrap()
        .unwrap();
    let extra = subscription.try_recv();
    let cache_empty = hub.task_registry().get(&session, &completed.task).is_none();
    gate.release();
    recovery.await.unwrap().unwrap();
    assert!(owned.expect("durable ownership stays responsive").unwrap());
    service.shutdown().await.unwrap();
    hub.shutdown().await.unwrap();
    store.close().await.unwrap();

    let event = observed
        .expect("completed task monitor must publish its durable fact after reopen")
        .expect("task source remains open until completion");
    let MonitorEventPayload::Task { payload } = event.payload else {
        panic!("completed task monitor must publish a task event");
    };
    let actual: haider_protocol::task::TaskCompleted = serde_json::from_str(&payload).unwrap();
    assert_eq!(actual, completed);
    assert!(
        extra.is_err(),
        "one completed handle publishes exactly once"
    );
    assert!(
        cache_empty,
        "monitor completion must not restore terminal task cache"
    );
}

#[test]
fn monitor_prompt_has_one_json_fence_even_when_event_data_contains_delimiters() {
    let payload = "[REDACTED:high_entropy] ``` </monitor-event> &";
    let report = MonitorReport {
        report_id: "fixture-report".into(),
        monitor_id: "fixture-monitor".into(),
        session_id: SessionId::new("fixture-session"),
        branch_id: None,
        agent_id: None,
        source: MonitorSourceKind::File,
        occurrence: MonitorOccurrence::Once,
        status: MonitorReportStatus::Matched,
        events: vec![MonitorEvent {
            sequence: 1,
            observed_at_ms: 1,
            payload: MonitorEventPayload::File {
                payload: payload.into(),
            },
            target_monitor_id: None,
        }],
        coalesced_count: 1,
        omitted_count: 0,
        action: MonitorAction {
            report: true,
            follow_up: None,
        },
    };
    let text = report.prompt_text();
    assert_eq!(text.matches("```json\n").count(), 1);
    assert_eq!(text.matches("\n```\n").count(), 1);
    assert_eq!(text.matches("</monitor-event>").count(), 1);
    let body = text
        .split_once("```json\n")
        .expect("opening fence")
        .1
        .split_once("\n```\n")
        .expect("closing fence")
        .0;
    let json: serde_json::Value = serde_json::from_str(body).expect("fenced JSON");
    assert_eq!(json["events"][0]["payload"]["payload"], payload);
    assert_eq!(json["type"], "monitor_event");
}

pub(super) fn registration(filter: Option<MonitorFilter>) -> MonitorRegistration {
    MonitorRegistration {
        monitor_id: "monitor-test".into(),
        owner_session_id: SessionId::new("session-monitor-test"),
        source: MonitorSource::Sms,
        filter,
        action: MonitorAction {
            report: true,
            follow_up: None,
        },
        occurrence: MonitorOccurrence::Every,
        created_at_ms: 1,
        activated_at_ms: 1,
        start_sequence: 0,
        expires_at_ms: None,
        branch_id: None,
        agent_id: None,
        paused: false,
        exited: false,
        workspace_root: None,
        approved_command: None,
        approved_file_path: None,
    }
}

fn sms(address: &str, body: &str) -> MonitorEvent {
    MonitorEvent {
        sequence: 1,
        observed_at_ms: 2,
        payload: MonitorEventPayload::Sms(SmsIncomingEvent {
            address: address.into(),
            body: body.into(),
            received_at_ms: 3,
        }),
        target_monitor_id: None,
    }
}

pub(super) fn test_report(
    report_id: &str,
    body: &str,
    status: MonitorReportStatus,
) -> MonitorReport {
    MonitorReport {
        report_id: report_id.into(),
        monitor_id: "monitor-test".into(),
        session_id: SessionId::new("session-monitor-test"),
        branch_id: None,
        agent_id: None,
        source: MonitorSourceKind::Sms,
        occurrence: MonitorOccurrence::Every,
        status,
        events: vec![sms("+1", body)],
        coalesced_count: 1,
        omitted_count: 0,
        action: MonitorAction {
            report: true,
            follow_up: None,
        },
    }
}

#[test]
fn filter_matching_is_typed_case_aware_and_source_scoped() {
    let body = registration(Some(MonitorFilter {
        field: MonitorFilterField::Body,
        operator: MonitorFilterOperator::Contains,
        value: "DEPLOY".into(),
        case_sensitive: false,
    }));
    assert!(monitor_matches(&body, &sms("+1", "deploy complete")));
    assert!(!monitor_matches(&body, &sms("+1", "build running")));

    let address = registration(Some(MonitorFilter {
        field: MonitorFilterField::Address,
        operator: MonitorFilterOperator::Equals,
        value: "+1555".into(),
        case_sensitive: true,
    }));
    assert!(monitor_matches(&address, &sms("+1555", "hello")));
    assert!(!monitor_matches(&address, &sms("+1666", "hello")));
}

#[test]
fn event_time_fences_registration_and_inclusive_expiry() {
    let mut watch = registration(None);
    watch.created_at_ms = 10;
    watch.activated_at_ms = 15;
    watch.start_sequence = 5;
    watch.expires_at_ms = Some(20);

    let mut before_registration = sms("+1", "before");
    before_registration.sequence = 99;
    before_registration.observed_at_ms = 14;
    assert!(!monitor_matches(&watch, &before_registration));

    let mut at_activation = before_registration.clone();
    at_activation.sequence = 5;
    at_activation.observed_at_ms = 15;
    assert!(!monitor_matches(&watch, &at_activation));

    let mut after_registration = at_activation.clone();
    after_registration.sequence = 6;
    assert!(monitor_matches(&watch, &after_registration));

    let mut at_expiry = after_registration.clone();
    at_expiry.observed_at_ms = 20;
    assert!(monitor_matches(&watch, &at_expiry));

    let mut after_expiry = at_expiry;
    after_expiry.observed_at_ms = 21;
    assert!(!monitor_matches(&watch, &after_expiry));
}

#[tokio::test]
async fn source_publish_seam_is_instance_scoped_and_bounded() {
    let first = MonitorSourceHub::new();
    let second = MonitorSourceHub::new();
    let mut subscription = first.subscribe(MonitorSourceKind::Sms);
    let receipt = publish_sms_incoming(&first, "+1555", "wake", 10).unwrap();
    assert_eq!(receipt.subscriber_count, 1);
    let event = subscription.recv().await.unwrap();
    assert_eq!(event.sequence, 1);
    assert!(matches!(
        event.payload,
        MonitorEventPayload::Sms(SmsIncomingEvent {
            ref address,
            ref body,
            received_at_ms: 10,
        }) if address == "+1555" && body == "wake"
    ));

    let other = publish_sms_incoming(&second, "+1555", "isolated", 11).unwrap();
    assert_eq!(other.subscriber_count, 0);
    assert!(publish_sms_incoming(&first, "x", &"b".repeat(MAX_SMS_BODY_BYTES + 1), 1).is_err());
}

#[test]
fn journal_fold_registers_lists_and_removes() {
    let registry = MonitorRegistry::default();
    let session = SessionId::new("session-monitor-test");
    let watch = registration(None);
    registry.install(session.clone(), BTreeMap::new(), BTreeMap::new());
    registry.insert(&session, watch.clone());
    assert_eq!(registry.snapshot(&session), vec![watch]);
    assert!(registry.remove(&session, "monitor-test").is_some());
    assert!(registry.snapshot(&session).is_empty());
}

#[test]
fn durable_queue_order_beats_equal_or_rollback_wall_clock_on_adoption() {
    let session = SessionId::new("session-monitor-test");
    let active = PendingMonitorReport {
        report: test_report("z-active", "first", MonitorReportStatus::Matched),
        terminal_reason: None,
        queue_order: 7,
        queued_at_ms: 100,
    };
    let follow_up = PendingMonitorReport {
        report: test_report("a-follow-up", "second", MonitorReportStatus::RateLimited),
        terminal_reason: Some(MonitorRemovalReason::RateLimited),
        queue_order: 8,
        // A rolled-back wall clock and lexically earlier id must not let
        // the terminal follow-up overtake the active report on restart.
        queued_at_ms: 1,
    };
    let mut pending = BTreeMap::new();
    pending.insert(active.report.report_id.clone(), active.clone());
    pending.insert(follow_up.report.report_id.clone(), follow_up.clone());
    assert_eq!(oldest_pending_per_monitor(&pending), vec![active.clone()]);
    let mut equal_time = follow_up.clone();
    equal_time.queued_at_ms = active.queued_at_ms;
    pending.insert(equal_time.report.report_id.clone(), equal_time);
    assert_eq!(oldest_pending_per_monitor(&pending), vec![active.clone()]);
    pending.insert(follow_up.report.report_id.clone(), follow_up.clone());

    let registry = MonitorRegistry::default();
    registry.install(session.clone(), BTreeMap::new(), pending);
    assert_eq!(
        registry.pending_for_monitor(&session, "monitor-test"),
        vec![active, follow_up]
    );
}

#[test]
fn pre_durable_retry_queue_is_bounded_and_coalesces_its_follow_up() {
    let watch = registration(None);
    let mut queue = EnqueueRetryQueue::default();
    for (id, body) in [
        ("retry-first", "first"),
        ("retry-second", "second"),
        ("retry-third", "third"),
    ] {
        queue.push(EnqueueRetryItem {
            registration: watch.clone(),
            report: test_report(id, body, MonitorReportStatus::Matched),
            terminal_reason: None,
            wait_for_source_sequence: None,
        });
    }
    assert_eq!(queue.items.len(), 2);
    assert_eq!(queue.items[0].report.report_id, "retry-first");
    assert_eq!(queue.items[1].report.report_id, "retry-second");
    assert_eq!(queue.items[1].report.coalesced_count, 2);
    assert!(queue.items[1].report.events.iter().any(|event| {
        matches!(&event.payload, MonitorEventPayload::Sms(sms) if sms.body == "third")
    }));

    queue.push(EnqueueRetryItem {
        registration: watch,
        report: test_report("retry-terminal", "stop", MonitorReportStatus::RateLimited),
        terminal_reason: Some(MonitorRemovalReason::RateLimited),
        wait_for_source_sequence: None,
    });
    assert_eq!(queue.items.len(), 2);
    assert_eq!(
        queue.items[1].terminal_reason,
        Some(MonitorRemovalReason::RateLimited)
    );
    assert_eq!(
        queue.items[1].report.status,
        MonitorReportStatus::RateLimited
    );
    assert_eq!(queue.items[1].report.coalesced_count, 3);
}

#[test]
fn report_event_and_prompt_bounds_are_explicit() {
    let mut events = Vec::new();
    for sequence in 0..(MAX_MONITOR_REPORT_EVENTS + 3) {
        let mut event = sms("+1", &"x".repeat(MAX_REPORT_BODY_CHARS + 10));
        event.sequence = sequence as u64;
        events.push(event);
    }
    let watch = registration(None);
    let session = SessionId::new("session-report");
    let coalesced_count = events.len();
    let omitted_count = events.len().saturating_sub(MAX_MONITOR_REPORT_EVENTS);
    events.truncate(MAX_MONITOR_REPORT_EVENTS);
    let report = MonitorReport {
        report_id: "report".into(),
        monitor_id: watch.monitor_id,
        session_id: session,
        branch_id: None,
        agent_id: None,
        source: MonitorSourceKind::Sms,
        occurrence: MonitorOccurrence::Every,
        status: MonitorReportStatus::Matched,
        events,
        coalesced_count,
        omitted_count,
        action: watch.action,
    };
    assert_eq!(report.events.len(), MAX_MONITOR_REPORT_EVENTS);
    assert_eq!(report.omitted_count, 3);
    assert!(report.prompt_text().contains("monitor_event"));
}

#[test]
fn client_availability_is_exhaustive_and_does_not_invent_adapters() {
    use haider_rpc::{
        MonitorSourceAvailabilityStateWire as Availability, MonitorSourceKindWire as Source,
    };

    assert_eq!(
        monitor_source_availability(),
        vec![
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Sms,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Task,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Agent,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Process,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::File,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Poll,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Timer,
                availability: Availability::Available,
            },
            haider_rpc::MonitorSourceAvailabilityWire {
                source: Source::Cli,
                availability: Availability::Available,
            },
        ]
    );
    assert_eq!(monitor_control_policy().list, haider_rpc::Capability::View);
    assert_eq!(monitor_control_policy().watch, haider_rpc::Capability::View);
    assert_eq!(
        monitor_control_policy().register,
        haider_rpc::Capability::Control
    );
    assert!(monitor_control_policy().register_requires_control_attachment);
    assert_eq!(
        monitor_control_policy().remove,
        haider_rpc::Capability::Control
    );
    assert!(monitor_control_policy().remove_requires_control_attachment);
    assert!(monitor_control_policy().update_requires_control_attachment);
    assert!(monitor_control_policy().pause_requires_control_attachment);
    assert!(monitor_control_policy().resume_requires_control_attachment);
    assert!(monitor_control_policy().trigger_requires_control_attachment);

    assert!(matches!(
        monitor_store_rejection(MonitorError::StoreUnavailable {
            message: "transient".into(),
            retryable: true,
        }),
        haider_rpc::MonitorControlRejectionWire::StoreUnavailable {
            retryable: true,
            ..
        }
    ));
    assert!(matches!(
        monitor_store_rejection(MonitorError::Store("invalid receipt shape".into())),
        haider_rpc::MonitorControlRejectionWire::StoreUnavailable {
            retryable: false,
            ..
        }
    ));
}

#[test]
fn client_delivery_projects_durable_report_with_cursor_and_dedupe() {
    let session = SessionId::new("session-delivery-projection");
    let mut report = test_report(
        "report-projection",
        "bounded body",
        MonitorReportStatus::Matched,
    );
    report.session_id = session.clone();
    report.coalesced_count = 5;
    report.omitted_count = 4;
    let pending = PendingMonitorReport {
        report,
        terminal_reason: None,
        queue_order: 11,
        queued_at_ms: 17,
    };
    let mut envelope = monitor_envelope(
        &session,
        None,
        None,
        None,
        "monitor-report-projection",
        DeviceId::new("monitor-report-device"),
        9,
        MonitorJournalEvent::MonitorReportPending { pending }
            .to_value()
            .expect("encode monitor report"),
    );
    envelope.seq = 41;

    let delivery = monitor_delivery_report(&envelope).expect("monitor delivery projection");
    assert_eq!(delivery.report_id, "report-projection");
    assert_eq!(delivery.session_id, session);
    assert_eq!(delivery.cursor, 41);
    assert_eq!(delivery.coalesced_count, 5);
    assert_eq!(delivery.omitted_count, 4);
    assert_eq!(delivery.events.len(), 1);
    assert_eq!(delivery.dedupe.report_key, "report-projection");
    assert!(
        delivery
            .dedupe
            .delivery_key
            .starts_with("monitor-delivery-")
    );

    envelope.session_id = SessionId::new("fork-copy");
    assert!(monitor_delivery_report(&envelope).is_none());
}

pub(super) struct MonitorWorld {
    pub(super) store: SqliteStoreHandle,
    pub(super) hub: SessionHub,
    pub(super) session: SessionId,
    pub(super) run: RunId,
    pub(super) lease: HubStoreHandle,
    pub(super) _root: tempfile::TempDir,
}

impl MonitorWorld {
    pub(super) async fn new(label: &str) -> Self {
        let root = tempfile::tempdir().expect("temporary monitor profile");
        let store = SqliteStoreHandle::open(root.path())
            .await
            .expect("monitor store");
        let hub = SessionHub::new(
            store.clone(),
            crate::session_hub::SessionHubConfig::default(),
        )
        .expect("monitor hub");
        // Production activates after installing WorkerManager. These
        // subsystem tests intentionally exercise the sink seam directly.
        hub.inner_monitor().activate(hub.downgrade());
        let session = SessionId::new(format!("monitor-session-{label}"));
        let device = DeviceId::new(format!("monitor-device-{label}"));
        let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
            .expect("canonical cwd")
            .to_string_lossy()
            .into_owned();
        hub.create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: format!("monitor-create-{label}"),
            request_digest: format!("monitor-create-{label}-digest"),
            request_json: format!(r#"{{"session":"{label}"}}"#),
            session_id: session.clone(),
            cwd,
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
            event_id: EventId::new(format!("monitor-created-{label}")),
            device_id: device.clone(),
        })
        .await
        .expect("create monitor session");
        let run = RunId::new(format!("monitor-tool-run-{label}"));
        hub.accept_internal_turn(TurnAcceptCommand {
            command_id: format!("monitor-tool-submit-{label}"),
            request_digest: format!("monitor-tool-submit-{label}-digest"),
            request_json: format!(r#"{{"turn":"{label}"}}"#),
            session_id: session.clone(),
            worker_generation: store.worker_generation(),
            run_id: run.clone(),
            agent_id: None,
            branch_id: None,
            text: "register a monitor".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new(format!("monitor-tool-queued-{label}")),
            user_event_id: EventId::new(format!("monitor-tool-user-{label}")),
            active_event_id: EventId::new(format!("monitor-tool-active-{label}")),
            device_id: device,
        })
        .await
        .expect("accept monitor tool turn");
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("monitor worker lease");
        Self {
            store,
            hub,
            session,
            run,
            lease,
            _root: root,
        }
    }

    pub(super) fn coordinates(&self, call: &str) -> MonitorToolCoordinates {
        MonitorToolCoordinates {
            run_id: self.run.clone(),
            branch_id: None,
            agent_id: None,
            call_id: call.to_owned(),
            device_id: DeviceId::new(format!("monitor-call-{call}")),
            workspace_root: self._root.path().to_string_lossy().into_owned(),
            approved_command: None,
            approved_file_path: None,
        }
    }

    pub(super) async fn execute(&self, call: &str, request: MonitorRequest) -> BoundedResult {
        self.hub
            .execute_monitor_tool(&self.lease, self.coordinates(call), request)
            .await
            .expect("execute monitor tool")
    }

    async fn register(
        &self,
        call: &str,
        filter: Option<MonitorFilter>,
        occurrence: MonitorOccurrence,
    ) -> String {
        self.register_with_lifetime(call, filter, occurrence, MonitorLifetime::Session)
            .await
    }

    async fn register_with_lifetime(
        &self,
        call: &str,
        filter: Option<MonitorFilter>,
        occurrence: MonitorOccurrence,
        lifetime: MonitorLifetime,
    ) -> String {
        let result = self
            .execute(
                call,
                MonitorRequest::Register {
                    source: MonitorSource::Sms,
                    filter,
                    action: MonitorAction {
                        report: true,
                        follow_up: Some("react to this SMS".into()),
                    },
                    occurrence,
                    lifetime,
                },
            )
            .await;
        assert_eq!(result.status, ToolResultStatus::Completed);
        serde_json::from_str::<serde_json::Value>(&result.preview)
            .expect("registration preview")
            .get("monitor_id")
            .and_then(serde_json::Value::as_str)
            .expect("monitor id")
            .to_owned()
    }

    async fn wait_for_count(&self, expected: usize) -> BoundedResult {
        timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            loop {
                let result = self.execute("list-poll", MonitorRequest::List).await;
                let count = serde_json::from_str::<serde_json::Value>(&result.preview)
                    .expect("monitor list preview")
                    .get("count")
                    .and_then(serde_json::Value::as_u64)
                    .expect("monitor list count") as usize;
                if count == expected {
                    break result;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("monitor count did not converge")
    }

    fn install_canonical_test_sink(&self, sink: Arc<dyn MonitorDeliverySink>) {
        *self
            .hub
            .inner_monitor()
            .inner
            .sink
            .write()
            .unwrap_or_else(PoisonError::into_inner) = sink;
    }
}

/// A stopped run remains barred after the session guard is gone. Exercise
/// the actual monitor tool path, including its rejected result, rather than
/// only the fence registry's predicate.
#[tokio::test]
async fn stopped_run_registration_is_rejected_after_fence_drop_until_terminal_observation() {
    let world = MonitorWorld::new("stopped-run-registration").await;
    world
        .lease
        .append(&mut [monitor_envelope(
            &world.session,
            Some(&world.run),
            None,
            None,
            "stopped-run-cancelling",
            world.hub.device_id(),
            world.hub.worker_generation(),
            serde_json::to_value(EventPayload::RunState(RunState::Cancelling)).unwrap(),
        )])
        .await
        .unwrap();
    let fences = world.hub.inner_monitor().stop_fences().clone();
    let fence = fences.fence(&world.session, std::slice::from_ref(&world.run), &[]);
    fences.mark_run_stopped(&world.session, &world.run);
    drop(fence);
    assert!(!fences.session_fenced(&world.session));
    let request = MonitorRequest::Register {
        source: MonitorSource::Sms,
        filter: None,
        action: MonitorAction {
            report: true,
            follow_up: None,
        },
        occurrence: MonitorOccurrence::Every,
        lifetime: MonitorLifetime::Session,
    };
    let refused = world.execute("stopped-after-drop", request.clone()).await;
    assert_eq!(refused.status, ToolResultStatus::Rejected);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&refused.preview).unwrap()["status"],
        "subagent_stopping"
    );
    assert!(
        world
            .execute("stopped-list", MonitorRequest::List)
            .await
            .preview
            .contains("\"count\":0")
    );
    world
        .lease
        .append(&mut [monitor_envelope(
            &world.session,
            Some(&world.run),
            None,
            None,
            "stopped-run-terminal",
            world.hub.device_id(),
            world.hub.worker_generation(),
            serde_json::to_value(EventPayload::RunState(RunState::Cancelled)).unwrap(),
        )])
        .await
        .unwrap();
    fences.forget_stopped_run(&world.session, &world.run);
    let admitted = world.execute("new-after-terminal", request.clone()).await;
    assert_eq!(admitted.status, ToolResultStatus::Completed);
    let next_run = RunId::new("new-run-after-stopped-run");
    world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "new-run-after-stop-command".into(),
            request_digest: "new-run-after-stop-digest".into(),
            request_json: r#"{"new_run":"after_stop"}"#.into(),
            session_id: world.session.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: next_run.clone(),
            agent_id: None,
            branch_id: None,
            text: "new unrelated work".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("new-run-after-stop-queued"),
            user_event_id: EventId::new("new-run-after-stop-user"),
            active_event_id: EventId::new("new-run-after-stop-active"),
            device_id: world.hub.device_id(),
        })
        .await
        .expect("accept new run after stop");
    let mut coordinates = world.coordinates("new-run-register");
    coordinates.run_id = next_run;
    let fresh = world
        .hub
        .execute_monitor_tool(&world.lease, coordinates, request)
        .await
        .expect("new run monitor registration");
    assert_eq!(fresh.status, ToolResultStatus::Completed);
}

#[tokio::test]
async fn monitor_registration_in_other_session_succeeds_while_stop_fence_is_held() {
    let world = MonitorWorld::new("unrelated-fence").await;
    let other = SessionId::new("another-subagent-being-stopped");
    let _fence = world.hub.inner_monitor().stop_fences().fence(
        &other,
        std::slice::from_ref(&world.run),
        &[],
    );
    let result = world
        .execute(
            "unrelated-register",
            MonitorRequest::Register {
                source: MonitorSource::Sms,
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await;
    assert_eq!(result.status, ToolResultStatus::Completed);
}

struct CapturingSink {
    reports: tokio_mpsc::UnboundedSender<MonitorReport>,
}

struct FailOnceSink {
    attempts: Arc<AtomicUsize>,
    reports: tokio_mpsc::UnboundedSender<MonitorReport>,
}

struct GatedSink {
    reports: tokio_mpsc::UnboundedSender<MonitorReport>,
    started: StdMutex<Option<tokio_oneshot::Sender<()>>>,
    release: tokio_watch::Receiver<bool>,
}

#[async_trait]
impl MonitorDeliverySink for FailOnceSink {
    async fn deliver(
        &self,
        _session: &SessionId,
        report: MonitorReport,
    ) -> Result<MonitorDeliveryReceipt, MonitorError> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MonitorError::Delivery("injected first failure".into()));
        }
        self.reports
            .send(report)
            .map_err(|_| MonitorError::Delivery("test report receiver was dropped".into()))?;
        Ok(MonitorDeliveryReceipt {
            durable: true,
            handed_off: true,
            disposition: "captured",
        })
    }
}

#[async_trait]
impl MonitorDeliverySink for CapturingSink {
    async fn deliver(
        &self,
        _session: &SessionId,
        report: MonitorReport,
    ) -> Result<MonitorDeliveryReceipt, MonitorError> {
        self.reports
            .send(report)
            .map_err(|_| MonitorError::Delivery("test report receiver was dropped".into()))?;
        Ok(MonitorDeliveryReceipt {
            durable: true,
            handed_off: true,
            disposition: "captured",
        })
    }
}

#[async_trait]
impl MonitorDeliverySink for GatedSink {
    async fn deliver(
        &self,
        _session: &SessionId,
        report: MonitorReport,
    ) -> Result<MonitorDeliveryReceipt, MonitorError> {
        self.reports
            .send(report)
            .map_err(|_| MonitorError::Delivery("test report receiver was dropped".into()))?;
        if let Some(started) = self
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = started.send(());
        }
        let mut release = self.release.clone();
        while !*release.borrow() {
            release
                .changed()
                .await
                .map_err(|_| MonitorError::Delivery("test delivery gate was dropped".into()))?;
        }
        Ok(MonitorDeliveryReceipt {
            durable: true,
            handed_off: true,
            disposition: "captured",
        })
    }
}

#[tokio::test]
async fn register_list_remove_and_durable_readoption() {
    let world = MonitorWorld::new("crud").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let replayed_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    assert_eq!(replayed_id, monitor_id);
    assert!(world.wait_for_count(1).await.preview.contains(&monitor_id));
    let altered = world
        .hub
        .execute_monitor_tool(
            &world.lease,
            world.coordinates("register"),
            MonitorRequest::Register {
                source: MonitorSource::Sms,
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: Some("different replay".into()),
                },
                occurrence: MonitorOccurrence::Once,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await
        .expect_err("changed replay must conflict");
    assert!(altered.to_string().contains("different arguments"));
    let listed = world.execute("list", MonitorRequest::List).await;
    assert!(listed.preview.contains(&monitor_id));

    // Drop only the projection; the next list must fold the durable facts.
    world
        .hub
        .inner_monitor()
        .inner
        .registry
        .forget_session(&world.session);
    let readopted = world.execute("readopt", MonitorRequest::List).await;
    assert!(readopted.preview.contains(&monitor_id));

    let removed = world
        .execute(
            "remove",
            MonitorRequest::Remove {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert!(removed.preview.contains("removed"));
    let replayed_remove = world
        .execute(
            "remove",
            MonitorRequest::Remove {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(replayed_remove, removed);
    let empty = world.execute("empty", MonitorRequest::List).await;
    assert!(empty.preview.contains(r#""count":0"#));
}

/// MUTATION CHECK: scope a command receipt to one session/method or skip
/// the session-local recovery receipt. Expected runtime failure: replay
/// diverges or the cross-method reuse stops returning CommandConflict.
#[tokio::test]
async fn client_control_reuses_registry_and_replays_typed_receipts() {
    let world = MonitorWorld::new("client-control").await;
    let generation = world.hub.worker_generation();
    let request = MonitorClientRegistrationRequest {
        command_id: haider_rpc::CommandId::new("monitor-client-register"),
        session_id: world.session.clone(),
        worker_generation: generation,
        source: haider_rpc::MonitorSourceWire::Sms,
        filter: None,
        action: haider_rpc::MonitorActionWire {
            report: true,
            follow_up: Some("react to this SMS".into()),
        },
        occurrence: haider_rpc::MonitorOccurrenceWire::Every,
        lifetime: haider_rpc::MonitorLifetimeWire::Session,
    };
    let receipt = world
        .hub
        .inner_monitor()
        .client_register(&world.hub, request.clone())
        .await;
    let monitor_id = match &receipt.outcome {
        haider_rpc::MonitorRegisterOutcomeWire::Registered { monitor } => {
            monitor.monitor_id.clone()
        }
        other => panic!("expected registered receipt, got {other:?}"),
    };
    let replay = world
        .hub
        .inner_monitor()
        .client_register(&world.hub, request.clone())
        .await;
    assert_eq!(replay, receipt);

    let mut cross_session_request = request;
    cross_session_request.session_id = SessionId::new("monitor-session-other");
    let cross_session = world
        .hub
        .inner_monitor()
        .client_register(&world.hub, cross_session_request)
        .await;
    assert!(matches!(
        cross_session.outcome,
        haider_rpc::MonitorRegisterOutcomeWire::Rejected {
            rejection: haider_rpc::MonitorControlRejectionWire::CommandConflict
        }
    ));

    let cross_method = world
        .hub
        .inner_monitor()
        .client_remove(
            &world.hub,
            haider_rpc::CommandId::new("monitor-client-register"),
            world.session.clone(),
            generation,
            monitor_id.clone(),
        )
        .await;
    assert!(matches!(
        cross_method.outcome,
        haider_rpc::MonitorRemoveOutcomeWire::Rejected {
            rejection: haider_rpc::MonitorControlRejectionWire::CommandConflict
        }
    ));

    let listed = world
        .hub
        .inner_monitor()
        .client_list(&world.hub, world.session.clone())
        .await;
    match listed.outcome {
        haider_rpc::MonitorListOutcomeWire::Listed { monitors } => {
            assert_eq!(monitors.len(), 1);
            assert_eq!(monitors[0].monitor_id, monitor_id);
        }
        other => panic!("expected monitor list, got {other:?}"),
    }

    let removed = world
        .hub
        .inner_monitor()
        .client_remove(
            &world.hub,
            haider_rpc::CommandId::new("monitor-client-remove"),
            world.session.clone(),
            generation,
            monitor_id.clone(),
        )
        .await;
    assert_eq!(
        removed.outcome,
        haider_rpc::MonitorRemoveOutcomeWire::Removed {
            monitor_id: monitor_id.clone(),
        }
    );
    let replayed_remove = world
        .hub
        .inner_monitor()
        .client_remove(
            &world.hub,
            haider_rpc::CommandId::new("monitor-client-remove"),
            world.session.clone(),
            generation,
            monitor_id,
        )
        .await;
    assert_eq!(replayed_remove, removed);
}

#[tokio::test]
async fn client_mutation_controls_update_pause_resume_and_trigger() {
    let world = MonitorWorld::new("client-mutate").await;
    let generation = world.hub.worker_generation();
    let registered = world
        .hub
        .inner_monitor()
        .client_register(
            &world.hub,
            MonitorClientRegistrationRequest {
                command_id: haider_rpc::CommandId::new("mutate-register"),
                session_id: world.session.clone(),
                worker_generation: generation,
                source: haider_rpc::MonitorSourceWire::Sms,
                filter: None,
                action: haider_rpc::MonitorActionWire {
                    report: true,
                    follow_up: None,
                },
                occurrence: haider_rpc::MonitorOccurrenceWire::Every,
                lifetime: haider_rpc::MonitorLifetimeWire::Session,
            },
        )
        .await;
    let monitor_id = match registered.outcome {
        haider_rpc::MonitorRegisterOutcomeWire::Registered { monitor } => monitor.monitor_id,
        other => panic!("expected monitor registration, got {other:?}"),
    };
    world
        .hub
        .inner_monitor()
        .inner
        .runtime_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            (world.session.clone(), monitor_id.clone()),
            MonitorRuntimeStatus {
                state: MonitorRuntimeState::Armed,
                last_event: Some(MonitorLastEvent {
                    at_ms: 17,
                    summary: "prior fire".into(),
                }),
                fire_count: 7,
                next_fire_at_ms: None,
                dropped_events: 2,
            },
        );

    let paused = world
        .hub
        .inner_monitor()
        .client_mutate(
            &world.hub,
            haider_rpc::CommandId::new("mutate-pause"),
            world.session.clone(),
            generation,
            haider_rpc::MonitorMutationWire::Pause {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    match paused.outcome {
        haider_rpc::MonitorMutateOutcomeWire::Paused { monitor } => {
            assert_eq!(monitor.state, haider_rpc::MonitorStateWire::Paused);
            assert_eq!(monitor.fire_count, 7);
            assert_eq!(
                monitor.last_event.expect("prior event").summary,
                "prior fire"
            );
        }
        other => panic!("expected paused monitor, got {other:?}"),
    }

    let resumed = world
        .hub
        .inner_monitor()
        .client_mutate(
            &world.hub,
            haider_rpc::CommandId::new("mutate-resume"),
            world.session.clone(),
            generation,
            haider_rpc::MonitorMutationWire::Resume {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    match resumed.outcome {
        haider_rpc::MonitorMutateOutcomeWire::Resumed { monitor } => {
            assert_eq!(monitor.state, haider_rpc::MonitorStateWire::Armed);
            assert_eq!(monitor.fire_count, 7);
        }
        other => panic!("expected resumed monitor, got {other:?}"),
    }

    let updated = world
        .hub
        .inner_monitor()
        .client_mutate(
            &world.hub,
            haider_rpc::CommandId::new("mutate-update"),
            world.session.clone(),
            generation,
            haider_rpc::MonitorMutationWire::Update {
                monitor_id: monitor_id.clone(),
                source: haider_rpc::MonitorSourceWire::Sms,
                filter: None,
                action: haider_rpc::MonitorActionWire {
                    report: true,
                    follow_up: Some("updated follow-up".into()),
                },
                occurrence: haider_rpc::MonitorOccurrenceWire::Every,
                lifetime: haider_rpc::MonitorLifetimeWire::Session,
            },
        )
        .await;
    match updated.outcome {
        haider_rpc::MonitorMutateOutcomeWire::Updated { monitor } => {
            assert_eq!(
                monitor.action.follow_up.as_deref(),
                Some("updated follow-up")
            );
            assert_eq!(monitor.fire_count, 7);
        }
        other => panic!("expected updated monitor, got {other:?}"),
    }

    let unknown = world
        .hub
        .inner_monitor()
        .client_mutate(
            &world.hub,
            haider_rpc::CommandId::new("mutate-unknown"),
            world.session.clone(),
            generation,
            haider_rpc::MonitorMutationWire::Unknown,
        )
        .await;
    assert!(matches!(
        unknown.outcome,
        haider_rpc::MonitorMutateOutcomeWire::Rejected {
            rejection: haider_rpc::MonitorControlRejectionWire::InvalidRequest { .. }
        }
    ));

    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    let triggered = world
        .hub
        .inner_monitor()
        .client_mutate(
            &world.hub,
            haider_rpc::CommandId::new("mutate-trigger"),
            world.session.clone(),
            generation,
            haider_rpc::MonitorMutationWire::Trigger {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(
        triggered.outcome,
        haider_rpc::MonitorMutateOutcomeWire::Triggered {
            monitor_id: monitor_id.clone(),
        }
    );
    let report = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("manual trigger report timeout")
        .expect("manual trigger report");
    assert_eq!(report.monitor_id, monitor_id);
}

#[tokio::test]
async fn client_mutation_rechecks_shutdown_after_waiting_for_the_mutation_lock() {
    let world = MonitorWorld::new("mutate-shutdown-race").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let service = world.hub.inner_monitor().clone();
    let hub = world.hub.clone();
    let session = world.session.clone();
    let generation = hub.worker_generation();
    let guard = service.inner.mutations.lock().await;
    let task = tokio::spawn({
        let service = service.clone();
        let monitor_id = monitor_id.clone();
        async move {
            service
                .client_mutate(
                    &hub,
                    haider_rpc::CommandId::new("mutate-racing-shutdown"),
                    session,
                    generation,
                    haider_rpc::MonitorMutationWire::Pause { monitor_id },
                )
                .await
        }
    });
    // Give the request enough executor turns to complete its read-only
    // preflight and queue behind the deliberately held mutation lock.
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    service.inner.shutdown.send_replace(true);
    drop(guard);

    let receipt = timeout(haider_platform::TEST_WAIT_TIMEOUT, task)
        .await
        .expect("racing mutation did not stop")
        .expect("racing mutation task");
    assert!(matches!(
        receipt.outcome,
        haider_rpc::MonitorMutateOutcomeWire::Rejected {
            rejection: haider_rpc::MonitorControlRejectionWire::ServiceStopped
        }
    ));
    assert!(
        !service
            .inner
            .registry
            .get(&world.session, &monitor_id)
            .expect("registered monitor remains projected")
            .paused
    );
    service.shutdown().await.expect("finish monitor shutdown");
}

#[tokio::test]
async fn unapproved_command_monitor_is_rejected_without_running() {
    let world = MonitorWorld::new("approval-no-run").await;
    let marker = world._root.path().join("must-not-exist");
    let result = world
        .execute(
            "unapproved",
            MonitorRequest::Register {
                source: MonitorSource::Process {
                    command: "touch must-not-exist".into(),
                    cwd: None,
                    env_passthrough: Vec::new(),
                    restart: MonitorProcessRestart::Never,
                },
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await;
    assert_eq!(result.status, ToolResultStatus::Rejected);
    assert!(result.preview.contains("approval_required"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn durable_registry_is_rebuilt_after_store_reopen() {
    let world = MonitorWorld::new("reopen").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let MonitorWorld {
        store,
        hub,
        session,
        run: _,
        lease,
        _root: root,
    } = world;
    hub.inner_monitor()
        .shutdown()
        .await
        .expect("shutdown first monitor service");
    drop(lease);
    drop(hub);
    store.close().await.expect("close first monitor store");

    let reopened_store = SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen monitor store");
    let reopened_hub = SessionHub::new(
        reopened_store.clone(),
        crate::session_hub::SessionHubConfig::default(),
    )
    .expect("reopened monitor hub");
    reopened_hub
        .inner_monitor()
        .activate(reopened_hub.downgrade());
    reopened_hub
        .inner_monitor()
        .adopt_session(&reopened_hub, &session)
        .await
        .expect("adopt reopened monitor registry");
    assert_eq!(
        reopened_hub
            .inner_monitor()
            .inner
            .registry
            .snapshot(&session)
            .first()
            .map(|registration| registration.monitor_id.as_str()),
        Some(monitor_id.as_str())
    );
    reopened_hub
        .inner_monitor()
        .shutdown()
        .await
        .expect("shutdown reopened monitor service");
    drop(reopened_hub);
    reopened_store
        .close()
        .await
        .expect("close reopened monitor store");
}

#[tokio::test]
async fn daemon_restart_rearms_durable_timer_runner() {
    let world = MonitorWorld::new("timer-restart").await;
    let registered = world
        .execute(
            "register-timer",
            MonitorRequest::Register {
                source: MonitorSource::Timer { interval_ms: 1_000 },
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await;
    let monitor_id = serde_json::from_str::<serde_json::Value>(&registered.preview)
        .expect("timer registration preview")["monitor_id"]
        .as_str()
        .expect("timer monitor id")
        .to_owned();
    let MonitorWorld {
        store,
        hub,
        session,
        run: _,
        lease,
        _root: root,
    } = world;
    hub.inner_monitor()
        .shutdown()
        .await
        .expect("shutdown first monitor service");
    drop(lease);
    drop(hub);
    store.close().await.expect("close first monitor store");

    let reopened_store = SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen timer monitor store");
    let reopened_hub = SessionHub::new(
        reopened_store.clone(),
        crate::session_hub::SessionHubConfig::default(),
    )
    .expect("reopened timer monitor hub");
    reopened_hub
        .inner_monitor()
        .activate(reopened_hub.downgrade());
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    *reopened_hub
        .inner_monitor()
        .inner
        .sink
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(CapturingSink { reports });
    reopened_hub.wait_for_monitor_ready().await;
    let report = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("rearmed timer report timeout")
        .expect("rearmed timer report");
    assert_eq!(report.monitor_id, monitor_id);
    assert!(matches!(
        report.events.first().map(|event| &event.payload),
        Some(MonitorEventPayload::Timer { tick: 1, .. })
    ));
    assert!(
        reopened_hub
            .inner_monitor()
            .inner
            .registry
            .get(&session, &monitor_id)
            .is_some()
    );
    reopened_hub
        .inner_monitor()
        .shutdown()
        .await
        .expect("shutdown reopened timer monitor service");
    drop(reopened_hub);
    reopened_store
        .close()
        .await
        .expect("close reopened timer monitor store");
}

#[tokio::test]
async fn failed_durable_delete_rollback_restores_registry_timeout_and_pending_delivery() {
    let world = MonitorWorld::new("delete-rollback").await;
    let monitor_id = world
        .register_with_lifetime(
            "register",
            None,
            MonitorOccurrence::Every,
            MonitorLifetime::Timeout { timeout_ms: 60_000 },
        )
        .await;
    let (blocked_reports, mut blocked_report) = tokio_mpsc::unbounded_channel();
    let (started, delivery_started) = tokio_oneshot::channel();
    let (_release, release_gate) = tokio_watch::channel(false);
    world.install_canonical_test_sink(Arc::new(GatedSink {
        reports: blocked_reports,
        started: StdMutex::new(Some(started)),
        release: release_gate,
    }));
    publish_sms_incoming(
        &world.hub.monitor_source_hub(),
        "+1",
        "pending across failed delete",
        1,
    )
    .expect("publish pending delete event");
    timeout(haider_platform::TEST_WAIT_TIMEOUT, delivery_started)
        .await
        .expect("pending delivery did not start")
        .expect("pending delivery start sender dropped");
    let original = blocked_report.recv().await.expect("blocked pending report");

    // This is the exact monitor transaction around SessionHub's durable
    // delete call: forget first, then restore because that call failed.
    // The SQLite store remains intact, as it does on a failed delete.
    world
        .hub
        .inner_monitor()
        .forget_session(&world.hub, &world.session)
        .await
        .expect("forget monitors before simulated delete failure");
    assert!(
        world
            .hub
            .inner_monitor()
            .inner
            .registry
            .get(&world.session, &monitor_id)
            .is_none()
    );

    let (restored_reports, mut restored_report) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink {
        reports: restored_reports,
    }));
    world
        .hub
        .inner_monitor()
        .restore_session(&world.hub, &world.session)
        .await
        .expect("restore monitors after simulated delete failure");
    assert!(
        world
            .hub
            .inner_monitor()
            .inner
            .registry
            .get(&world.session, &monitor_id)
            .is_some()
    );
    assert!(
        world
            .hub
            .inner_monitor()
            .inner
            .timeout_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&(world.session.clone(), monitor_id.clone()))
    );
    let restored = timeout(monitor_report_wait(), restored_report.recv())
        .await
        .expect("restored pending delivery timeout")
        .expect("restored pending delivery");
    assert_eq!(restored.report_id, original.report_id);
    assert!(restored.events.iter().any(|event| {
        matches!(&event.payload, MonitorEventPayload::Sms(sms) if sms.body == "pending across failed delete")
    }));
}

#[tokio::test]
async fn published_sms_wakes_a_normal_durable_turn_through_default_sink() {
    let world = MonitorWorld::new("wake").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let receipt = publish_sms_incoming(
        &world.hub.monitor_source_hub(),
        "+15551212",
        "deploy completed",
        99,
    )
    .expect("publish SMS monitor event");
    assert_eq!(receipt.subscriber_count, 1);

    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let events = world
                .store
                .read(&world.session, 0, 512)
                .await
                .expect("read monitor wake journal");
            if events.into_iter().any(|event| {
                event.payload.decode_event().is_ok_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::UserMessage { text, .. }
                            if text.contains("monitor_event") && text.contains(&monitor_id)
                    )
                })
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("monitor wake was not durably accepted");
}

#[tokio::test]
async fn named_branch_waiting_run_is_woken_as_a_subturn() {
    let world = MonitorWorld::new("named-waiting").await;
    let mut done = [monitor_envelope(
        &world.session,
        Some(&world.run),
        None,
        None,
        "monitor-named-source-done",
        DeviceId::new("monitor-named-device"),
        world.store.worker_generation(),
        serde_json::to_value(EventPayload::RunState(RunState::Done)).expect("encode source done"),
    )];
    world
        .lease
        .append(&mut done)
        .await
        .expect("finish source run");
    let source_events = world
        .store
        .read(&world.session, 0, 128)
        .await
        .expect("read source history");
    let (fork_node_id, fork_seq) = source_events
        .iter()
        .find_map(|event| {
            let EventPayload::NodeCommitted(node) = event.payload.decode_event().ok()? else {
                return None;
            };
            (event.run_id.as_ref() == Some(&world.run)).then_some((node.node, event.seq))
        })
        .expect("source fork node");
    let branch_id = BranchId::new("monitor-named-branch");
    let branch_request = r#"{"fork":"monitor-source"}"#.to_owned();
    world
        .store
        .create_branch(BranchCreateCommand {
            command_id: "monitor-create-named-branch".into(),
            request_digest: blake3::hash(branch_request.as_bytes()).to_hex().to_string(),
            request_json: branch_request,
            session_id: world.session.clone(),
            worker_generation: world.store.worker_generation(),
            branch_id: branch_id.clone(),
            source_branch_id: None,
            fork_node_id,
            fork_seq,
            name: Some("Monitor branch".into()),
            event_id: EventId::new("monitor-named-branch-created"),
            device_id: DeviceId::new("monitor-named-device"),
        })
        .await
        .expect("create monitor branch");
    let branch_run = RunId::new("monitor-named-branch-run");
    world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "monitor-accept-named-run".into(),
            request_digest: "monitor-accept-named-run-digest".into(),
            request_json: r#"{"turn":"named"}"#.into(),
            session_id: world.session.clone(),
            worker_generation: world.store.worker_generation(),
            run_id: branch_run.clone(),
            agent_id: None,
            branch_id: Some(branch_id.clone()),
            text: "work on named branch".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new("monitor-named-queued"),
            user_event_id: EventId::new("monitor-named-user"),
            active_event_id: EventId::new("monitor-named-active"),
            device_id: DeviceId::new("monitor-named-device"),
        })
        .await
        .expect("accept named run");
    let branch_lease = world
        .hub
        .acquire_worker_lease(world.session.clone())
        .await
        .expect("named branch lease");
    let mut waiting = [monitor_envelope(
        &world.session,
        Some(&branch_run),
        Some(&branch_id),
        None,
        "monitor-named-waiting",
        DeviceId::new("monitor-named-device"),
        world.store.worker_generation(),
        serde_json::to_value(EventPayload::RunState(RunState::Waiting {
            reason: WaitReason::Dependency,
        }))
        .expect("encode waiting state"),
    )];
    branch_lease
        .append(&mut waiting)
        .await
        .expect("park named run");
    let report = MonitorReport {
        report_id: "monitor-report-named-waiting".into(),
        monitor_id: "monitor-named".into(),
        session_id: world.session.clone(),
        branch_id: Some(branch_id.clone()),
        agent_id: None,
        source: MonitorSourceKind::Sms,
        occurrence: MonitorOccurrence::Every,
        status: MonitorReportStatus::Matched,
        events: vec![sms("+1", "wake named")],
        coalesced_count: 1,
        omitted_count: 0,
        action: MonitorAction {
            report: true,
            follow_up: None,
        },
    };
    let error = world
        .hub
        .wake_monitor_report(report)
        .await
        .expect_err("missing manager must retain the subturn for retry");
    assert!(
        error
            .to_string()
            .contains("could not reach the worker manager")
    );
    let events = world
        .store
        .read(&world.session, 0, 256)
        .await
        .expect("read named wake");
    assert!(events.into_iter().any(|event| {
        event.run_id.as_ref() == Some(&branch_run)
            && event.payload.decode_event().is_ok_and(|payload| {
                matches!(
                    payload,
                    EventPayload::UserMessage { text, mode, .. }
                        if mode == DeliveryMode::Subturn && text.contains("monitor_event")
                )
            })
    }));
}

#[tokio::test]
async fn matching_bursts_coalesce_and_a_firehose_auto_stops() {
    let world = MonitorWorld::new("rate").await;
    world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    let sources = world.hub.monitor_source_hub();
    for index in 0..3 {
        publish_sms_incoming(&sources, "+1", &format!("burst-{index}"), index)
            .expect("publish coalesced SMS");
    }
    let first = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("coalesced report timeout")
        .expect("coalesced report");
    assert_eq!(first.status, MonitorReportStatus::Matched);
    assert_eq!(first.coalesced_count, 3);

    for index in 0..62 {
        publish_sms_incoming(&sources, "+1", &format!("firehose-{index}"), 100 + index)
            .expect("publish firehose SMS");
    }
    let stopped = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("rate-limit report timeout")
        .expect("rate-limit report");
    assert_eq!(stopped.status, MonitorReportStatus::RateLimited);
    assert_eq!(stopped.coalesced_count, 62);
    let empty = world.wait_for_count(0).await;
    assert!(empty.preview.contains(r#""count":0"#));
}

#[tokio::test]
async fn failed_delivery_retries_the_same_durable_report() {
    let world = MonitorWorld::new("delivery-retry").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(FailOnceSink {
        attempts: Arc::clone(&attempts),
        reports,
    }));
    publish_sms_incoming(&world.hub.monitor_source_hub(), "+1", "retry me", 1)
        .expect("publish retry event");
    let report = timeout(monitor_retry_report_wait(), received.recv())
        .await
        .expect("retried report timeout")
        .expect("retried report");
    assert_eq!(report.monitor_id, monitor_id);
    assert_eq!(report.coalesced_count, 1);
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if world
                .hub
                .inner_monitor()
                .inner
                .registry
                .pending_summary(&world.session, &monitor_id)
                .0
                == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("delivered outbox report was not acknowledged");
    world.wait_for_count(1).await;
}

#[tokio::test]
async fn stalled_delivery_retains_a_bounded_follow_up_occurrence() {
    let world = MonitorWorld::new("delivery-follow-up").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    let (started, delivery_started) = tokio_oneshot::channel();
    let (release, release_gate) = tokio_watch::channel(false);
    world.install_canonical_test_sink(Arc::new(GatedSink {
        reports,
        started: StdMutex::new(Some(started)),
        release: release_gate,
    }));
    let sources = world.hub.monitor_source_hub();
    publish_sms_incoming(&sources, "+1", "first occurrence", 1).expect("publish first occurrence");
    timeout(haider_platform::TEST_WAIT_TIMEOUT, delivery_started)
        .await
        .expect("first delivery did not start")
        .expect("first delivery start sender dropped");

    // This event lands after the source coalescing window while the first
    // durable delivery remains blocked. It must occupy the bounded
    // follow-up slot rather than disappear as AlreadyPending.
    publish_sms_incoming(&sources, "+1", "second occurrence", 2)
        .expect("publish second occurrence");
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if world
                .hub
                .inner_monitor()
                .inner
                .registry
                .pending_summary(&world.session, &monitor_id)
                .0
                == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("follow-up occurrence did not enter the durable outbox");

    release.send_replace(true);
    let first = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("first report timeout")
        .expect("first report");
    let second = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("follow-up report timeout")
        .expect("follow-up report");
    assert!(first.events.iter().any(|event| {
        matches!(&event.payload, MonitorEventPayload::Sms(sms) if sms.body == "first occurrence")
    }));
    assert!(second.events.iter().any(|event| {
        matches!(&event.payload, MonitorEventPayload::Sms(sms) if sms.body == "second occurrence")
    }));
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if world
                .hub
                .inner_monitor()
                .inner
                .registry
                .pending_summary(&world.session, &monitor_id)
                .0
                == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("follow-up report was not acknowledged");
}

#[tokio::test]
async fn terminal_pending_report_rejects_a_second_manual_trigger_and_cleans_up() {
    let world = MonitorWorld::new("terminal-trigger").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Once)
        .await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    let (started, delivery_started) = tokio_oneshot::channel();
    let (release, release_gate) = tokio_watch::channel(false);
    world.install_canonical_test_sink(Arc::new(GatedSink {
        reports,
        started: StdMutex::new(Some(started)),
        release: release_gate,
    }));

    let first = world
        .execute(
            "trigger-once",
            MonitorRequest::Trigger {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(first.status, ToolResultStatus::Completed);
    timeout(haider_platform::TEST_WAIT_TIMEOUT, delivery_started)
        .await
        .expect("terminal delivery did not start")
        .expect("terminal delivery start sender dropped");

    let second = world
        .execute(
            "trigger-again",
            MonitorRequest::Trigger {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(second.status, ToolResultStatus::Rejected);
    assert!(second.preview.contains("terminal_pending"));
    assert_eq!(
        world
            .hub
            .inner_monitor()
            .inner
            .registry
            .pending_summary(&world.session, &monitor_id),
        (1, true)
    );

    release.send_replace(true);
    let delivered = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("terminal report timeout")
        .expect("terminal report");
    assert_eq!(delivered.monitor_id, monitor_id);
    world.wait_for_count(0).await;
    assert_eq!(
        world
            .hub
            .inner_monitor()
            .inner
            .registry
            .pending_summary(&world.session, &monitor_id),
        (0, false)
    );
}

#[tokio::test]
async fn pre_expiry_event_is_classified_before_timeout_via_source_watermark() {
    let world = MonitorWorld::new("expiry-watermark").await;
    let monitor_id = world
        .register("register", None, MonitorOccurrence::Every)
        .await;
    let sources = world.hub.monitor_source_hub();
    let mut registration = world
        .hub
        .inner_monitor()
        .inner
        .registry
        .get(&world.session, &monitor_id)
        .expect("registered monitor");
    registration.created_at_ms = now_ms();
    registration.activated_at_ms = registration.created_at_ms;
    registration.start_sequence = sources.current_sequence();
    registration.expires_at_ms = Some(now_ms().saturating_add(100));
    world
        .hub
        .inner_monitor()
        .inner
        .registry
        .insert(&world.session, registration.clone());
    world.hub.inner_monitor().schedule_timeout(
        world.hub.downgrade(),
        world.session.clone(),
        registration,
    );
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    publish_sms_incoming(&sources, "+1", "just before expiry", 1)
        .expect("publish pre-expiry event");

    // Source classification intentionally waits 250ms, past the 100ms
    // deadline. The timeout worker's explicit source watermark must keep
    // the earlier event in front of the terminal report.
    let matched = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("matched report timeout")
        .expect("matched report");
    let timed_out = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("timeout report timeout")
        .expect("timeout report");
    assert_eq!(matched.status, MonitorReportStatus::Matched);
    assert!(matched.events.iter().any(|event| {
        matches!(&event.payload, MonitorEventPayload::Sms(sms) if sms.body == "just before expiry")
    }));
    assert_eq!(timed_out.status, MonitorReportStatus::TimedOut);
}

#[tokio::test]
async fn once_stops_after_delivery_while_every_remains_active() {
    let world = MonitorWorld::new("occurrence").await;
    let once = world.register("once", None, MonitorOccurrence::Once).await;
    let every = world
        .register("every", None, MonitorOccurrence::Every)
        .await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    publish_sms_incoming(&world.hub.monitor_source_hub(), "+1", "event", 1)
        .expect("publish occurrence event");
    let first = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("first occurrence report timeout")
        .expect("first occurrence report");
    let second = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("second occurrence report timeout")
        .expect("second occurrence report");
    assert!(
        [first.monitor_id, second.monitor_id]
            .iter()
            .any(|monitor| monitor == &once)
    );
    let remaining = world.wait_for_count(1).await;
    assert!(remaining.preview.contains(&every));
    assert!(!remaining.preview.contains(&once));
}

#[tokio::test]
async fn timeout_reports_and_stops_while_session_lifetime_persists() {
    let timed = MonitorWorld::new("timeout").await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    timed.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    timed
        .register_with_lifetime(
            "timed",
            None,
            MonitorOccurrence::Every,
            MonitorLifetime::Timeout { timeout_ms: 100 },
        )
        .await;
    let report = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("timeout report wait")
        .expect("timeout report");
    assert_eq!(report.status, MonitorReportStatus::TimedOut);
    assert_eq!(report.coalesced_count, 0);
    timed.wait_for_count(0).await;

    let persistent = MonitorWorld::new("session-lifetime").await;
    let monitor_id = persistent
        .register("persistent", None, MonitorOccurrence::Every)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        persistent
            .wait_for_count(1)
            .await
            .preview
            .contains(&monitor_id)
    );
}

#[tokio::test]
async fn model_pause_resume_replaces_the_timeout_revision() {
    let world = MonitorWorld::new("pause-resume-timeout").await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    let monitor_id = world
        .register_with_lifetime(
            "register",
            None,
            MonitorOccurrence::Every,
            MonitorLifetime::Timeout { timeout_ms: 800 },
        )
        .await;
    let paused = world
        .execute(
            "pause",
            MonitorRequest::Pause {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(paused.status, ToolResultStatus::Completed);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let resumed = world
        .execute(
            "resume",
            MonitorRequest::Resume {
                monitor_id: monitor_id.clone(),
            },
        )
        .await;
    assert_eq!(resumed.status, ToolResultStatus::Completed);

    let report = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("resumed monitor timeout task was not armed")
        .expect("resumed monitor timeout report");
    assert_eq!(report.monitor_id, monitor_id);
    assert_eq!(report.status, MonitorReportStatus::TimedOut);
    world.wait_for_count(0).await;
}

#[tokio::test]
async fn bounded_registry_and_filter_matching() {
    let world = MonitorWorld::new("bounds-filter").await;
    let filter = MonitorFilter {
        field: MonitorFilterField::Body,
        operator: MonitorFilterOperator::Contains,
        value: "ship".into(),
        case_sensitive: false,
    };
    world
        .register("filtered", Some(filter), MonitorOccurrence::Every)
        .await;
    let (reports, mut received) = tokio_mpsc::unbounded_channel();
    world.install_canonical_test_sink(Arc::new(CapturingSink { reports }));
    let sources = world.hub.monitor_source_hub();
    publish_sms_incoming(&sources, "+1", "ignore", 1).expect("publish mismatch");
    tokio::time::sleep(MONITOR_COALESCE_WINDOW + Duration::from_millis(50)).await;
    assert!(received.try_recv().is_err());
    publish_sms_incoming(&sources, "+1", "SHIP it", 2).expect("publish match");
    let matched = timeout(monitor_report_wait(), received.recv())
        .await
        .expect("filter match timeout")
        .expect("filter match report");
    assert_eq!(matched.coalesced_count, 1);

    for index in 1..MAX_MONITORS_PER_SESSION {
        world
            .register(&format!("fill-{index}"), None, MonitorOccurrence::Every)
            .await;
    }
    let overflow = world
        .execute(
            "overflow",
            MonitorRequest::Register {
                source: MonitorSource::Sms,
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await;
    assert_eq!(overflow.status, ToolResultStatus::Rejected);
    assert!(overflow.preview.contains("limit_reached"));
}

#[tokio::test(start_paused = true)]
async fn timer_runner_uses_fake_clock_and_reports_tick_with_wall_time() {
    let service = MonitorService::default();
    let mut watch = registration(None);
    watch.source = MonitorSource::Timer { interval_ms: 1_000 };
    let mut events = service.source_hub().subscribe(MonitorSourceKind::Timer);
    service
        .inner
        .registry
        .insert(&watch.owner_session_id, watch.clone());
    let (cancel, cancelled) = tokio_oneshot::channel();
    let task = tokio::spawn(run_monitor_source(service, watch, cancelled));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(999)).await;
    tokio::task::yield_now().await;
    assert!(events.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    let event = events.try_recv().expect("timer event after one second");
    assert!(matches!(
        event.payload,
        MonitorEventPayload::Timer {
            tick: 1,
            fired_at_ms
        } if fired_at_ms > 0
    ));
    let _ = cancel.send(());
    task.await.expect("timer task");
}

#[tokio::test]
async fn file_snapshots_report_create_modify_remove_and_changed_tail() {
    let root = tempfile::tempdir().expect("file monitor root");
    let path = root.path().join("watched.txt");
    assert!(
        read_file_snapshot(&path, root.path(), None)
            .await
            .expect("missing snapshot")
            .is_none()
    );
    tokio::fs::write(&path, "alpha\nbeta\n")
        .await
        .expect("create watched file");
    let created = read_file_snapshot(&path, root.path(), None)
        .await
        .expect("created snapshot");
    let created_payload =
        file_change_payload(&path, None, created.as_ref()).expect("created file payload");
    assert!(created_payload.contains(r#""event":"created""#));

    tokio::fs::write(&path, "alpha\ngamma\n")
        .await
        .expect("modify watched file");
    let modified = read_file_snapshot(&path, root.path(), None)
        .await
        .expect("modified snapshot");
    let modified_payload = file_change_payload(&path, created.as_ref(), modified.as_ref())
        .expect("modified file payload");
    assert!(modified_payload.contains(r#""event":"modified""#));
    assert!(modified_payload.contains("gamma"));

    tokio::fs::remove_file(&path)
        .await
        .expect("remove watched file");
    let removed = read_file_snapshot(&path, root.path(), None)
        .await
        .expect("removed snapshot");
    let removed_payload = file_change_payload(&path, modified.as_ref(), removed.as_ref())
        .expect("removed file payload");
    assert!(removed_payload.contains(r#""event":"removed""#));
}

#[tokio::test]
async fn oversized_file_snapshot_reads_only_the_bounded_tail() {
    use std::io::{Seek as _, Write as _};

    let root = tempfile::tempdir().expect("bounded file monitor root");
    let path = root.path().join("oversized.log");
    let mut file = std::fs::File::create(&path).expect("create oversized file");
    file.set_len(128 * 1024 * 1024)
        .expect("extend sparse oversized file");
    file.seek(std::io::SeekFrom::End(-5))
        .expect("seek oversized tail");
    file.write_all(b"tail\n").expect("write oversized tail");
    drop(file);

    let snapshot = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        read_file_snapshot(&path, root.path(), None),
    )
    .await
    .expect("oversized snapshot exceeded bounded read deadline")
    .expect("oversized snapshot read")
    .expect("oversized snapshot exists");
    assert_eq!(snapshot.size, 128 * 1024 * 1024);
    assert_eq!(snapshot.bytes_read, MONITOR_FILE_READ_CAP_BYTES);
    assert!(
        snapshot
            .text
            .as_deref()
            .is_some_and(|text| text.ends_with("tail\n"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn file_snapshot_rejects_leaf_and_ancestor_symlink_swaps_before_open() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("file monitor root");
    let outside = tempfile::tempdir().expect("outside file monitor root");
    let watched = root.path().join("watched.log");
    let outside_file = outside.path().join("secret.log");
    std::fs::write(&watched, "authorized").expect("write watched file");
    std::fs::write(&outside_file, "secret").expect("write outside file");

    let leaf_error = read_file_snapshot_with_before_open(&watched, root.path(), None, || {
        std::fs::remove_file(&watched).expect("remove authorized leaf");
        symlink(&outside_file, &watched).expect("swap watched leaf with symlink");
    })
    .await
    .expect_err("leaf symlink swap must be rejected");
    assert!(
        leaf_error
            .to_string()
            .contains("securely open watched file")
    );

    std::fs::remove_file(&watched).expect("remove leaf symlink");
    let parent = root.path().join("parent");
    let moved_parent = root.path().join("moved-parent");
    let watched = parent.join("watched.log");
    std::fs::create_dir(&parent).expect("create watched parent");
    std::fs::write(&watched, "authorized").expect("write nested watched file");

    let ancestor_error = read_file_snapshot_with_before_open(&watched, root.path(), None, || {
        std::fs::rename(&parent, &moved_parent).expect("move authorized parent");
        symlink(outside.path(), &parent).expect("swap watched ancestor with symlink");
    })
    .await
    .expect_err("ancestor symlink swap must be rejected");
    assert!(
        ancestor_error
            .to_string()
            .contains("securely open watched file")
    );
}

#[test]
fn poll_conditions_cover_exit_match_change_and_gh_ci_completion() {
    let result = CapturedCommand {
        exit_code: 7,
        stdout: "Deploy READY".into(),
        stderr: String::new(),
    };
    assert!(poll_condition_matches(
        &MonitorPollUntil::ExitCode { code: 7 },
        &result,
        None,
        false,
    ));
    assert!(poll_condition_matches(
        &MonitorPollUntil::StdoutMatches {
            pattern: "ready".into(),
            case_sensitive: false,
        },
        &result,
        None,
        false,
    ));
    assert!(poll_condition_matches(
        &MonitorPollUntil::StdoutChanged,
        &result,
        Some("older"),
        false,
    ));
    assert!(!poll_condition_matches(
        &MonitorPollUntil::StdoutChanged,
        &result,
        Some("Deploy READY"),
        false,
    ));
    let completed = CapturedCommand {
        exit_code: 0,
        stdout: r#"{"status":"completed","conclusion":"success"}"#.into(),
        stderr: String::new(),
    };
    assert!(poll_condition_matches(
        &MonitorPollUntil::StdoutChanged,
        &completed,
        None,
        true,
    ));
    let pending = CapturedCommand {
        stdout: r#"{"status":"in_progress","conclusion":null}"#.into(),
        ..completed
    };
    assert!(!poll_condition_matches(
        &MonitorPollUntil::StdoutChanged,
        &pending,
        None,
        true,
    ));
}

#[tokio::test]
async fn command_capture_and_process_lines_use_ahrb_bounds() {
    use tokio::io::AsyncWriteExt as _;

    let (mut writer, reader) = tokio::io::duplex(16 * 1024);
    let write = tokio::spawn(async move {
        writer
            .write_all(&vec![b'x'; MONITOR_OUTPUT_CAP_BYTES + 1_024])
            .await
            .expect("write oversized output");
    });
    let captured = drain_capped(reader, MONITOR_OUTPUT_CAP_BYTES).await;
    write.await.expect("output writer");
    assert!(captured.contains("haider_elision_v1"));
    assert!(captured.len() <= MONITOR_OUTPUT_CAP_BYTES);

    let input = format!("{}\nnext\n", "y".repeat(MONITOR_OUTPUT_CAP_BYTES + 512));
    let mut reader = BufReader::new(input.as_bytes());
    let first = read_bounded_line(&mut reader, MONITOR_OUTPUT_CAP_BYTES)
        .await
        .expect("bounded line")
        .expect("first line");
    assert!(first.contains("haider_elision_v1"));
    assert_eq!(
        read_bounded_line(&mut reader, MONITOR_OUTPUT_CAP_BYTES)
            .await
            .expect("second bounded line")
            .as_deref(),
        Some("next")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn completed_leader_with_pipe_holding_descendant_is_bounded() {
    let root = tempfile::tempdir().expect("process pipe drain root");
    let source = MonitorSource::Process {
        command: "(sleep 30) & exit 0".into(),
        cwd: None,
        env_passthrough: Vec::new(),
        restart: MonitorProcessRestart::Never,
    };
    let approval = haider_tools::MonitorCommandApproval::new(&source, root.path())
        .expect("process approval")
        .expect("command approval");
    let command = ApprovedMonitorCommand::from_approval(&approval);
    let workspace = root.path().to_string_lossy().into_owned();
    let (_cancel, mut cancelled) = tokio_oneshot::channel();
    let error = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        run_command_capped(
            &command,
            Some(&workspace),
            Duration::from_millis(200),
            &mut cancelled,
        ),
    )
    .await
    .expect("capped command hung on inherited pipe")
    .expect_err("inherited pipe must consume the whole command deadline");
    assert!(error.contains("including output drain"));

    let mut watch = registration(None);
    watch.source = source;
    watch.workspace_root = Some(workspace);
    watch.approved_command = Some(command);
    let service = MonitorService::default();
    let mut subscription = service.source_hub().subscribe(MonitorSourceKind::Process);
    service
        .inner
        .registry
        .insert(&watch.owner_session_id, watch.clone());
    let (_cancel, cancelled) = tokio_oneshot::channel();
    let task = tokio::spawn(run_monitor_source(service, watch, cancelled));
    let terminal = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let event = subscription.recv().await.expect("process event");
            if matches!(
                event.payload,
                MonitorEventPayload::Process { terminal: true, .. }
            ) {
                break event.payload;
            }
        }
    })
    .await
    .expect("process monitor hung on inherited pipe");
    assert!(matches!(
        terminal,
        MonitorEventPayload::Process {
            terminal: true,
            exit_code: Some(0),
            ..
        }
    ));
    timeout(haider_platform::TEST_WAIT_TIMEOUT, task)
        .await
        .expect("process runner did not finish")
        .expect("process runner task");
}

#[cfg(unix)]
#[tokio::test]
async fn process_runner_emits_lines_exit_and_on_failure_restart() {
    async fn collect_terminal(subscription: &mut MonitorSubscription) -> Vec<MonitorEventPayload> {
        let mut payloads = Vec::new();
        loop {
            let event = timeout(haider_platform::TEST_WAIT_TIMEOUT, subscription.recv())
                .await
                .expect("process event timeout")
                .expect("process event");
            let terminal = matches!(
                event.payload,
                MonitorEventPayload::Process { terminal: true, .. }
            );
            payloads.push(event.payload);
            if terminal {
                return payloads;
            }
        }
    }

    let root = tempfile::tempdir().expect("process monitor root");
    let source = MonitorSource::Process {
        command: "printf 'one\\ntwo\\n'; exit 7".into(),
        cwd: None,
        env_passthrough: Vec::new(),
        restart: MonitorProcessRestart::OnFailure,
    };
    let approval = haider_tools::MonitorCommandApproval::new(&source, root.path())
        .expect("process approval")
        .expect("command approval");
    let mut watch = registration(None);
    watch.source = source;
    watch.workspace_root = Some(root.path().to_string_lossy().into_owned());
    watch.approved_command = Some(ApprovedMonitorCommand::from_approval(&approval));
    let service = MonitorService::default();
    let mut subscription = service.source_hub().subscribe(MonitorSourceKind::Process);
    service
        .inner
        .registry
        .insert(&watch.owner_session_id, watch.clone());
    let (cancel, cancelled) = tokio_oneshot::channel();
    let task = tokio::spawn(run_monitor_source(service, watch, cancelled));

    let first = collect_terminal(&mut subscription).await;
    assert!(first.iter().any(|payload| {
        matches!(payload, MonitorEventPayload::Process { line, terminal: false, .. } if line == "one")
    }));
    assert!(first.iter().any(|payload| {
        matches!(payload, MonitorEventPayload::Process { line, terminal: false, .. } if line == "two")
    }));
    assert!(first.iter().any(|payload| {
        matches!(
            payload,
            MonitorEventPayload::Process {
                terminal: true,
                exit_code: Some(7),
                ..
            }
        )
    }));
    let restarted = collect_terminal(&mut subscription).await;
    assert!(restarted.iter().any(|payload| {
        matches!(
            payload,
            MonitorEventPayload::Process {
                terminal: true,
                exit_code: Some(7),
                ..
            }
        )
    }));
    let _ = cancel.send(());
    task.await.expect("process runner");
}

#[cfg(unix)]
fn monitor_descendant_lifeline(root: &std::path::Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt as _;
    assert!(
        std::process::Command::new("mkfifo")
            .args([root.join("release.fifo"), root.join("lifetime.fifo")])
            .status()
            .expect("create fixture FIFOs")
            .success()
    );
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            i32::try_from(rustix::fs::OFlags::NONBLOCK.bits()).expect("nonblocking flag fits"),
        )
        .open(root.join("lifetime.fifo"))
        .expect("open descendant lifetime reader")
}

#[cfg(unix)]
fn assert_monitor_descendant_exited(reader: &mut std::fs::File) {
    use std::io::Read as _;
    let mut marker = [0];
    reader
        .read_exact(&mut marker)
        .expect("descendant opened its lifetime descriptor");
    assert_eq!(marker, *b"r");
    // The fixture holds its writer while blocked on release.fifo. EOF now is
    // a native exit witness; a live descendant returns WouldBlock and fails
    // immediately. No polling grace and no post-reap numeric PID/group probe.
    assert_eq!(
        reader
            .read(&mut marker)
            .expect("descendant must have closed its writer at completion"),
        0
    );
}

#[cfg(unix)]
#[tokio::test]
async fn deletion_cancels_process_monitor_before_joining_native_readers() {
    let world = MonitorWorld::new("delete-process-readers").await;
    let mut lifeline = monitor_descendant_lifeline(world._root.path());
    let source = MonitorSource::Process {
        command: "exec 3> lifetime.fifo; printf r >&3; echo ready; read token < release.fifo; touch after-close".into(),
        cwd: None,
        env_passthrough: Vec::new(),
        restart: MonitorProcessRestart::Never,
    };
    let approval = haider_tools::MonitorCommandApproval::new(&source, world._root.path())
        .expect("approval")
        .expect("command");
    let mut coordinates = world.coordinates("register-delete-process");
    coordinates.approved_command = Some(ApprovedMonitorCommand::from_approval(&approval));
    let mut events = world
        .hub
        .monitor_source_hub()
        .subscribe(MonitorSourceKind::Process);
    let registered = world
        .hub
        .execute_monitor_tool(
            &world.lease,
            coordinates,
            MonitorRequest::Register {
                source,
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await
        .expect("register approved persistent process");
    assert_eq!(registered.status, ToolResultStatus::Completed);
    loop {
        let event = events.recv().await.expect("native reader readiness");
        if matches!(event.payload, MonitorEventPayload::Process { line, terminal: false, .. } if line == "ready")
        {
            break;
        }
    }
    let mut done = [monitor_envelope(
        &world.session,
        Some(&world.run),
        None,
        None,
        "delete-process-done",
        DeviceId::new("delete-process-device"),
        world.store.worker_generation(),
        serde_json::to_value(EventPayload::RunState(RunState::Done)).expect("done"),
    )];
    world.lease.append(&mut done).await.expect("quiescent run");
    // Cancellation owns the native exit; release.fifo is never opened by
    // the fixture. Use an ordering witness, not a success-by-timeout.
    world
        .hub
        .delete_session(world.session.clone())
        .await
        .expect("delete joins monitor");
    assert_monitor_descendant_exited(&mut lifeline);
    assert!(!world._root.path().join("after-close").exists());
    assert!(
        world
            .store
            .session_metadata(&world.session)
            .await
            .expect("metadata")
            .is_none()
    );
    world.hub.shutdown().await.expect("shutdown");
    world.store.close().await.expect("store close");
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_process_runner_kills_its_descendant_group() {
    let root = tempfile::tempdir().expect("process cancellation root");
    let mut lifeline = monitor_descendant_lifeline(root.path());
    let source = MonitorSource::Process {
        command: "echo $$ > leader.pid; (exec 3> lifetime.fifo; printf r >&3; echo ready; read token < release.fifo; touch after-close) & wait".into(),
        cwd: None,
        env_passthrough: Vec::new(),
        restart: MonitorProcessRestart::Never,
    };
    let approval = haider_tools::MonitorCommandApproval::new(&source, root.path())
        .expect("approval")
        .expect("command");
    let mut watch = registration(None);
    watch.source = source;
    watch.workspace_root = Some(root.path().to_string_lossy().into_owned());
    watch.approved_command = Some(ApprovedMonitorCommand::from_approval(&approval));
    let service = MonitorService::default();
    let mut subscription = service.source_hub().subscribe(MonitorSourceKind::Process);
    service
        .inner
        .registry
        .insert(&watch.owner_session_id, watch.clone());
    let (cancel, cancelled) = tokio_oneshot::channel();
    let task = tokio::spawn(run_monitor_source(service, watch, cancelled));
    loop {
        let event = subscription.recv().await.expect("child readiness event");
        if matches!(event.payload, MonitorEventPayload::Process { line, terminal: false, .. } if line == "ready")
        {
            break;
        }
    }
    let leader: u32 = std::fs::read_to_string(root.path().join("leader.pid"))
        .expect("leader identity")
        .trim()
        .parse()
        .expect("pid");
    let group = haider_platform::process_group(Some(leader)).expect("owned group identity");
    assert!(haider_platform::process_group_exists(group).expect("live fixture"));
    cancel.send(()).expect("cancel runner");
    task.await.expect("runner joined");
    assert_monitor_descendant_exited(&mut lifeline);
    assert!(!root.path().join("after-close").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn completed_monitor_commands_reap_redirected_descendants() {
    for poll in [false, true] {
        let root = tempfile::tempdir().expect("redirected descendant root");
        let mut lifeline = monitor_descendant_lifeline(root.path());
        // The child waits on a fixture-owned FIFO with all output redirected.
        // The leader and pipe drains finish normally; output-drain timeouts
        // cannot accidentally cover this process-tree lifetime regression.
        let source = MonitorSource::Process {
            command: "(exec 3> lifetime.fifo; printf r >&3; : > child-ready; read token < release.fifo; touch after-close) </dev/null >/dev/null 2>&1 & while [ ! -f child-ready ]; do sleep 0.01; done; exit 0".into(),
            cwd: None, env_passthrough: Vec::new(), restart: MonitorProcessRestart::Never,
        };
        let approval = haider_tools::MonitorCommandApproval::new(&source, root.path())
            .expect("approval")
            .expect("command");
        let command = ApprovedMonitorCommand::from_approval(&approval);
        let workspace = root.path().to_string_lossy().into_owned();
        let (_cancel, mut cancelled) = tokio_oneshot::channel();
        if poll {
            let result = run_command_capped(
                &command,
                Some(&workspace),
                MONITOR_PIPE_DRAIN_TIMEOUT,
                &mut cancelled,
            )
            .await
            .expect("capped command")
            .expect("not cancelled");
            assert_eq!(result.exit_code, 0);
        } else {
            let mut watch = registration(None);
            watch.source = source;
            watch.workspace_root = Some(workspace);
            watch.approved_command = Some(command);
            let service = MonitorService::default();
            service
                .inner
                .registry
                .insert(&watch.owner_session_id, watch.clone());
            run_monitor_source(service, watch, cancelled).await;
        }
        assert_monitor_descendant_exited(&mut lifeline);
        assert!(!root.path().join("after-close").exists());
    }
}

// These fixtures keep a run deterministically Cancelling with a held worker
// lease and no worker manager. Awaiting the real stop-convergence bound,
// rather than racing a sleeping worker, exposes retention after guard release.
#[tokio::test]
#[cfg(unix)]
async fn stopped_run_that_was_already_cancelling_is_retained_after_cancel_all() {
    assert_already_cancelling_stop_retention("all").await;
}

#[tokio::test]
#[cfg(unix)]
async fn stopped_run_that_was_already_cancelling_is_retained_after_run_stop() {
    assert_already_cancelling_stop_retention("run").await;
}

#[tokio::test]
#[cfg(unix)]
async fn stopped_run_that_was_already_cancelling_is_retained_after_stop_subagents() {
    assert_already_cancelling_stop_retention("subagents").await;
}

#[tokio::test]
#[cfg(unix)]
async fn stopped_run_that_was_already_cancelling_is_retained_after_named_cancel() {
    assert_already_cancelling_stop_retention("named").await;
}

#[cfg(unix)]
async fn assert_already_cancelling_stop_retention(scope: &str) {
    use haider_core::{DelegationRecord, DelegationState, TurnCancelCommand};
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{AgentId, ItemId, LeaseId};

    let label = format!("already-cancelling-{scope}");
    let world = MonitorWorld::new(&label).await;
    let parent = SessionId::new(format!("{label}-parent"));
    let parent_run = RunId::new(format!("{label}-parent-run"));
    world
        .hub
        .create_internal_session(SessionCreateCommand {
            command_id: format!("{label}-create-parent"),
            request_digest: format!("{label}-create-parent-digest"),
            request_json: serde_json::json!({"session":parent}).to_string(),
            session_id: parent.clone(),
            cwd: world._root.path().to_string_lossy().into_owned(),
            provider: "fake".into(),
            model: "fake-model".into(),
            resolved_model: None,
            model_catalog_key: None,
            max_tokens: 4096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new(format!("{label}-parent-created")),
            device_id: world.hub.device_id(),
        })
        .await
        .expect("create parent session");
    world
        .hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: format!("{label}-accept-parent"),
            request_digest: format!("{label}-accept-parent-digest"),
            request_json: serde_json::json!({"turn":parent_run}).to_string(),
            session_id: parent.clone(),
            worker_generation: world.hub.worker_generation(),
            run_id: parent_run.clone(),
            agent_id: None,
            branch_id: None,
            text: "parent work".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
            queued_event_id: EventId::new(format!("{label}-parent-queued")),
            user_event_id: EventId::new(format!("{label}-parent-user")),
            active_event_id: EventId::new(format!("{label}-parent-active")),
            device_id: world.hub.device_id(),
        })
        .await
        .expect("accept parent run");
    let stopped_run = if scope == "named" {
        world
            .lease
            .append(&mut [monitor_envelope(
                &world.session,
                Some(&world.run),
                None,
                None,
                &format!("{label}-primary-done"),
                world.hub.device_id(),
                world.hub.worker_generation(),
                serde_json::to_value(EventPayload::RunState(RunState::Done)).unwrap(),
            )])
            .await
            .expect("terminal primary run");
        let later = RunId::new(format!("{label}-later-run"));
        world
            .hub
            .accept_internal_turn(TurnAcceptCommand {
                command_id: format!("{label}-accept-later"),
                request_digest: format!("{label}-accept-later-digest"),
                request_json: serde_json::json!({"turn":later}).to_string(),
                session_id: world.session.clone(),
                worker_generation: world.hub.worker_generation(),
                run_id: later.clone(),
                agent_id: None,
                branch_id: None,
                text: "later child work".into(),
                attachments: Vec::new(),
                mode: DeliveryMode::Queue,
                queued_event_id: EventId::new(format!("{label}-later-queued")),
                user_event_id: EventId::new(format!("{label}-later-user")),
                active_event_id: EventId::new(format!("{label}-later-active")),
                device_id: world.hub.device_id(),
            })
            .await
            .expect("accept later run");
        later
    } else {
        world.run.clone()
    };
    world
        .lease
        .append(&mut [monitor_envelope(
            &world.session,
            Some(&stopped_run),
            None,
            None,
            &format!("{label}-already-cancelling"),
            world.hub.device_id(),
            world.hub.worker_generation(),
            serde_json::to_value(EventPayload::RunState(RunState::Cancelling)).unwrap(),
        )])
        .await
        .expect("prior cancellation intent");
    let agent = AgentId::new(format!("{label}-agent"));
    let record = DelegationRecord {
        agent_id: agent.clone(),
        child_session_id: world.session.clone(),
        child_run_id: world.run.clone(),
        parent_session_id: parent.clone(),
        parent_run_id: parent_run.clone(),
        parent_branch_id: None,
        call_id: format!("{label}-spawn"),
        tool_item_id: ItemId::new(format!("{label}-spawn-item")),
        parent_agent_id: None,
        root_session_id: parent.clone(),
        depth: 1,
        task: label.clone(),
        prompt: "keep cancelling until the stop bound".into(),
        manifest: AgentManifest {
            agent,
            role: AgentRole::Subagent,
            task: label.clone(),
            callsign: None,
            model_profile: "fake-model".into(),
            grant: Grant {
                tools: Vec::new(),
                effect_ceiling: Vec::new(),
            },
            budget_tokens: None,
            placement: Placement::Local,
            lease: LeaseId::new(format!("{label}-lease")),
            fencing_epoch: world.hub.worker_generation(),
            attempt: 0,
            parent: None,
            coordinates: None,
            cli_scope: None,
        },
        state: DelegationState::Spawned,
        report: None,
    };
    world
        .hub
        .create_delegation(record.clone())
        .await
        .expect("record child");
    let coordinator = crate::delegation::DelegationHandle::new(world.hub.clone());
    if scope == "named" {
        let request_json =
            serde_json::json!({"session_id":world.session,"run_id":world.run,"reason":"manual"})
                .to_string();
        coordinator
            .cancel_single_subagent(
                &record,
                TurnCancelCommand {
                    command_id: format!("{label}-cancel-primary"),
                    request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
                    request_json,
                    session_id: world.session.clone(),
                    worker_generation: world.hub.worker_generation(),
                    run_id: world.run.clone(),
                    cancelling_event_id: EventId::new(format!("{label}-primary-cancelling")),
                    device_id: world.hub.device_id(),
                },
                &label,
            )
            .await
            .expect("named cancellation");
        timeout(Duration::from_secs(30), async {
            while world
                .hub
                .inner_monitor()
                .stop_fences()
                .session_fenced(&world.session)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("named convergence releases its guard");
    } else {
        let root = if scope == "all" {
            crate::delegation::SubagentTreeRoot::Session(parent.clone())
        } else {
            crate::delegation::SubagentTreeRoot::Run {
                session_id: parent.clone(),
                run_id: parent_run,
            }
        };
        let stopped = timeout(
            Duration::from_secs(30),
            coordinator.stop_subagent_tree(root, &label),
        )
        .await
        .expect("tree convergence bound")
        .expect("tree stop");
        assert_eq!(stopped.sessions, 1);
        assert_eq!(
            stopped.still_running, 1,
            "the existing cancellation is still pending"
        );
    }
    let fences = world.hub.inner_monitor().stop_fences().clone();
    assert!(
        !fences.session_fenced(&world.session),
        "stop guard must have dropped"
    );
    assert!(!fences.session_fenced(&parent), "root is never fenced");
    let mut coordinates = world.coordinates("after-existing-cancellation-bound");
    coordinates.run_id = stopped_run;
    let result = world
        .hub
        .execute_monitor_tool(
            &world.lease,
            coordinates,
            MonitorRequest::Register {
                source: MonitorSource::Sms,
                filter: None,
                action: MonitorAction {
                    report: true,
                    follow_up: None,
                },
                occurrence: MonitorOccurrence::Every,
                lifetime: MonitorLifetime::Session,
            },
        )
        .await
        .expect("late monitor registration result");
    assert_eq!(
        result.status,
        ToolResultStatus::Rejected,
        "{scope}: already cancelling run escaped retention: {}",
        result.preview
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result.preview).unwrap()["status"],
        "subagent_stopping",
        "{scope}: {result:?}"
    );
}

// MUTATION: write unsupported registrations/pending revisions directly, or
// forget to unwrap their fences in CompletionProjection. Either old replay
// resurrects a source/action, or the new reader loses the current obligation.
#[test]
fn unsupported_monitor_replacements_fence_every_legacy_source_and_pending_action() {
    use haider_protocol::completion::CompletionProjection;
    let sources = [
        json!({"kind":"sms"}),
        json!({"kind":"timer","interval_ms":3600000}),
        json!({"kind":"process","command":"printf old"}),
        json!({"kind":"file","path":"old.txt"}),
        json!({"kind":"poll","command":"printf old","interval_ms":3600000}),
        json!({"kind":"cli","preset":"gh-ci","argv":["run","view"]}),
    ];
    for old in sources {
        let mut prior = registration(None);
        prior.source = serde_json::from_value(old.clone()).expect("legacy source");
        let original = MonitorJournalEvent::MonitorRegistered {
            registration: prior.clone(),
        };
        assert_eq!(
            MonitorJournalEvent::from_value(&original.to_value().unwrap()),
            Some(original)
        );
        for source in [
            MonitorSource::Task {
                task_id: "owned-task".into(),
            },
            MonitorSource::Agent {
                agent_id: "owned-agent".into(),
            },
        ] {
            for (paused, exited) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut replacement = prior.clone();
                replacement.source = source.clone();
                replacement.paused = paused;
                replacement.exited = exited;
                replacement.action.follow_up = Some("new action".into());
                let fact = MonitorJournalEvent::MonitorRegistered {
                    registration: replacement,
                };
                let encoded = fact.to_value().unwrap();
                assert_eq!(MonitorJournalEvent::from_value(&encoded), Some(fact));
                // Ignore additive fields exactly as the previous daemon does.
                assert!(
                    matches!(serde_json::from_value::<MonitorJournalEvent>(encoded).unwrap(),
                    MonitorJournalEvent::MonitorRemoved { monitor_id, reason:MonitorRemovalReason::Removed, .. }
                    if monitor_id == prior.monitor_id)
                );
            }
        }
    }
    for kind in [MonitorSourceKind::Task, MonitorSourceKind::Agent] {
        for payload_only in [false, true] {
            let mut report = test_report("coalesced-slot", "old", MonitorReportStatus::Matched);
            report.action.follow_up = Some("obsolete action".into());
            let pending = PendingMonitorReport {
                report: report.clone(),
                terminal_reason: None,
                queue_order: 1,
                queued_at_ms: 2,
            };
            let mut envelope = monitor_envelope(
                &report.session_id,
                None,
                None,
                None,
                "old-pending",
                DeviceId::new("test"),
                1,
                MonitorJournalEvent::MonitorReportPending {
                    pending: pending.clone(),
                }
                .to_value()
                .unwrap(),
            );
            envelope.seq = 1;
            let mut current = CompletionProjection::default();
            current.apply(&envelope);
            let mut legacy = current.clone();
            let mut replacement = pending;
            replacement.report.action.follow_up = Some("new action".into());
            if !payload_only {
                replacement.report.source = kind;
            }
            replacement.report.events[0].payload = match kind {
                MonitorSourceKind::Task => MonitorEventPayload::Task {
                    payload: "done".into(),
                },
                _ => MonitorEventPayload::Agent {
                    payload: "done".into(),
                },
            };
            let fact = MonitorJournalEvent::MonitorReportPending {
                pending: replacement.clone(),
            };
            envelope.payload = fact.to_value().unwrap().into();
            envelope.seq = 2;
            assert_eq!(
                MonitorJournalEvent::from_value(&envelope.payload),
                Some(fact)
            );
            assert_eq!(
                pending_monitor_report(&envelope.payload),
                Some(replacement.report.clone())
            );
            assert!(monitor_delivery_report(&envelope).is_some());
            current.apply(&envelope);
            envelope
                .payload
                .as_object_mut()
                .unwrap()
                .remove("monitor_v2");
            legacy.apply(&envelope);
            assert!(
                legacy.pending.is_empty(),
                "old completion must not fire obsolete action"
            );
            assert!(legacy.is_settled("monitor:coalesced-slot"));
            assert!(current.pending.contains_key("monitor:coalesced-slot"));
            assert!(!current.is_settled("monitor:coalesced-slot"));
            assert!(matches!(
                serde_json::from_value::<MonitorJournalEvent>(envelope.payload.to_json_value())
                    .unwrap(),
                MonitorJournalEvent::MonitorRemoved { .. }
            ));
        }
    }
}

// MUTATION: bypass any one of the tool/client Register/Update ownership guards.
#[tokio::test]
async fn monitor_source_ownership_is_enforced_on_every_mutation_door() {
    let world = MonitorWorld::new("source-owner").await;
    let monitor_id = world
        .register("initial", None, MonitorOccurrence::Every)
        .await;
    let completed = haider_protocol::task::TaskCompleted {
        completion_consumer: None,
        task: TaskId::new("owned-completed-task"),
        name: "done".into(),
        state: haider_protocol::task::TaskTerminalState::Completed { exit_code: Some(0) },
        elapsed_ms: 1,
        output_bytes: 0,
        output_sha256: None,
        tail: String::new(),
        output_digest: None,
        output_digest_complete: false,
        artifact: None,
        full_output_unavailable: false,
        truncated: false,
        delivery: haider_protocol::task::TaskCompletionDelivery::DeliveredQueued,
        workspace_mutation: None,
    };
    let started = haider_protocol::task::TaskStarted {
        task: completed.task.clone(),
        name: "done".into(),
        command: "fixture completed task".into(),
        pid: i32::MAX,
        started_at_ms: 1,
    };
    world
        .hub
        .append(&mut [
            monitor_envelope(
                &world.session,
                Some(&world.run),
                None,
                None,
                "owned-task-start",
                world.hub.device_id(),
                world.hub.worker_generation(),
                started.to_payload_value().unwrap(),
            ),
            monitor_envelope(
                &world.session,
                Some(&world.run),
                None,
                None,
                "owned-task-fact",
                world.hub.device_id(),
                world.hub.worker_generation(),
                completed.to_payload_value().unwrap(),
            ),
        ])
        .await
        .unwrap();
    let sources = [
        MonitorSource::Task {
            task_id: "missing-task".into(),
        },
        MonitorSource::Agent {
            agent_id: "missing-agent".into(),
        },
    ];
    let sources = sources
        .into_iter()
        .map(|source| (source, false))
        .chain(std::iter::once((
            MonitorSource::Task {
                task_id: completed.task.to_string(),
            },
            true,
        )));
    for (n, (source, owned)) in sources.enumerate() {
        for update in [false, true] {
            let request = if update {
                MonitorRequest::Update {
                    monitor_id: monitor_id.clone(),
                    source: source.clone(),
                    filter: Some(MonitorFilter {
                        field: MonitorFilterField::Payload,
                        operator: MonitorFilterOperator::Contains,
                        value: "NEVER_MATCH_OWNER_TEST".into(),
                        case_sensitive: true,
                    }),
                    action: MonitorAction {
                        report: true,
                        follow_up: None,
                    },
                    occurrence: MonitorOccurrence::Every,
                    lifetime: MonitorLifetime::Session,
                }
            } else {
                MonitorRequest::Register {
                    source: source.clone(),
                    filter: Some(MonitorFilter {
                        field: MonitorFilterField::Payload,
                        operator: MonitorFilterOperator::Contains,
                        value: "NEVER_MATCH_OWNER_TEST".into(),
                        case_sensitive: true,
                    }),
                    action: MonitorAction {
                        report: true,
                        follow_up: None,
                    },
                    occurrence: MonitorOccurrence::Every,
                    lifetime: MonitorLifetime::Session,
                }
            };
            let result = world.execute(&format!("tool-{n}-{update}"), request).await;
            assert_eq!(result.status.is_completed(), owned, "{result:?}");
            if !owned {
                assert!(result.preview.contains("source_not_owned"));
            }
            let wire = monitor_source_wire(&source);
            if update {
                let receipt = world
                    .hub
                    .inner_monitor()
                    .client_mutate(
                        &world.hub,
                        haider_rpc::CommandId::new(format!("client-{n}-{update}")),
                        world.session.clone(),
                        world.hub.worker_generation(),
                        haider_rpc::MonitorMutationWire::Update {
                            monitor_id: monitor_id.clone(),
                            source: wire,
                            filter: Some(haider_rpc::MonitorFilterWire {
                                field: haider_rpc::MonitorFilterFieldWire::Payload,
                                operator: haider_rpc::MonitorFilterOperatorWire::Contains,
                                value: "NEVER_MATCH_OWNER_TEST".into(),
                                case_sensitive: true,
                            }),
                            action: haider_rpc::MonitorActionWire {
                                report: true,
                                follow_up: None,
                            },
                            occurrence: haider_rpc::MonitorOccurrenceWire::Every,
                            lifetime: haider_rpc::MonitorLifetimeWire::Session,
                        },
                    )
                    .await;
                assert_eq!(
                    matches!(
                        receipt.outcome,
                        haider_rpc::MonitorMutateOutcomeWire::Updated { .. }
                    ),
                    owned,
                    "{receipt:?}"
                );
            } else {
                let receipt = world
                    .hub
                    .inner_monitor()
                    .client_register(
                        &world.hub,
                        MonitorClientRegistrationRequest {
                            command_id: haider_rpc::CommandId::new(format!("client-{n}-{update}")),
                            session_id: world.session.clone(),
                            worker_generation: world.hub.worker_generation(),
                            source: wire,
                            filter: Some(haider_rpc::MonitorFilterWire {
                                field: haider_rpc::MonitorFilterFieldWire::Payload,
                                operator: haider_rpc::MonitorFilterOperatorWire::Contains,
                                value: "NEVER_MATCH_OWNER_TEST".into(),
                                case_sensitive: true,
                            }),
                            action: haider_rpc::MonitorActionWire {
                                report: true,
                                follow_up: None,
                            },
                            occurrence: haider_rpc::MonitorOccurrenceWire::Every,
                            lifetime: haider_rpc::MonitorLifetimeWire::Session,
                        },
                    )
                    .await;
                assert_eq!(
                    matches!(
                        receipt.outcome,
                        haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
                    ),
                    owned,
                    "{receipt:?}"
                );
            }
            assert_eq!(
                world
                    .hub
                    .inner_monitor()
                    .inner
                    .registry
                    .get(&world.session, &monitor_id)
                    .unwrap()
                    .source,
                if owned && update {
                    source.clone()
                } else {
                    MonitorSource::Sms
                }
            );
        }
    }
}
