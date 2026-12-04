#![allow(clippy::expect_used)]

/// A client monitor registered after the immutable stop claim belongs to
/// later independent work and must survive both stop paths. The pause is test-only and fixes the
/// ordering, so this does not depend on scheduler timing.
#[tokio::test]
#[cfg(unix)]
async fn stop_final_drain_preserves_independent_registration_after_first_listing_in_both_paths() {
    for scope in ["tree", "named"] {
        let harness = start_parked_child_with_wait_budgets(
            &format!("final-drain-{scope}"),
            ParkedChildMode::ParentWaitTimeoutHang,
            Duration::from_secs(1),
            Duration::from_millis(2_250),
            Duration::from_millis(250),
            Some(2_250),
            None,
        )
        .await;
        let child = harness.child.clone();
        let monitor = harness.hub.inner_monitor();
        let before = monitor
            .client_register(
                &harness.hub,
                crate::monitor::MonitorClientRegistrationRequest {
                    command_id: haider_rpc::CommandId::new(format!("before-first-drain-{scope}")),
                    session_id: child.child_session_id.clone(),
                    worker_generation: harness.hub.worker_generation(),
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
        assert!(matches!(
            before.outcome,
            haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
        ));
        let (arrived, resume) =
            crate::delegation::pause_after_first_drain(&child.child_session_id, scope);
        let hub = harness.hub.clone();
        let parent = harness.parent_session.clone();
        let stop = tokio::spawn(async move {
            let coordinator = crate::delegation::DelegationHandle::new(hub.clone());
            if scope == "tree" {
                let stopped = coordinator
                    .stop_subagent_tree(
                        crate::delegation::SubagentTreeRoot::Session(parent),
                        "test-final-drain-tree",
                    )
                    .await
                    .expect("tree stop");
                assert_eq!(
                    stopped.monitors_removed, 1,
                    "only the captured monitor is removed"
                );
            } else {
                let request_json = serde_json::json!({
                    "session_id": child.child_session_id,
                    "run_id": child.child_run_id,
                    "reason": "manual",
                })
                .to_string();
                coordinator
                    .cancel_single_subagent(
                        &child,
                        TurnCancelCommand {
                            command_id: "test-final-drain-named".into(),
                            request_digest: blake3::hash(request_json.as_bytes())
                                .to_hex()
                                .to_string(),
                            request_json,
                            session_id: child.child_session_id.clone(),
                            worker_generation: hub.worker_generation(),
                            run_id: child.child_run_id.clone(),
                            cancelling_event_id: EventId::new("test-final-drain-named-cancelling"),
                            device_id: hub.device_id(),
                        },
                        "test-final-drain-named",
                    )
                    .await
                    .expect("named stop");
            }
        });
        timeout(Duration::from_secs(15), arrived)
            .await
            .expect("first drain reached")
            .expect("pause signalled");
        assert!(
            monitor
                .stop_fences()
                .session_fenced(&harness.child.child_session_id)
        );
        assert!(
            !monitor
                .stop_fences()
                .session_fenced(&harness.parent_session),
            "a stop fences only its child session, never the root"
        );
        let first_drained = monitor
            .client_list(&harness.hub, harness.child.child_session_id.clone())
            .await;
        assert!(
            matches!(first_drained.outcome, haider_rpc::MonitorListOutcomeWire::Listed { ref monitors } if monitors.is_empty()),
            "first listing removed its initial monitor"
        );
        let receipt = monitor
            .client_register(
                &harness.hub,
                crate::monitor::MonitorClientRegistrationRequest {
                    command_id: haider_rpc::CommandId::new(format!("after-first-drain-{scope}")),
                    session_id: harness.child.child_session_id.clone(),
                    worker_generation: harness.hub.worker_generation(),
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
        assert!(
            matches!(
                &receipt.outcome,
                haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
            ),
            "{scope}: {receipt:?}"
        );
        let listed = monitor
            .client_list(&harness.hub, harness.child.child_session_id.clone())
            .await;
        assert!(
            matches!(listed.outcome, haider_rpc::MonitorListOutcomeWire::Listed { ref monitors } if monitors.len() == 1)
        );
        resume.send(()).expect("release stop");
        timeout(Duration::from_secs(20), stop)
            .await
            .expect("stop completed")
            .expect("stop task");
        timeout(Duration::from_secs(15), async {
            while monitor.stop_fences().session_fenced(&harness.child.child_session_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            loop {
                let listed = monitor.client_list(&harness.hub, harness.child.child_session_id.clone()).await;
                if matches!(listed.outcome, haider_rpc::MonitorListOutcomeWire::Listed { ref monitors } if monitors.len() == 1) {
                    assert!(!monitor.stop_fences().session_fenced(&harness.child.child_session_id), "check after settlement");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("independent client monitor survives final drain");
        harness.manager.shutdown().await.expect("manager shutdown");
        harness.hub.shutdown().await.expect("hub shutdown");
        harness.store.close().await.expect("store close");
    }
}

/// Replaying the same committed named cancel while its first stop is paused
/// keeps the session fenced and returns the same durable cancellation receipt.
#[tokio::test]
#[cfg(unix)]
async fn exact_named_cancel_retry_keeps_fence_and_does_not_register_again() {
    let harness = start_parked_child_with_wait_budgets(
        "exact-named-stop-retry",
        ParkedChildMode::ParentWaitTimeoutHang,
        Duration::from_secs(1),
        Duration::from_millis(2_250),
        Duration::from_millis(250),
        Some(2_250),
        None,
    )
    .await;
    let child = harness.child.clone();
    let monitor = harness.hub.inner_monitor();
    let before = monitor
        .client_register(
            &harness.hub,
            crate::monitor::MonitorClientRegistrationRequest {
                command_id: haider_rpc::CommandId::new("retry-initial-monitor"),
                session_id: child.child_session_id.clone(),
                worker_generation: harness.hub.worker_generation(),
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
    assert!(matches!(
        before.outcome,
        haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
    ));
    let (arrived, resume) =
        crate::delegation::pause_after_first_drain(&child.child_session_id, "named");
    let request_json = serde_json::json!({
        "session_id": child.child_session_id,
        "run_id": child.child_run_id,
        "reason": "manual",
    })
    .to_string();
    let command = TurnCancelCommand {
        command_id: "retry-exact-named-cancel".into(),
        request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
        request_json,
        session_id: child.child_session_id.clone(),
        worker_generation: harness.hub.worker_generation(),
        run_id: child.child_run_id.clone(),
        cancelling_event_id: EventId::new("retry-exact-named-cancelling"),
        device_id: harness.hub.device_id(),
    };
    let coordinator = crate::delegation::DelegationHandle::new(harness.hub.clone());
    let first_coordinator = coordinator.clone();
    let first_child = child.clone();
    let first_command = command.clone();
    let first = tokio::spawn(async move {
        first_coordinator
            .cancel_single_subagent(&first_child, first_command, "retry-exact-named")
            .await
            .expect("first cancel")
    });
    timeout(Duration::from_secs(15), arrived)
        .await
        .expect("first stop reaches drain")
        .expect("pause signalled");
    assert!(
        monitor
            .stop_fences()
            .session_fenced(&child.child_session_id)
    );
    let replay = timeout(
        Duration::from_secs(15),
        coordinator.cancel_single_subagent(&child, command, "retry-exact-named"),
    )
    .await
    .expect("exact retry completes")
    .expect("exact retry accepted");
    assert!(
        monitor
            .stop_fences()
            .session_fenced(&child.child_session_id)
    );
    let listed = monitor
        .client_list(&harness.hub, child.child_session_id.clone())
        .await;
    assert!(matches!(
        listed.outcome,
        haider_rpc::MonitorListOutcomeWire::Listed { ref monitors } if monitors.is_empty()
    ));
    resume.send(()).expect("release first stop");
    let original = timeout(Duration::from_secs(20), first)
        .await
        .expect("first stop completed")
        .expect("first stop task");
    assert_eq!(
        replay, original,
        "an exact retry replays its committed receipt"
    );
    let journal = harness
        .store
        .read(&child.child_session_id, 0, 256)
        .await
        .expect("child monitor journal");
    assert_eq!(
        journal
            .iter()
            .filter(|event| {
                event.payload.get("type").and_then(|value| value.as_str())
                    == Some("monitor_registered")
            })
            .count(),
        1,
        "retry must not register a monitor even if another drain could hide it"
    );
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test]
async fn public_workflow_catalog_human_templates_have_explicit_headless_refusal() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("public-catalog-parent");
    let run = RunId::new("public-catalog-run");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &run,
        "public-catalog",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    let mut pin = store
        .read(&parent, 0, 1)
        .await
        .expect("seed envelope")
        .remove(0);
    pin.seq = 0;
    pin.event_id = EventId::new("public-catalog-pin");
    pin.run_id = Some(run.clone());
    pin.payload = serde_json::json!({"type":"headless_run_configured","cwd":test_cwd(),"provider":"fake","model":"fake-model","max_output_tokens":4096,"agent_spawn":{"task":"workflow","prompt":"work"}}).into();
    hub.append(std::slice::from_mut(&mut pin))
        .await
        .expect("pin");
    let delegation = DelegationHandle::new(hub.clone());
    for entry in haider_protocol::graph::built_in_workflow_catalog()
        .into_iter()
        .filter(|entry| entry.main_session_eligible)
    {
        let result = delegation.establish(SpawnCoordinates {
            parent_session_id:parent.clone(), parent_run_id:run.clone(), parent_branch_id:None, parent_agent_id:None,
            tool_item_id:haider_protocol::ids::ItemId::new(format!("tool-{}",entry.template.name)), call_id:format!("call-{}",entry.template.name),
            metadata:hub.session_metadata(&parent).await.expect("metadata").expect("parent"), agent_type:None, lockdown:false, auto_hermetic:false,
        }, SpawnSubagent::from_tool_args(serde_json::json!({"task":"workflow","prompt":"work","workflow":format!("workflow_ref({})",entry.template.name),"workflow_trigger":"dependent_phases"})).expect("workflow request")).await;
        let error = result.err().expect("human workflow refused");
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|details| details.get("kind"))
                .and_then(serde_json::Value::as_str),
            Some("child_human_gate_forbidden"),
            "{} must be recognized, then refused for its human gate",
            entry.template.name
        );
    }
    assert!(
        hub.delegations_for_parent_run(parent, run)
            .await
            .expect("children")
            .is_empty()
    );
    drop(delegation);
    hub.shutdown().await.expect("hub close");
    store.close().await.expect("store close");
}

async fn public_spawn_establishment_restart(
    fail_before_accept: bool,
    parent_cancelled: Option<bool>,
    upgrade_fixture: u8,
) {
    use haider_protocol::ids::ItemId;
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("public-recovery-parent");
    let run = RunId::new("public-recovery-run");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &run,
        "public-recovery",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    let mut pin = store
        .read(&parent, 0, 1)
        .await
        .expect("seed envelope")
        .remove(0);
    pin.seq = 0;
    pin.event_id = EventId::new("public-recovery-pin");
    pin.run_id = Some(run.clone());
    pin.payload = serde_json::json!({"type":"headless_run_configured", "cwd":test_cwd(), "provider":"fake","model":"fake-model","max_output_tokens":4096,"agent_spawn":{"task":"test","prompt":"test prompt"}}).into();
    hub.append(std::slice::from_mut(&mut pin))
        .await
        .expect("pin");
    let coordinates = |metadata| SpawnCoordinates {
        parent_session_id: parent.clone(),
        parent_run_id: run.clone(),
        parent_branch_id: None,
        parent_agent_id: None,
        tool_item_id: ItemId::new("public-recovery-tool"),
        call_id: "public-recovery-call".into(),
        metadata,
        agent_type: None,
        lockdown: false,
        auto_hermetic: false,
    };
    let request = SpawnSubagent::from_tool_args(if parent_cancelled.is_some() {
        serde_json::json!({"task":"test","prompt":"test prompt","workflow":"deeper","workflow_trigger":"dependent_phases"})
    } else {
        serde_json::json!({"task":"test","prompt":"test prompt"})
    })
    .expect("spawn request");
    let metadata = hub
        .session_metadata(&parent)
        .await
        .expect("metadata")
        .expect("parent");
    let delegation = if fail_before_accept {
        DelegationHandle::fail_after_establishment_row(hub.clone())
    } else {
        DelegationHandle::new(hub.clone())
    };
    let first = delegation
        .establish(coordinates(metadata), request.clone())
        .await;
    assert_eq!(first.is_err(), fail_before_accept);
    let record = hub
        .delegations_for_parent_run(parent.clone(), run.clone())
        .await
        .expect("records")
        .remove(0);
    assert_eq!(
        store
            .turn_ordinal(record.child_session_id.clone(), record.child_run_id.clone())
            .await
            .expect("ordinal")
            .is_none(),
        fail_before_accept
    );
    if let Some(terminal) = parent_cancelled {
        store
            .cancel_turn(TurnCancelCommand {
                command_id: "public-recovery-parent-cancel".into(),
                request_digest: "public-recovery-parent-cancel-digest".into(),
                request_json: r#"{"reason":"test interrupted establishment cancellation"}"#.into(),
                session_id: parent.clone(),
                worker_generation: store.worker_generation(),
                run_id: run.clone(),
                cancelling_event_id: EventId::new("public-recovery-parent-cancelling"),
                device_id: DeviceId::new("public-recovery-device"),
            })
            .await
            .expect("seed durable parent cancellation without live child cleanup");
        if terminal {
            let payloads =
                crate::turn_recovery::cancelled_resumption_payloads(&store, &parent, &run)
                    .await
                    .expect("parent cancellation closure");
            let mut envelopes = payloads
                .into_iter()
                .enumerate()
                .map(|(index, payload)| {
                    let mut envelope = pin.clone();
                    envelope.seq = 0;
                    envelope.event_id = EventId::new(format!("parent-cancel-terminal-{index}"));
                    if matches!(payload, EventPayload::SessionState(_)) {
                        envelope.run_id = None;
                    }
                    envelope.payload = serde_json::to_value(payload).expect("payload").into();
                    envelope
                })
                .collect::<Vec<_>>();
            store.append(&mut envelopes).await.expect("parent terminal");
        }
    }
    drop(first);
    drop(delegation);
    hub.shutdown().await.expect("hub close");
    drop(hub);
    store.close().await.expect("store close");
    if upgrade_fixture > 0 {
        let db = rusqlite::Connection::open(root.path().join("store.sqlite"))
            .expect("synthetic upgrade fixture");
        let (id, json): (String, String) = db.query_row(
            "SELECT command_id, request_json FROM command_receipts WHERE method = 'session.create' AND session_id = ?1",
            [record.child_session_id.as_str()], |row| Ok((row.get(0)?,row.get(1)?)),
        ).expect("original child receipt");
        let mut body: serde_json::Value = serde_json::from_str(&json).expect("body");
        for key in [
            "inherited_account_alias",
            "inherited_provider_base_url",
            "inherited_provider_rebind_id",
            "inheritance_parent_session_id",
            "max_tokens_source",
        ] {
            body.as_object_mut().expect("object").remove(key);
        }
        assert_eq!(body.as_object().expect("exact 8ffc5866 key set").len(), 10);
        let old_json = body.to_string();
        db.execute(
            "UPDATE command_receipts SET request_json=?2, request_digest=?3 WHERE command_id=?1",
            rusqlite::params![
                id,
                old_json,
                blake3::hash(old_json.as_bytes()).to_hex().to_string()
            ],
        )
        .expect("old schema receipt");
        if upgrade_fixture == 2 {
            db.execute(
                "DELETE FROM delegations WHERE agent_id=?1",
                [record.agent_id.as_str()],
            )
            .expect("crash before relation commit");
        }
    }
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let work = crate::turn_recovery::recover_interrupted_turns(&store, &DeviceId::new("restart"))
        .await
        .expect("recovery");
    if parent_cancelled.is_some() {
        let only_cancelled_delivery = |work: &[crate::turn_recovery::RecoveredWork]| {
            work.len() <= 1
                && work.iter().all(|work| {
                    matches!(work,
                    crate::turn_recovery::RecoveredWork::DetachedChildren(children)
                        if children.agents.as_slice() == [(record.agent_id.clone(),
                            haider_protocol::subagent_stop::DetachedReasonV1::MainStopped)])
                })
        };
        assert!(
            only_cancelled_delivery(&work),
            "abandoned parent and child may only collect the exact owed cancellation result"
        );
        let settled = store
            .delegation(record.agent_id.clone())
            .await
            .expect("settled relation")
            .expect("relation");
        assert_eq!(settled.state, haider_core::DelegationState::Collected);
        assert_eq!(
            settled.report.expect("cancelled report").verified,
            haider_protocol::agent::ReportVerification::Red
        );
        assert_eq!(
            store
                .graph_status(&record.child_session_id)
                .await
                .expect("graph")
                .expect("child graph")
                .phase,
            haider_protocol::graph::GraphPhase::Abandoned
        );
        let child_events = store
            .read(&record.child_session_id, 0, 1024)
            .await
            .expect("child events");
        let states = child_events
            .iter()
            .filter(|event| event.run_id.as_ref() == Some(&record.child_run_id))
            .filter_map(|event| match event.payload.decode_event() {
                Ok(EventPayload::RunState(state)) => Some(state),
                _ => None,
            })
            .collect::<Vec<_>>();
        if fail_before_accept {
            assert!(
                states.is_empty(),
                "recovery must not invent child acceptance"
            );
        } else {
            assert_eq!(states.last(), Some(&RunState::Cancelled));
        }
        let child_head = store
            .latest_seq(&record.child_session_id)
            .await
            .expect("child head");
        let parent_head = store.latest_seq(&parent).await.expect("parent head");
        let repeated =
            crate::turn_recovery::recover_interrupted_turns(&store, &DeviceId::new("restart"))
                .await
                .expect("idempotent recovery");
        assert!(
            only_cancelled_delivery(&repeated),
            "pending result collection remains recoverable without executable or duplicate work"
        );
        assert_eq!(
            store.latest_seq(&parent).await.expect("parent head"),
            parent_head,
            "repeated recovery must not duplicate cancellation or delivery obligations"
        );
        assert_eq!(
            store
                .latest_seq(&record.child_session_id)
                .await
                .expect("child head"),
            child_head
        );
        store.close().await.expect("store close");
        return;
    }
    assert_eq!(
        work.len(),
        1,
        "child cannot cross the broker outcome boundary by independent queued recovery"
    );
    assert!(
        matches!(&work[0], crate::turn_recovery::RecoveredWork::Queued(parent_work) if parent_work.accepted.session_id == parent)
    );
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("recovered hub");
    let metadata = hub
        .session_metadata(&parent)
        .await
        .expect("metadata")
        .expect("parent");
    let delegation = DelegationHandle::new(hub.clone());
    let replay = delegation
        .establish(coordinates(metadata), request)
        .await
        .expect("finish interrupted establishment");
    assert_eq!(replay.ticket.manifest.agent, record.agent_id);
    assert_eq!(
        hub.delegations_for_parent_run(parent.clone(), run.clone())
            .await
            .expect("records")
            .len(),
        1
    );
    assert!(
        store
            .turn_ordinal(record.child_session_id.clone(), record.child_run_id.clone())
            .await
            .expect("ordinal")
            .is_some()
    );
    assert_eq!(
        hub.session_metadata(&record.child_session_id)
            .await
            .expect("child metadata")
            .expect("child")
            .interaction_mode,
        haider_protocol::session::SessionInteractionModeV1::Autonomous
    );
    // A model-created descendant inherits no-human interaction but remains
    // subject to the ordinary workflow parent-attempt/parent-slot contract.
    let descendant = delegation.establish(SpawnCoordinates {
        parent_session_id:record.child_session_id.clone(), parent_run_id:record.child_run_id.clone(), parent_agent_id:Some(record.agent_id.clone()),
        parent_branch_id:None, tool_item_id:ItemId::new("model-grandchild"), call_id:"model-grandchild-call".into(),
        metadata:hub.session_metadata(&record.child_session_id).await.expect("child metadata").expect("child"), agent_type:None, lockdown:false, auto_hermetic:false,
    }, SpawnSubagent::from_tool_args(serde_json::json!({"task":"workflow","prompt":"work","workflow":"deeper","workflow_trigger":"dependent_phases"})).expect("workflow request")).await;
    assert!(
        descendant.is_err(),
        "inherited headless interaction must not authorize a standalone model workflow"
    );
    assert!(
        hub.delegations_for_parent_run(record.child_session_id, record.child_run_id)
            .await
            .expect("descendants")
            .is_empty()
    );
    drop(delegation);
    hub.shutdown().await.expect("hub close");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn public_spawn_restart_finishes_row_committed_before_child_acceptance() {
    public_spawn_establishment_restart(true, None, 0).await;
}

#[tokio::test]
async fn public_spawn_restart_fences_accepted_child_until_broker_completion() {
    public_spawn_establishment_restart(false, None, 0).await;
}

#[tokio::test]
async fn public_spawn_restart_cancels_unlaunched_child_for_abandoned_parent() {
    for terminal in [false, true] {
        for fail_before_accept in [false, true] {
            public_spawn_establishment_restart(fail_before_accept, Some(terminal), 0).await;
        }
    }
}

#[tokio::test]
async fn public_spawn_upgrade_replays_create_before_child_acceptance() {
    public_spawn_establishment_restart(true, None, 1).await;
}

#[tokio::test]
async fn public_spawn_upgrade_replays_create_after_child_acceptance() {
    public_spawn_establishment_restart(false, None, 1).await;
}

#[tokio::test]
async fn public_spawn_upgrade_recovers_crash_after_create_before_relation() {
    public_spawn_establishment_restart(true, None, 2).await;
}

// These scripts exercise delegation lifecycle and authority directly. Declare
// that feature surface explicitly while retaining the normal coding tier.
fn delegation_tool_factory() -> std::sync::Arc<dyn crate::worker::TurnToolFactory> {
    crate::worker::DaemonDependencies::default()
        .with_tool_exposure(Some(vec![
            "spawn_subagent".into(),
            "message_subagent".into(),
            "request_input".into(),
        ]))
        .tool_factory
}

#[cfg(unix)]
use crate::connection::{ConnectionContext, DrainNotice, serve};
#[cfg(unix)]
use crate::delegation::StallDeadlineTestClock;
use crate::delegation::{
    DelegationHandle, MessageCoordinates, SpawnCoordinates, anchored_child_wait_deadline,
    callsign_from_identity,
};
use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::worker::{
    BrokerToolFactory, ProviderFactory, ResolvedTurnProvider, TurnToolFactory, WorkerDependencies,
    WorkerManager, WorkerToolContext,
};
use async_trait::async_trait;
use haider_core::{
    BranchCreateCommand, CancelToken, EventIdGenerator, SessionCreateCommand, SqliteStoreHandle,
    StoreHandle, ToolDispatchResult, TurnAcceptCommand, TurnAdmissionDisposition,
    TurnCancelCommand,
};
use haider_protocol::DeliveryMode;
use haider_protocol::EventPayload;
use haider_protocol::agent::{AgentMessageDelivery, AgentMessageReceipt, AgentMessaged, ChipState};
use haider_protocol::effect::{EffectOutcome, EffectPhase};
#[cfg(unix)]
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
use haider_protocol::error::ErrorCode;
#[cfg(unix)]
use haider_protocol::ids::MenuId;
use haider_protocol::ids::{AgentId, BranchId, DeviceId, EventId, RunId, SessionId};
#[cfg(unix)]
use haider_protocol::item::ItemDelta;
use haider_protocol::item::{ItemEvent, TurnItem};
#[cfg(unix)]
use haider_protocol::menu::{AnswerVia, Menu, MenuScope};
use haider_protocol::provider::{Block, CapabilityDoc, FinishReason};
use haider_protocol::session::SessionMetadataV1;
use haider_protocol::state::{RunState, WaitReason};
#[cfg(unix)]
use haider_provider::FakeInputKind;
use haider_provider::{
    FakeProvider, FakeStep, Provider, ProviderError, ProviderStream, TurnRequest,
};
#[cfg(unix)]
use haider_rpc::{
    AttachMode, CancelStatus, Capability, CapabilitySet, ClientKind, CommandId, Hello, RequestBody,
    RequestId, ResponseBody, WIRE_PROTOCOL_VERSION, WireFrame, uds_codec,
};
use haider_tools::{MessageSubagent, SpawnSubagent};
#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::sync::watch;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Duration, timeout};

/// An explicit parent deadline is the only bound for a delegated wait.
#[test]
fn explicit_parent_deadline_is_not_shortened_by_child_fallback() {
    let parent_started_at_ms = 1_000;
    let first_now_unix_ms = parent_started_at_ms;
    let first_now = tokio::time::Instant::now();
    let explicit_parent_deadline = first_now + Duration::from_secs(600);
    let fallback = Duration::from_secs(241);

    let first_hop_deadline = anchored_child_wait_deadline(
        first_now,
        first_now_unix_ms,
        parent_started_at_ms,
        fallback,
        Some(explicit_parent_deadline),
    );
    let second_hop_deadline = anchored_child_wait_deadline(
        first_now + Duration::from_secs(60),
        first_now_unix_ms + 60_000,
        parent_started_at_ms,
        fallback,
        Some(explicit_parent_deadline),
    );

    assert_eq!(first_hop_deadline, explicit_parent_deadline);
    assert_eq!(second_hop_deadline, first_hop_deadline);
}

/// MUTATION CHECK: collapse every child wait to Thinking and the route-outage
/// chip loses its typed parked state. A parent's own delegated wait remains a
/// local-child coordination state; mirroring the child never cancels it.
#[test]
fn child_route_outage_is_waiting_while_parent_local_child_wait_stays_thinking() {
    assert_eq!(
        crate::delegation::chip_for_run_state(&RunState::Waiting {
            reason: WaitReason::NetworkUnavailable,
        }),
        Some(ChipState::Waiting)
    );
    assert_eq!(
        crate::delegation::chip_for_run_state(&RunState::Waiting {
            reason: WaitReason::LocalChild,
        }),
        Some(ChipState::Thinking)
    );
}

#[test]
fn parked_child_remains_a_live_waiting_chip() {
    assert_eq!(
        crate::delegation::chip_for_run_state(&RunState::Waiting {
            reason: WaitReason::UsageLimit {
                until_ms: Some(1_700_000_000_000),
                window: "weekly".to_owned(),
                provider: "anthropic".to_owned(),
                account: "work".to_owned(),
                source: haider_protocol::state::LimitResetSource::Header,
                credit_offer: false,
            },
        }),
        Some(ChipState::Waiting)
    );
    assert!(crate::delegation::parked_child_extends_wait(None, true));
    assert!(!crate::delegation::parked_child_extends_wait(None, false));
    assert!(crate::delegation::parked_child_extends_wait(
        Some(tokio::time::Instant::now() + Duration::from_secs(1)),
        true,
    ));
    assert!(!crate::delegation::parked_child_extends_wait(
        Some(tokio::time::Instant::now() - Duration::from_secs(1)),
        true,
    ));
}

/// LAW E1d: a child resolves to the intersection of its requested grant and
/// its durable parent's ceiling. MUTATION: return the requested grant without
/// intersection and `fs_write` reappears, failing this test.
#[test]
fn e1d_child_grant_cannot_exceed_parent_and_within_ceiling_survives() {
    use haider_protocol::agent::Grant;
    use haider_protocol::effect::EffectClass;

    let parent = Grant {
        tools: vec!["fs_read".into(), "spawn_subagent".into()],
        effect_ceiling: vec![EffectClass::FsRead, EffectClass::AgentSpawn],
    };
    let resolved = crate::worker::intersect_grant(crate::worker::default_child_grant(), &parent);

    assert!(resolved.tools.contains(&"fs_read".to_owned()));
    assert!(resolved.tools.contains(&"spawn_subagent".to_owned()));
    assert!(!resolved.tools.contains(&"fs_write".to_owned()));
    assert!(!resolved.tools.contains(&"process_exec".to_owned()));
    assert!(resolved.effect_ceiling.contains(&EffectClass::FsRead));
    assert!(!resolved.effect_ceiling.contains(&EffectClass::FsWrite));

    let factory: Arc<dyn TurnToolFactory> = Arc::new(crate::worker::BrokerToolFactory);
    let declared = crate::worker::advertised_tool_definitions(
        &factory,
        Some(&resolved),
        "fake",
        crate::worker::WebCapabilityDegrade::default(),
    );
    let names = declared
        .iter()
        .map(|definition| definition.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"fs_read"));
    assert!(!names.contains(&"fs_write"));
    assert!(!names.contains(&"process_exec"));
}

#[test]
fn e1a_worker_maps_denial_anchor_miss_and_nonzero_process_to_failure_status() {
    use haider_protocol::ids::EffectId;
    use haider_protocol::item::ToolStatus;
    use haider_protocol::tool::ToolResultStatus;
    use haider_tools::{FsEditAnchorMismatch, ProcessResult};

    let denied = crate::worker::typed_tool_result(&haider_tools::ToolError::PermissionDenied {
        reason: "policy says no".into(),
    })
    .expect("typed denial");
    assert_eq!(denied.status, ToolResultStatus::Rejected);
    assert_eq!(denied.reason.as_deref(), Some("policy says no"));

    let anchor = crate::worker::typed_tool_result(&haider_tools::ToolError::EditAnchor(
        FsEditAnchorMismatch {
            path: "missing.txt".into(),
            matches: 0,
            replace_all: false,
            nearest_candidate: None,
        },
    ))
    .expect("typed anchor conflict");
    assert_eq!(anchor.status, ToolResultStatus::Conflict);
    assert!(
        anchor
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("anchor"))
    );

    let failed = crate::worker::process_result(ProcessResult {
        call_id: "exit-1".into(),
        effect: EffectId::new("effect-exit-1"),
        command_arg_digest: "blake3:args".into(),
        workspace_revision: None,
        workspace_mutation: None,
        status: ToolStatus::Failed,
        exit_code: Some(1),
        signal: None,
        output_bytes: 0,
        output_elided_bytes_at_least: 0,
        source_output_elided_bytes_at_least: 0,
        transcript_digest: format!("blake3:{}", blake3::hash(&[]).to_hex()),
        output_sha256: haider_protocol::tool::ToolTruncation::from_bytes(&[], 0).sha256,
        inline_output: Vec::new(),
        artifact: None,
        escalation_note: None,
        limit_reached: None,
        wall_timeout_ms: 1_000,
        max_output_bytes: 1_024,
        transcript_high_water_bytes: 0,
        lifecycle_events: Vec::new(),
    });
    assert_eq!(failed.status, ToolResultStatus::Failed);
    assert_eq!(failed.reason.as_deref(), Some("process exited with code 1"));
}

fn process_accounting_fixture(
    name: &str,
    output: &str,
    failed: bool,
) -> haider_tools::ProcessResult {
    use base64::Engine as _;

    haider_tools::ProcessResult {
        call_id: format!("fixture-{name}"),
        effect: haider_protocol::ids::EffectId::new(format!("effect-{name}")),
        command_arg_digest: format!("blake3:args-{name}"),
        workspace_revision: None,
        workspace_mutation: None,
        status: if failed {
            haider_protocol::item::ToolStatus::Failed
        } else {
            haider_protocol::item::ToolStatus::Completed
        },
        exit_code: failed.then_some(1),
        signal: None,
        output_bytes: output.len(),
        output_elided_bytes_at_least: 0,
        source_output_elided_bytes_at_least: 0,
        transcript_digest: format!("blake3:{}", blake3::hash(output.as_bytes()).to_hex()),
        output_sha256: haider_protocol::tool::ToolTruncation::from_bytes(output.as_bytes(), 0)
            .sha256,
        inline_output: vec![haider_tools::ProcessOutputChunk {
            stream: haider_protocol::item::OutputStream::Stdout,
            chunk_b64: base64::engine::general_purpose::STANDARD.encode(output),
        }],
        artifact: None,
        escalation_note: None,
        limit_reached: None,
        wall_timeout_ms: 60_000,
        max_output_bytes: 2 * 1024 * 1024,
        transcript_high_water_bytes: output.len(),
        lifecycle_events: Vec::new(),
    }
}

/// ROW-63 REGRESSION: two executions of the same tool call in different
/// sessions mint different effect handles (session hash + broker start time).
/// Provider-facing `output` must stay byte-identical anyway: volatile capture
/// identity belongs to the durable envelope (`capture`/`effect_id`/`artifact`),
/// never to provider content, or identical conversations produce
/// nondeterministic requests and poisoned prompt-cache prefixes (AHRB row 63,
/// origin 752dfaa7).
#[test]
fn process_provider_output_is_byte_identical_across_sessions() {
    let fixture = |effect: &str, output: &str| {
        let mut result = process_accounting_fixture("row63", output, false);
        result.effect = haider_protocol::ids::EffectId::new(effect);
        result.artifact = Some(haider_protocol::ids::ArtifactRef::new("blake3:row63"));
        result
    };
    let provider_output = |result: &haider_protocol::tool::BoundedResult| {
        serde_json::from_str::<serde_json::Value>(result.payload_text()).expect("preview JSON")
            ["output"]
            .as_str()
            .expect("output text")
            .to_owned()
    };

    // Complete tiny output (the AHRB row-63 shape): the model already holds
    // every byte, so no paging pointer belongs in provider content at all.
    let first = crate::worker::process_result(fixture(
        "effect-session-742d2fda4783bd4f9d8243d8e1294700-1-1789323782886-1",
        "A",
    ));
    let second = crate::worker::process_result(fixture(
        "effect-session-452cd6428c00931eafe737cc106eb4aa-1-1789323783065-1",
        "A",
    ));
    let (first_out, second_out) = (provider_output(&first), provider_output(&second));
    assert_eq!(
        first_out, second_out,
        "provider content must not embed volatile capture identity"
    );
    assert!(!first_out.contains("effect-session-"), "{first_out:?}");

    // Reduced output still offers paging, through the deterministic
    // conversation-local `cap:<call_id>` alias with non-alarming framing.
    let large = (0..3_000)
        .map(|index| format!("unique diagnostic line {index}\n"))
        .collect::<String>();
    let first = crate::worker::process_result(fixture(
        "effect-session-742d2fda4783bd4f9d8243d8e1294700-1-1789323782886-2",
        &large,
    ));
    let second = crate::worker::process_result(fixture(
        "effect-session-452cd6428c00931eafe737cc106eb4aa-1-1789323783065-2",
        &large,
    ));
    let (first_out, second_out) = (provider_output(&first), provider_output(&second));
    assert_eq!(
        first_out, second_out,
        "paging pointer must be deterministic across sessions"
    );
    assert!(first_out.contains("task_output"), "{first_out:?}");
    assert!(first_out.contains("cap:fixture-row63"), "{first_out:?}");
    assert!(!first_out.contains("effect-session-"), "{first_out:?}");
    // Softened framing: everything was captured, so nothing may read as lost.
    assert!(!first_out.contains("unavailable"), "{first_out:?}");
    // The volatile handle stays reachable in the durable surface envelope.
    let value: serde_json::Value =
        serde_json::from_str(first.payload_text()).expect("preview JSON");
    assert!(
        value["capture"]
            .as_str()
            .expect("surface capture handle")
            .starts_with("capture:effect-session-"),
        "{:?}",
        value["capture"]
    );
}

/// ROW-63 PARITY for `test_run`: the summarized result is provider-facing
/// content too, so two executions in different sessions (different effect
/// handles) must produce byte-identical provider output, with counts and
/// verbatim failures intact and the volatile handle confined to the durable
/// `capture` field.
#[test]
fn test_run_provider_output_is_byte_identical_across_sessions() {
    let padding = (0..120)
        .map(|index| format!("test tests::pad_{index:03} ... ok\n"))
        .collect::<String>();
    let transcript = format!(
        "running 121 tests\n{padding}test tests::boom ... FAILED\n\nfailures:\n\n---- tests::boom stdout ----\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    tests::boom\n\ntest result: FAILED. 120 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.21s\n"
    );
    assert!(transcript.len() > 2_048, "must exceed the inline window");
    let fixture = |effect: &str| {
        let mut result = process_accounting_fixture("testrun63", &transcript, true);
        result.effect = haider_protocol::ids::EffectId::new(effect);
        result.artifact = Some(haider_protocol::ids::ArtifactRef::new("blake3:testrun63"));
        result
    };
    let first = crate::worker::test_run_result(fixture(
        "effect-session-742d2fda4783bd4f9d8243d8e1294700-1-1789323782886-1",
    ));
    let second = crate::worker::test_run_result(fixture(
        "effect-session-452cd6428c00931eafe737cc106eb4aa-1-1789323783065-1",
    ));
    let provider_output = |result: &haider_protocol::tool::BoundedResult| {
        serde_json::from_str::<serde_json::Value>(result.payload_text()).expect("preview JSON")
            ["output"]
            .as_str()
            .expect("output text")
            .to_owned()
    };
    let (first_out, second_out) = (provider_output(&first), provider_output(&second));
    assert_eq!(
        first_out, second_out,
        "test_run provider content must not embed volatile capture identity"
    );
    assert!(!first_out.contains("effect-session-"), "{first_out:?}");
    assert!(
        first_out.contains("test_run summary (format=cargo_test): 120 passed, 1 failed, 0 ignored"),
        "{first_out:?}"
    );
    assert!(first_out.contains("--- tests::boom ---"));
    assert!(first_out.contains("assertion `left == right` failed"));
    assert!(first_out.contains("cap:fixture-testrun63"), "{first_out:?}");
    let value: serde_json::Value =
        serde_json::from_str(first.payload_text()).expect("preview JSON");
    assert!(
        value["capture"]
            .as_str()
            .expect("surface capture handle")
            .starts_with("capture:effect-session-"),
        "{:?}",
        value["capture"]
    );
    assert_eq!(value["test_summary"]["format"], "cargo_test");
    assert_eq!(value["test_summary"]["counts"]["failed"], 1);
    assert_eq!(value["test_summary"]["failing_tests"][0], "tests::boom");
    assert!(value["test_summary"].get("cargo_ambiguity").is_none());
    assert_eq!(
        first.status,
        haider_protocol::tool::ToolResultStatus::Failed
    );
    assert_eq!(
        first.reason.as_deref(),
        Some("process exited with code 1"),
        "same failure semantics as process_exec"
    );
}

/// Structured callers receive wave parser counts and failure names.
#[test]
fn test_run_keeps_possible_failures_in_its_structured_summary() {
    let raw = include_str!(
        "../../haider-tools/tests/fixtures/test_output_ambiguity/class-different-binary.raw"
    );
    let expected = haider_tools::summarize_test_output(raw);
    let mut input = process_accounting_fixture("public-tiers", raw, true);
    input.artifact = Some(haider_protocol::ids::ArtifactRef::new(
        "blake3:public-tiers",
    ));
    let result = crate::worker::test_run_result(input);
    let value: serde_json::Value =
        serde_json::from_str(result.payload_text()).expect("preview JSON");
    assert_eq!(
        value["test_summary"]["counts"],
        serde_json::json!(expected.counts)
    );
    assert_eq!(
        value["test_summary"]["failing_tests"],
        serde_json::json!(
            expected
                .failures
                .iter()
                .map(|f| &f.name)
                .collect::<Vec<_>>()
        )
    );
    assert!(value["test_summary"].get("cargo_ambiguity").is_none());
    assert!(expected.counts.is_some() && !expected.failures.is_empty());
    assert!(raw.len() <= haider_tools::PROCESS_INLINE_RETENTION_BYTES);
    let output = value["output"].as_str().expect("output");
    assert!(output.contains("full output (complete):\n"));
    assert!(
        output.ends_with(raw),
        "the complete real capture stays inline"
    );
    assert!(!output.contains("cap:fixture-public-tiers"));
}

#[test]
fn test_run_300_possible_failures_keeps_bounded_structured_tiers_and_paging() {
    let raw = include_str!(
        "../../haider-tools/tests/fixtures/test_output_ambiguity/300-possible-failures.raw"
    );
    let expected = haider_tools::summarize_test_output(raw);
    let mut input = process_accounting_fixture("public-cap-tiers", raw, true);
    input.artifact = Some(haider_protocol::ids::ArtifactRef::new(
        "blake3:public-cap-tiers",
    ));
    let result = crate::worker::test_run_result(input);
    assert!(
        haider_tools::provider_request_text_projection_bytes(result.payload_text()) <= 64 * 1024
    );
    let value: serde_json::Value =
        serde_json::from_str(result.payload_text()).expect("whole preview JSON");
    let summary = &value["test_summary"];
    assert!(
        haider_tools::provider_request_text_projection_bytes(&summary.to_string()) <= 16 * 1024
    );
    assert_eq!(summary["counts"], serde_json::json!(expected.counts));
    let shown = summary["failing_tests"].as_array().expect("names");
    assert_eq!(
        shown.len() as u64 + summary["failing_tests_omitted"].as_u64().unwrap_or(0),
        expected.failures.len() as u64
    );
    for (actual, expected) in shown.iter().zip(&expected.failures) {
        assert_eq!(actual, &expected.name);
    }
    let output = value["output"].as_str().expect("rendered output");
    assert!(output.len() <= 16 * 1024);
    assert!(output.contains("cap:fixture-public-cap-tiers"));
    assert!(output.contains("task_output"));
}

/// Honesty floor: unrecognized output must degrade to `unknown` with no
/// counts, and a sub-window transcript embeds whole with no paging pointer.
#[test]
fn test_run_unknown_output_and_small_runs_stay_honest() {
    let unknown = crate::worker::test_run_result(process_accounting_fixture(
        "testrun-unknown",
        "make: *** [check] Error 2\nsomething custom failed\n",
        true,
    ));
    let value: serde_json::Value =
        serde_json::from_str(unknown.payload_text()).expect("preview JSON");
    let output = value["output"].as_str().expect("output text");
    assert!(output.contains("format=unknown"), "{output:?}");
    assert!(output.contains("counts unavailable (never inferred)"));
    assert_eq!(value["test_summary"]["counts"], serde_json::Value::Null);
    assert!(output.contains("full output (complete):"), "{output:?}");
    assert!(!output.contains("task_output("), "{output:?}");
}

/// Measures the complete serialized process-result projection, including JSON
/// escaping and marker/accounting overhead, rather than only reducer payloads.
#[test]
fn process_model_boundary_accounting_is_signed_deterministic_and_full_projection() {
    let listing = (0..100)
        .map(|index| format!("target/debug/deps/library-{index:03}.rlib"))
        .collect::<Vec<_>>()
        .join("\n");
    let grep = "src/lib.rs:9:needle\n".repeat(80);
    let cargo = concat!(
        "error[E0425]: cannot find value `missing` in this scope\n",
        " --> src/main.rs:3:5\n3 | missing();\n  | ^^^^^^^ not found\n",
        "For more information about this error, try rustc --explain E0425.\n",
        "error: could not compile `fixture` due to 1 previous error\n",
    );
    let file = "plain source line without adapter noise\n".repeat(80);
    let fixtures = [
        ("listing", "", listing, false),
        ("grep", "", grep, false),
        ("cargo", "cargo check", cargo.to_owned(), true),
        ("3kb-file", "", file, false),
    ];
    let mut total_before = 0u64;
    let mut total_after = 0u64;
    let mut total_net = 0i64;
    for (name, command, output, failed) in fixtures {
        let input = process_accounting_fixture(name, &output, failed);
        let result = crate::worker::process_result_with_command(command, input.clone(), None, None);
        let replay = crate::worker::process_result_with_command(command, input, None, None);
        assert_eq!(result, replay, "same input must reproduce exactly: {name}");
        let value: serde_json::Value =
            serde_json::from_str(result.payload_text()).expect("process preview JSON");
        if name == "cargo" {
            assert_eq!(value["output"].as_str(), Some(output.as_str()));
            assert_eq!(value["output_adapter"], "rust_compiler");
        }
        let (before, after, net) = if let Some(savings_value) = value.get("context_savings_detail")
        {
            let savings: haider_protocol::context::OutputSavings =
                serde_json::from_value(savings_value.clone()).expect("typed savings detail");
            assert_eq!(savings.scope, "process_result_model_boundary");
            assert_eq!(
                savings.output_bytes,
                u64::try_from(haider_tools::provider_request_text_projection_bytes(
                    result.payload_text(),
                ))
                .expect("fixture length fits u64")
            );
            assert_eq!(
                savings.estimated_net_tokens_saved,
                i64::try_from(savings.estimated_tokens_before).expect("fixture tokens fit i64")
                    - i64::try_from(savings.estimated_tokens_after)
                        .expect("fixture tokens fit i64")
            );
            assert!(
                value["output"]
                    .as_str()
                    .is_some_and(|output| output.lines().any(|line| {
                        serde_json::from_str::<serde_json::Value>(line)
                            .ok()
                            .and_then(|line| line.get("haider_elision_v1").cloned())
                            .is_some()
                    })),
                "{name}: {:?}",
                value["output"]
            );
            (
                savings.estimated_tokens_before,
                savings.estimated_tokens_after,
                savings.estimated_net_tokens_saved,
            )
        } else {
            let tokens = u64::try_from(
                haider_tools::provider_request_text_projection_bytes(&result.preview)
                    .saturating_add(3)
                    / 4,
            )
            .expect("fixture tokens fit u64");
            (tokens, tokens, 0)
        };
        total_before = total_before.saturating_add(before);
        total_after = total_after.saturating_add(after);
        total_net = total_net.saturating_add(net);
        eprintln!(
            "process-boundary fixture={name} before_tokens_estimate={before} after_tokens_estimate={after} net_tokens_saved_estimate={net}"
        );
    }
    assert_eq!(
        total_net,
        i64::try_from(total_before).expect("fixture tokens fit i64")
            - i64::try_from(total_after).expect("fixture tokens fit i64")
    );
    assert!(total_net > 0);
    let saved_per_million_input_tokens = total_net.saturating_mul(1_000_000)
        / i64::try_from(total_before).expect("fixture tokens fit i64");
    // Sub-retention-window process output remains byte-complete, as on the
    // wave. The Cargo fixture contributes 196 tokens to each projection:
    // command metadata no longer adds the 15-token Rust count header.
    // Compact original range unions and line counts add 58 estimated tokens across
    // listing and 3kb-file compared with the previous envelope. Grep and the
    // complete Cargo output stay unchanged. Source omissions exclude this
    // generated accounting overhead; only the envelope cost includes it.
    assert_eq!(
        (total_before, total_after, total_net),
        (2_803, 1_433, 1_370)
    );
    assert_eq!(saved_per_million_input_tokens, 488_762);
    eprintln!(
        "process-boundary cumulative measurement=provider_request_bytes_div_four_v1 before_tokens_estimate={total_before} after_tokens_estimate={total_after} net_tokens_saved_estimate={total_net} saved_per_1m_input_tokens_estimate={saved_per_million_input_tokens}"
    );

    let diagnostic = format!(
        "COMMAND cargo test --locked\n{}\nFAILURE: final linker diagnostic\n",
        (0..haider_tools::ORCHESTRATION_PREVIEW_MAX_BYTES / 8)
            .map(|index| format!("unique progress line {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let source = process_accounting_fixture("head-tail", &diagnostic, true);
    let raw_chunk = source.inline_output[0].chunk_b64.clone();
    let first = crate::worker::process_result(source.clone());
    let second = crate::worker::process_result(source);
    assert_eq!(
        first.preview, second.preview,
        "elision must be deterministic"
    );
    let value: serde_json::Value =
        serde_json::from_str(first.payload_text()).expect("process preview JSON");
    let output = value["output"].as_str().expect("bounded output text");
    assert!(output.contains("COMMAND cargo test --locked"));
    assert!(output.contains("FAILURE: final linker diagnostic"));
    assert!(output.contains("\"haider_elision_v1\""));
    assert_eq!(
        raw_chunk,
        process_accounting_fixture("head-tail", &diagnostic, true).inline_output[0].chunk_b64,
        "model projection must not mutate the captured output"
    );
}

#[test]
fn toolshape_legacy_one_mib_process_golden_replays_unchanged() {
    use haider_protocol::envelope::RawPayload;
    let fixture = include_str!("../tests/fixtures/toolshape/process_one_mib.json");
    let raw: RawPayload = serde_json::from_str(fixture).expect("historical golden");
    let replay = raw.decode_event().expect("historical replay");
    let restored = RawPayload::from_event(replay).expect("re-encode historical event");
    assert_eq!(
        serde_json::to_string_pretty(&restored).expect("historical JSON") + "\n",
        fixture
    );
}

#[test]
fn toolshape_one_mib_process_result_golden_preserves_payload_and_replays() {
    use haider_protocol::{EventPayload, envelope::RawPayload};
    let mut output = "x".repeat(1024 * 1024);
    output.replace_range(..17, "ORIGINAL-STDOUT!\n");
    output.replace_range(output.len() - 16.., "\nORIGINAL-TAIL!!");
    let input = process_accounting_fixture("one-mib", &output, false);
    let (result, source) = crate::worker::process_result_with_segments("", input, None, None);
    let marker = result.truncation.as_ref().expect("typed truncation");
    assert_eq!(marker.original_bytes, 1024 * 1024);
    assert_eq!(
        marker.sha256,
        haider_protocol::tool::ToolTruncation::from_bytes(output.as_bytes(), 0).sha256
    );
    assert_eq!(marker.payload_bytes, result.payload_text().len() as u64);
    assert_eq!(
        result.preview.lines().last(),
        Some(marker.marker().as_str())
    );
    let payload: serde_json::Value =
        serde_json::from_str(result.payload_text()).expect("original JSON payload");
    let selected = payload["output"].as_str().expect("stdout");
    assert!(selected.contains("ORIGINAL-STDOUT!"));
    assert!(selected.contains("ORIGINAL-TAIL!!"));
    assert!(
        selected.len() > 63 * 1024,
        "uses the larger orchestration preview"
    );
    assert!(selected.len() <= haider_tools::ORCHESTRATION_PREVIEW_MAX_BYTES);
    source_counts::assert_source_segments(&output, selected, &source);
    let event = EventPayload::ToolResult {
        call_id: "fixture-one-mib".into(),
        result,
    };
    let raw = RawPayload::from_event(event.clone()).expect("durable payload");
    assert_eq!(raw.decode_event().expect("replay"), event);
    let actual = serde_json::to_string_pretty(&raw).expect("golden JSON") + "\n";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/toolshape/process_one_mib_orchestration.json");
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("mkdir");
        std::fs::write(&path, &actual).expect("bless");
    }
    assert_eq!(
        actual,
        std::fs::read_to_string(path).expect("process golden")
    );
}

/// MUTATION CHECK: hard-code parent chip projection to `branch_id: None` or
/// omit `parent_branch_id` from the durable record. Expected RUNTIME failure:
/// the late child chip below paints main instead of branch A.
#[test]
fn delegation_parent_projection_is_pinned_to_the_spawn_branch() {
    use haider_core::{DelegationRecord, DelegationState};
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{AgentId, BranchId, ItemId, LeaseId};

    let branch_id = BranchId::new("parent-branch-a");
    let agent_id = AgentId::new("branch-child-agent");
    let record = DelegationRecord {
        agent_id: agent_id.clone(),
        child_session_id: SessionId::new("branch-child-session"),
        child_run_id: RunId::new("branch-child-run"),
        parent_session_id: SessionId::new("branch-parent-session"),
        parent_run_id: RunId::new("branch-parent-run"),
        parent_branch_id: Some(branch_id.clone()),
        call_id: "branch-spawn-call".into(),
        tool_item_id: ItemId::new("branch-spawn-item"),
        parent_agent_id: None,
        root_session_id: SessionId::new("branch-parent-session"),
        depth: 1,
        task: "test branch pin".into(),
        prompt: "report late".into(),
        manifest: AgentManifest {
            agent: agent_id.clone(),
            role: AgentRole::Subagent,
            task: "test branch pin".into(),
            callsign: None,
            model_profile: "fake-model".into(),
            grant: Grant {
                tools: Vec::new(),
                effect_ceiling: Vec::new(),
            },
            budget_tokens: Some(64),
            placement: Placement::Local,
            lease: LeaseId::new("branch-child-lease"),
            fencing_epoch: 1,
            attempt: 0,
            parent: None,
            coordinates: None,
            cli_scope: None,
        },
        state: DelegationState::Running,
        report: None,
    };
    let envelope = crate::delegation::chip_projection_envelope(
        &record,
        "late-chip-event",
        EventId::new("child-cause"),
        ChipState::Done,
        DeviceId::new("branch-chip-device"),
        7,
    )
    .expect("projection envelope");
    assert_eq!(envelope.branch_id, Some(branch_id.clone()));
    assert_eq!(envelope.run_id, Some(record.parent_run_id.clone()));
    assert!(matches!(
        envelope.payload.decode_event(),
        Ok(EventPayload::AgentChipState { agent, chip: ChipState::Done })
            if agent == agent_id
    ));
    let snapshot = haider_protocol::agent::AgentMetricsSnapshot {
        agent: Some(agent_id.clone()),
        session_id: record.child_session_id.clone(),
        head_seq: 12,
        started_at_ms: 100,
        terminal_at_ms: None,
        live: true,
        activity: None,
        tool_attempts: 2,
        usage: None,
    };
    let envelope = crate::delegation::metrics_projection_envelope(
        &record,
        "branch-metrics-event",
        EventId::new("child-metrics-cause"),
        snapshot.clone(),
        DeviceId::new("branch-metrics-device"),
        7,
    )
    .expect("metrics projection envelope");
    assert_eq!(envelope.branch_id, Some(branch_id.clone()));
    assert_eq!(envelope.run_id, Some(record.parent_run_id.clone()));
    assert_eq!(envelope.render.prompt, PromptRender::Omit);
    assert!(envelope.render.ui && envelope.render.durable);
    assert_eq!(
        haider_protocol::agent::AgentMetricsSnapshot::from_payload_value(&envelope.payload),
        Some(snapshot)
    );
    let message = format!("{}suffix", "é".repeat(205));
    let envelope = crate::delegation::agent_messaged_envelope(
        &record,
        "branch-message-event",
        EventId::new("child-message-cause"),
        &message,
        AgentMessageDelivery::DeliveredQueued,
        DeviceId::new("branch-message-device"),
        8,
    )
    .expect("message projection envelope");
    assert_eq!(envelope.branch_id, Some(branch_id));
    assert_eq!(envelope.run_id, Some(record.parent_run_id));
    assert_eq!(envelope.render.prompt, PromptRender::Omit);
    assert!(envelope.render.ui && envelope.render.durable);
    let fact = AgentMessaged::from_payload_value(&envelope.payload).expect("agent fact");
    assert_eq!(fact.agent, agent_id);
    assert_eq!(fact.delivery, AgentMessageDelivery::DeliveredQueued);
    assert_eq!(fact.preview.chars().count(), 200);
    assert_eq!(fact.preview, message.chars().take(200).collect::<String>());
}

/// MUTATION CHECK: drop the parent branch while converting
/// `SpawnCoordinates` into the durable record, or bypass spawn idempotency.
/// Expected RUNTIME failure: replay loses branch A or creates a second child
/// relation/run for the same parent tool call. Also remove the bounded
/// terminal tail: the final collection below then waits forever because this
/// fixture deliberately never appends the child SessionState::Idle fence.
#[tokio::test]
async fn established_spawn_captures_parent_branch_and_replays_one_child() {
    use haider_protocol::ids::{BranchId, ItemId};

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent_session = SessionId::new("branch-spawn-parent");
    let parent_run = RunId::new("branch-spawn-parent-run");
    let parent_branch = BranchId::new("branch-spawn-a");
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
        .expect("canonical cwd")
        .to_string_lossy()
        .into_owned();
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-branch-spawn-parent".into(),
        request_digest: "create-branch-spawn-parent-digest".into(),
        request_json: r#"{"session":"branch-spawn-parent"}"#.into(),
        session_id: parent_session.clone(),
        cwd: cwd.clone(),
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
        event_id: EventId::new("created-branch-spawn-parent"),
        device_id: DeviceId::new("branch-spawn-device"),
    })
    .await
    .expect("create parent");
    let metadata = SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: Some("https://synthetic.invalid".into()),
        provider_rebind_id: Some("parent-rebind".into()),
        cwd,
        provider: "fake".into(),
        account_alias: Some("parent-pin".into()),
        model_catalog_key: None,
        model: "fake-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
        permission_overrides: None,
        interaction_mode: Default::default(),
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    // The production collector derives its one fallback deadline from the
    // accepted parent's first durable run fact. Keep this direct coordinator
    // fixture honest by establishing that anchor before the child is spawned.
    let mut parent_started = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("branch-spawn-parent-started"),
        seq: 0,
        session_id: parent_session.clone(),
        branch_id: Some(parent_branch.clone()),
        run_id: Some(parent_run.clone()),
        agent_id: None,
        device_id: DeviceId::new("branch-spawn-device"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Thinking))
            .expect("parent run start payload")
            .into(),
    }];
    hub.append(&mut parent_started)
        .await
        .expect("append parent run start");
    let coordinates = || SpawnCoordinates {
        parent_session_id: parent_session.clone(),
        parent_run_id: parent_run.clone(),
        parent_branch_id: Some(parent_branch.clone()),
        parent_agent_id: None,
        tool_item_id: ItemId::new("branch-spawn-item"),
        call_id: "branch-spawn-call".into(),
        metadata: metadata.clone(),
        agent_type: None,
        lockdown: false,
        auto_hermetic: false,
    };
    let request = SpawnSubagent {
        background: false,
        wait_ms: None,
        request_budget: Some(haider_protocol::request_budget::RequestBudgetV1 {
            tranche: 40,
            hard_cap: 96,
        }),
        task: "test branch pin".into(),
        prompt: "report after branch switch".into(),
        model: None,
        provider: None,
        workflow: None,
        workflow_trigger: None,
        parent_slot: None,
        workflow_author: false,
        agent_type: None,
    };
    let delegation = DelegationHandle::new(hub.clone());
    let first = delegation
        .establish(coordinates(), request.clone())
        .await
        .expect("establish child");
    let replay = delegation
        .establish(coordinates(), request)
        .await
        .expect("replay child establishment");
    assert_eq!(first.ticket.id, replay.ticket.id);

    let records = hub
        .delegations_for_parent_run(parent_session, parent_run)
        .await
        .expect("parent delegations");
    assert_eq!(records.len(), 1);
    let child_metadata = store
        .session_metadata(&records[0].child_session_id)
        .await
        .expect("derived child metadata")
        .expect("typed child");
    assert_eq!(child_metadata.account_alias.as_deref(), Some("parent-pin"));
    assert_eq!(
        child_metadata.provider_base_url.as_deref(),
        Some("https://synthetic.invalid")
    );
    assert_eq!(
        child_metadata.provider_rebind_id.as_deref(),
        Some("parent-rebind")
    );
    assert_eq!(records[0].parent_branch_id, Some(parent_branch));
    assert_eq!(
        records[0]
            .manifest
            .request_budget()
            .expect("valid persisted policy"),
        Some(haider_protocol::request_budget::RequestBudgetV1 {
            tranche: 40,
            hard_cap: 96
        })
    );
    let child_events = store
        .read(&records[0].child_session_id, 0, 128)
        .await
        .expect("child events");
    let spawn_prompts = child_events
        .iter()
        .filter(|event| event.run_id.as_ref() == Some(&records[0].child_run_id))
        .filter_map(|event| {
            let EventPayload::UserMessage { text, .. } = event.payload.decode_event().ok()? else {
                return None;
            };
            Some((event, text))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        spawn_prompts.len(),
        1,
        "replaying one spawn must not create a second live child turn"
    );
    let (spawn_prompt, text) = &spawn_prompts[0];
    assert_eq!(
        text,
        "Delegated task: test branch pin\n\nreport after branch switch\n\nReturn a concise final report for the parent agent."
    );
    assert!(spawn_prompt.render.ui && spawn_prompt.render.durable);
    assert_eq!(spawn_prompt.render.prompt, PromptRender::Verbatim);
    assert!(
        child_events
            .iter()
            .filter(|event| event.run_id.as_ref() == Some(&records[0].child_run_id))
            .all(|event| event.branch_id.is_none()),
        "the child session retains its own main branch"
    );

    let child_session = records[0].child_session_id.clone();
    let child_run = records[0].child_run_id.clone();
    let mut terminal = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("branch-spawn-child-done"),
        seq: 0,
        session_id: child_session,
        branch_id: None,
        run_id: Some(child_run),
        agent_id: Some(first.ticket.manifest.agent.clone()),
        device_id: DeviceId::new("branch-spawn-device"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Done))
            .expect("child terminal payload")
            .into(),
    }];
    hub.append(&mut terminal)
        .await
        .expect("append child terminal without idle settlement");
    let bounded =
        DelegationHandle::with_settlement_tail_timeout(hub.clone(), Duration::from_millis(50));
    let collected = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        bounded.collect(
            &first.ticket,
            &CancelToken::new(),
            Some(tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT),
        ),
    )
    .await
    .expect("durable child terminal releases the parent without idle settlement")
    .expect("collect terminal child");
    assert_eq!(
        collected.report.summary,
        "subagent completed without a text report"
    );

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

struct InspectingProvider {
    inner: FakeProvider,
    store: SqliteStoreHandle,
    parent_session: SessionId,
    outcome_preceded_child: AtomicBool,
}

#[async_trait]
impl Provider for InspectingProvider {
    async fn capabilities(&self) -> CapabilityDoc {
        self.inner.capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        let is_child = request.messages.iter().any(|message| {
            message.blocks.iter().any(|block| {
                matches!(block, Block::Text { text } if text.starts_with("Delegated task:"))
            })
        });
        if is_child {
            let mut cursor = 0;
            let mut spawn_terminal = false;
            let mut observed = Vec::new();
            loop {
                let page = StoreHandle::read(&self.store, &self.parent_session, cursor, 256)
                    .await
                    .expect("read parent effect journal");
                if page.is_empty() {
                    break;
                }
                cursor = page.last().map_or(cursor, |event| event.seq);
                spawn_terminal |= page.into_iter().any(|event| {
                    observed.push(event.payload.clone());
                    event.payload.decode_event().is_ok_and(|payload| {
                        matches!(
                            payload,
                            EventPayload::Effect(EffectPhase::Outcome {
                                outcome: EffectOutcome::Ok,
                                ..
                            })
                        )
                    })
                });
            }
            assert!(spawn_terminal, "child started before outcome: {observed:?}");
            self.outcome_preceded_child
                .store(spawn_terminal, Ordering::SeqCst);
        }
        self.inner.stream_turn(request).await
    }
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

struct GatedSteerProvider {
    requests: Mutex<Vec<TurnRequest>>,
    request_count: AtomicUsize,
    gate_request: usize,
    gate_started: Arc<Notify>,
    release_gate: Arc<Notify>,
}

impl GatedSteerProvider {
    fn new(gate_request: usize) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            request_count: AtomicUsize::new(0),
            gate_request,
            gate_started: Arc::new(Notify::new()),
            release_gate: Arc::new(Notify::new()),
        }
    }

    fn requests(&self) -> Vec<TurnRequest> {
        self.requests.lock().expect("request lock").clone()
    }
}

#[async_trait]
impl Provider for GatedSteerProvider {
    async fn capabilities(&self) -> CapabilityDoc {
        FakeProvider::new(Vec::new()).capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().expect("request lock").push(request);
        let request_index = self.request_count.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel(4);
        if request_index == self.gate_request {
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
                        text: "steer incorporated".into(),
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

#[cfg(unix)]
struct GatedRecoveryProvider {
    inner: FakeProvider,
    request_count: AtomicUsize,
    child_stream_opened: Arc<Notify>,
    release_progress: Arc<Notify>,
    release_completion: Arc<Notify>,
}

#[cfg(unix)]
impl GatedRecoveryProvider {
    fn new(script: Vec<FakeStep>) -> Self {
        Self {
            inner: FakeProvider::new(script),
            request_count: AtomicUsize::new(0),
            child_stream_opened: Arc::new(Notify::new()),
            release_progress: Arc::new(Notify::new()),
            release_completion: Arc::new(Notify::new()),
        }
    }
}

#[cfg(unix)]
#[async_trait]
impl Provider for GatedRecoveryProvider {
    async fn capabilities(&self) -> CapabilityDoc {
        self.inner.capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        let request_index = self.request_count.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.inner.stream_turn(request).await?;
        if request_index != 1 {
            return Ok(inner);
        }

        let (sender, receiver) = mpsc::channel(4);
        let child_stream_opened = Arc::clone(&self.child_stream_opened);
        let release_progress = Arc::clone(&self.release_progress);
        let release_completion = Arc::clone(&self.release_completion);
        let producer = tokio::spawn(async move {
            child_stream_opened.notify_one();
            release_progress.notified().await;
            let Some(first) = inner.recv().await else {
                return;
            };
            if sender.send(first).await.is_err() {
                return;
            }
            release_completion.notified().await;
            while let Some(item) = inner.recv().await {
                if sender.send(item).await.is_err() {
                    return;
                }
            }
        });
        Ok(ProviderStream::owned(receiver, producer))
    }
}

/// MUTATION CHECK: route a running-child message through a fresh queued run,
/// skip the worker nudge, omit the parent fact, count preview bytes, or drop
/// the child handoff line. Expected RUNTIME failure: the second request is not
/// the same-round steer, the receipt/fact changes, or the UTF-8/path pins fail.
#[tokio::test]
#[cfg(unix)]
async fn message_subagent_steers_running_child_and_journals_bounded_parent_fact() {
    use haider_protocol::ids::ItemId;

    let root = tempfile::tempdir().expect("temp profile");
    let workspace = tempfile::tempdir().expect("workspace");
    let workspace = std::fs::canonicalize(workspace.path()).expect("canonical workspace");
    let workspace_text = workspace.to_string_lossy().into_owned();
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(GatedSteerProvider::new(0));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    let parent_session = SessionId::new("message-running-parent");
    let parent_run = RunId::new("message-running-parent-run");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-message-running-parent".into(),
        request_digest: "create-message-running-parent-digest".into(),
        request_json: r#"{"session":"message-running-parent"}"#.into(),
        session_id: parent_session.clone(),
        cwd: workspace_text.clone(),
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
        event_id: EventId::new("created-message-running-parent"),
        device_id: DeviceId::new("message-running-device"),
    })
    .await
    .expect("create parent");
    terminalize_test_parent(&hub, &parent_session, &parent_run, "message-running").await;
    let handoff = crate::delegation::handoff_dir(&workspace_text, &parent_session);
    assert!(!handoff.exists(), "handoff must be lazy until first spawn");
    let delegation = DelegationHandle::new(hub.clone());
    let established = delegation
        .establish(
            SpawnCoordinates {
                parent_session_id: parent_session.clone(),
                parent_run_id: parent_run.clone(),
                parent_branch_id: None,
                parent_agent_id: None,
                tool_item_id: ItemId::new("message-running-spawn-item"),
                call_id: "message-running-spawn-call".into(),
                agent_type: None,
                lockdown: false,
                auto_hermetic: false,
                metadata: SessionMetadataV1 {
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
                    cwd: workspace_text.clone(),
                    provider: "fake".into(),
                    account_alias: None,
                    model_catalog_key: None,
                    model: "fake-model".into(),
                    max_tokens: 4096,
                    max_tokens_source: None,
                    system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
                    permission_overrides: None,
                    interaction_mode: Default::default(),
                    title: None,
                    effort: None,
                    fast: false,
                    cache_policy: Default::default(),
                    context_economy: Default::default(),
                    created_at_ms: 1,
                    agent_type: None,
                },
            },
            SpawnSubagent {
                background: false,
                wait_ms: None,
                request_budget: None,
                task: "parser audit".into(),
                prompt: "inspect the parser state machine".into(),
                model: None,
                provider: None,
                workflow: None,
                workflow_trigger: None,
                parent_slot: None,
                workflow_author: false,
                agent_type: None,
            },
        )
        .await
        .expect("establish child");
    let manifest_handoff = established
        .ticket
        .manifest
        .coordinates
        .as_ref()
        .and_then(|coordinates| coordinates.get("handoff_dir"))
        .and_then(serde_json::Value::as_str)
        .expect("manifest handoff coordinate");
    assert_eq!(manifest_handoff, handoff.to_string_lossy());
    assert_eq!(
        std::fs::read(handoff.join(".gitignore")).expect("ignore"),
        b"*"
    );
    let child_record = hub
        .delegation(established.ticket.manifest.agent.clone())
        .await
        .expect("delegation lookup")
        .expect("delegation row");
    delegation.launch(&established).await.expect("launch child");
    timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        provider.gate_started.notified(),
    )
    .await
    .expect("first child request");
    let first_request = provider.requests().remove(0);
    let handoff_line = format!(
        "Ephemeral parent handoff directory: {manifest_handoff} (EPHEMERAL; use it for shared specs, never durable storage)."
    );
    assert!(
        first_request
            .system_prompt
            .as_deref()
            .is_some_and(|system| !system.contains(&handoff_line)),
        "session-specific handoff coordinates must stay out of the shared base"
    );
    assert!(first_request.messages.iter().any(|message| {
        matches!(message.blocks.as_slice(), [Block::Text { text }] if text.contains(&handoff_line))
    }));

    let mut control = UdsControlClient::connect(hub.clone()).await;
    let _ = control.attach_control(parent_session.clone()).await;
    let message = format!("{}tail", "界".repeat(205));
    let receipt = control
        .message_agent(
            "message-running-command",
            parent_session.clone(),
            store.worker_generation(),
            established.ticket.manifest.agent.clone(),
            message.clone(),
        )
        .await
        .expect("steer running child over RPC");
    assert_eq!(receipt.delivery, AgentMessageDelivery::DeliveredSteer);
    assert_eq!(receipt.child_run_id, child_record.child_run_id);

    let replay = control
        .message_agent(
            "message-running-command",
            parent_session.clone(),
            store.worker_generation(),
            established.ticket.manifest.agent.clone(),
            message.clone(),
        )
        .await
        .expect("same message command replays");
    assert_eq!(replay, receipt);
    let conflict = control
        .message_agent(
            "message-running-command",
            parent_session.clone(),
            store.worker_generation(),
            established.ticket.manifest.agent.clone(),
            "different text must not cross the durable command fence".into(),
        )
        .await
        .expect_err("changed replay semantics rejected");
    assert_eq!(conflict.0, "invalid_argument");
    assert!(conflict.1.contains("different semantics"));
    provider.release_gate.notify_one();

    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while provider.requests().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("steered provider request");
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "same-command replay must not inject twice"
    );
    assert!(requests[1].messages.iter().any(|provider_message| {
        provider_message
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Text { text } if text == &message))
    }));
    let child_events = store
        .read(&child_record.child_session_id, 0, 256)
        .await
        .expect("child journal");
    let steered_runs = child_events
        .iter()
        .filter(|event| {
            event.payload.decode_event().is_ok_and(|payload| {
                matches!(payload, EventPayload::UserMessage { text, .. } if text == message)
            })
        })
        .filter_map(|event| event.run_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(steered_runs, vec![receipt.child_run_id.clone()]);

    let parent_events = store
        .read(&parent_session, 0, 256)
        .await
        .expect("parent journal");
    let fact = parent_events
        .iter()
        .find_map(|event| {
            AgentMessaged::from_payload_value(&event.payload).map(|fact| (event, fact))
        })
        .expect("parent AgentMessaged fact");
    assert_eq!(fact.1.agent, established.ticket.manifest.agent);
    assert_eq!(fact.1.delivery, AgentMessageDelivery::DeliveredSteer);
    assert_eq!(fact.1.preview.chars().count(), 200);
    assert_eq!(
        fact.1.preview,
        message.chars().take(200).collect::<String>()
    );
    assert!(fact.0.render.ui && fact.0.render.durable);
    assert_eq!(fact.0.render.prompt, PromptRender::Omit);

    control.close().await;
    hub.delete_session(parent_session.clone())
        .await
        .expect("delete quiesced parent session");
    assert!(
        store
            .session_metadata(&parent_session)
            .await
            .expect("read deleted parent metadata")
            .is_none()
    );
    assert!(
        !handoff.exists(),
        "parent deletion cleans ephemeral handoff"
    );
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: reuse the terminal spawn run or queue without submitting
/// it immediately. Expected RUNTIME failure: the receipt is not queued, the
/// run id is unchanged, or the second provider request never starts.
#[tokio::test]
async fn message_subagent_starts_an_idle_child_immediately() {
    use haider_protocol::ids::ItemId;

    let root = tempfile::tempdir().expect("temp profile");
    let workspace = tempfile::tempdir().expect("workspace");
    let workspace = std::fs::canonicalize(workspace.path())
        .expect("canonical workspace")
        .to_string_lossy()
        .into_owned();
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(GatedSteerProvider::new(1));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    let parent_session = SessionId::new("message-idle-parent");
    let parent_run = RunId::new("message-idle-parent-run");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-message-idle-parent".into(),
        request_digest: "create-message-idle-parent-digest".into(),
        request_json: r#"{"session":"message-idle-parent"}"#.into(),
        session_id: parent_session.clone(),
        cwd: workspace.clone(),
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
        event_id: EventId::new("created-message-idle-parent"),
        device_id: DeviceId::new("message-idle-device"),
    })
    .await
    .expect("create parent");
    terminalize_test_parent(&hub, &parent_session, &parent_run, "message-idle").await;
    let delegation = DelegationHandle::new(hub.clone());
    let established = delegation
        .establish(
            SpawnCoordinates {
                parent_session_id: parent_session.clone(),
                parent_run_id: parent_run.clone(),
                parent_branch_id: None,
                parent_agent_id: None,
                tool_item_id: ItemId::new("message-idle-spawn-item"),
                call_id: "message-idle-spawn-call".into(),
                agent_type: None,
                lockdown: false,
                auto_hermetic: false,
                metadata: SessionMetadataV1 {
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
                    cwd: workspace.clone(),
                    provider: "fake".into(),
                    account_alias: None,
                    model_catalog_key: None,
                    model: "fake-model".into(),
                    max_tokens: 4096,
                    max_tokens_source: None,
                    system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
                    permission_overrides: None,
                    interaction_mode: Default::default(),
                    title: None,
                    effort: None,
                    fast: false,
                    cache_policy: Default::default(),
                    context_economy: Default::default(),
                    created_at_ms: 1,
                    agent_type: None,
                },
            },
            SpawnSubagent {
                background: false,
                wait_ms: None,
                request_budget: None,
                task: "first pass".into(),
                prompt: "finish once".into(),
                model: None,
                provider: None,
                workflow: None,
                workflow_trigger: None,
                parent_slot: None,
                workflow_author: false,
                agent_type: None,
            },
        )
        .await
        .expect("establish child");
    let child_record = hub
        .delegation(established.ticket.manifest.agent.clone())
        .await
        .expect("delegation lookup")
        .expect("delegation row");
    let child_session = child_record.child_session_id.clone();
    delegation.launch(&established).await.expect("launch child");
    wait_for_state(&store, &child_session, |state| *state == RunState::Done).await;
    let parent_lease = hub
        .acquire_worker_lease(parent_session.clone())
        .await
        .expect("parent tool lease");
    let dispatcher = TurnToolFactory::create(
        &BrokerToolFactory,
        WorkerToolContext {
            lockdown: None,
            diagnostics: None,
            metadata: SessionMetadataV1 {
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
                cwd: workspace,
                provider: "fake".into(),
                account_alias: None,
                model_catalog_key: None,
                model: "fake-model".into(),
                max_tokens: 4096,
                max_tokens_source: None,
                system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
                permission_overrides: None,
                interaction_mode: Default::default(),
                title: None,
                effort: None,
                fast: false,
                cache_policy: Default::default(),
                context_economy: Default::default(),
                created_at_ms: 1,
                agent_type: None,
            },
            store: parent_lease,
            run_id: parent_run.clone(),
            turn_ordinal: 1,
            provider_request_ordinals: haider_provider::ProviderRequestOrdinal::new(0),
            turn_trace: None,
            run_deadline: None,
            branch_id: None,
            device_id: DeviceId::new("message-idle-tool-device"),
            event_ids: Arc::new(EventIdGenerator::new("message-idle-tool-event")),
            delegation: delegation.clone(),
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
    .expect("create production tool dispatcher")
    .expect("dispatcher available");
    let tool_result = dispatcher
        .execute(
            &parent_run,
            &haider_protocol::ids::ItemId::new("message-idle-tool-item"),
            "message-idle-tool-call",
            "message_subagent",
            serde_json::json!({
                "agent": established.ticket.manifest.agent.clone(),
                "message": "perform the follow-up pass"
            }),
            &CancelToken::new(),
        )
        .await
        .expect("execute production message_subagent tool");
    let ToolDispatchResult::Completed(tool_result) = tool_result else {
        panic!("message_subagent must complete with a receipt")
    };
    let receipt: AgentMessageReceipt =
        serde_json::from_str(&tool_result.preview).expect("decode tool delivery receipt");
    assert_eq!(receipt.delivery, AgentMessageDelivery::DeliveredQueued);
    assert_ne!(receipt.child_run_id, child_record.child_run_id);
    timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        provider.gate_started.notified(),
    )
    .await
    .expect("idle child starts second request");
    let running_tool_result = dispatcher
        .execute(
            &parent_run,
            &haider_protocol::ids::ItemId::new("message-idle-running-tool-item"),
            "message-idle-running-tool-call",
            "message_subagent",
            serde_json::json!({
                "agent": established.ticket.manifest.agent,
                "message": "steer the live follow-up before it finishes"
            }),
            &CancelToken::new(),
        )
        .await
        .expect("execute running-child message_subagent tool");
    let ToolDispatchResult::Completed(running_tool_result) = running_tool_result else {
        panic!("running message_subagent must complete with a receipt")
    };
    let running_receipt: AgentMessageReceipt = serde_json::from_str(&running_tool_result.preview)
        .expect("decode running tool delivery receipt");
    assert_eq!(
        running_receipt.delivery,
        AgentMessageDelivery::DeliveredSteer
    );
    assert_eq!(running_receipt.child_run_id, receipt.child_run_id);
    provider.release_gate.notify_one();
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while provider.requests().len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("running child consumes tool steer");
    assert!(
        provider.requests()[1]
            .messages
            .iter()
            .any(|provider_message| {
                provider_message.blocks.iter().any(|block| {
            matches!(block, Block::Text { text } if text == "perform the follow-up pass")
        })
            })
    );
    assert!(provider.requests()[2].messages.iter().any(|provider_message| {
        provider_message.blocks.iter().any(|block| {
            matches!(block, Block::Text { text } if text == "steer the live follow-up before it finishes")
        })
    }));
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// A hard-bound child retains its session, prompt history and frozen policy.
/// MUTATION CHECK: restart the child session or drop terminal tool history and
/// the scripted provider cannot find its prior tool result on the follow-up.
#[tokio::test]
async fn message_subagent_resumes_hard_bound_child_with_retained_tool_history() {
    use haider_protocol::ids::ItemId;

    let root = tempfile::tempdir().expect("temp profile");
    let workspace = tempfile::tempdir().expect("workspace");
    let workspace = std::fs::canonicalize(workspace.path())
        .expect("canonical workspace")
        .to_string_lossy()
        .into_owned();
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    std::fs::write(
        std::path::Path::new(&workspace).join("checkpoint.txt"),
        "retained tool evidence",
    )
    .expect("write fixture");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitText {
            text: "checkpointed partial work".into(),
        },
        FakeStep::EmitToolCall {
            call_id: "budget-child-read".into(),
            name: "fs_read".into(),
            args: serde_json::json!({"path":"checkpoint.txt"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "budget-child-read".into(),
        },
        FakeStep::EmitText {
            text: "continued without rereading".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    let parent_session = SessionId::new("message-budget-parent");
    let parent_run = RunId::new("message-budget-parent-run");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-message-budget-parent".into(),
        request_digest: "create-message-budget-parent-digest".into(),
        request_json: r#"{"session":"message-budget-parent"}"#.into(),
        session_id: parent_session.clone(),
        cwd: workspace.clone(),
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
        event_id: EventId::new("created-message-budget-parent"),
        device_id: DeviceId::new("message-budget-device"),
    })
    .await
    .expect("create parent");
    terminalize_test_parent(&hub, &parent_session, &parent_run, "message-budget").await;
    let delegation = DelegationHandle::new(hub.clone());
    let established = delegation
        .establish(
            SpawnCoordinates {
                parent_session_id: parent_session.clone(),
                parent_run_id: parent_run.clone(),
                parent_branch_id: None,
                parent_agent_id: None,
                tool_item_id: ItemId::new("message-budget-spawn-item"),
                call_id: "message-budget-spawn-call".into(),
                agent_type: None,
                lockdown: false,
                auto_hermetic: false,
                metadata: SessionMetadataV1 {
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
                    cwd: workspace.clone(),
                    provider: "fake".into(),
                    account_alias: None,
                    model_catalog_key: None,
                    model: "fake-model".into(),
                    max_tokens: 4096,
                    max_tokens_source: None,
                    system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
                    permission_overrides: None,
                    interaction_mode: Default::default(),
                    title: None,
                    effort: None,
                    fast: false,
                    cache_policy: Default::default(),
                    context_economy: Default::default(),
                    created_at_ms: 1,
                    agent_type: None,
                },
            },
            SpawnSubagent {
                background: false,
                wait_ms: None,
                request_budget: Some(haider_protocol::request_budget::RequestBudgetV1 {
                    tranche: 1,
                    hard_cap: 1,
                }),
                task: "first pass".into(),
                prompt: "finish once".into(),
                model: None,
                provider: None,
                workflow: None,
                workflow_trigger: None,
                parent_slot: None,
                workflow_author: false,
                agent_type: None,
            },
        )
        .await
        .expect("establish child");
    let child_record = hub
        .delegation(established.ticket.manifest.agent.clone())
        .await
        .expect("delegation lookup")
        .expect("delegation row");
    let child_session = child_record.child_session_id.clone();
    delegation
        .launch(&established)
        .await
        .expect("launch bounded child");
    wait_for_state(&store, &child_session, |state| *state == RunState::Errored).await;
    let first_events = store
        .read(&child_session, 0, 1024)
        .await
        .expect("child journal");
    assert!(first_events.iter().any(|event| matches!(
        event.payload.decode_event(),
        Ok(EventPayload::RunFailed {
            code: ErrorCode::RequestBudgetExceeded,
            ..
        })
    )));
    assert_eq!(provider.requests().len(), 1);

    let receipt = delegation
        .message(
            MessageCoordinates {
                parent_session_id: parent_session,
                parent_agent_id: None,
                command_id: "message-budget-resume".into(),
            },
            MessageSubagent {
                agent: established.ticket.manifest.agent.clone(),
                message: "Continue from the preserved checkpoint and tool result.".into(),
            },
        )
        .await
        .expect("message bounded child");
    assert_eq!(receipt.delivery, AgentMessageDelivery::DeliveredQueued);
    assert_ne!(receipt.child_run_id, child_record.child_run_id);
    wait_for_state(&store, &child_session, |state| *state == RunState::Done).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.blocks.iter().any(
                |block| matches!(block, Block::Text { text } if text == "checkpointed partial work")
            ))
    );
    assert!(requests[1].messages.iter().any(|message| message.blocks.iter().any(|block|
        matches!(block, Block::ToolResult { call_id, preview, .. } if call_id == "budget-child-read" && preview.contains("retained tool evidence"))
    )));
    let events = store
        .read(&child_session, 0, 1024)
        .await
        .expect("continued journal");
    let resumed_budget = events
        .iter()
        .find_map(|event| {
            if event.run_id.as_ref() != Some(&receipt.child_run_id) {
                return None;
            }
            let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
                event.payload.decode_event()
            else {
                return None;
            };
            haider_protocol::request_budget::RequestBudgetStatusV1::from_extension_item(&item)
        })
        .expect("continued turn has its own typed budget");
    assert_eq!(
        resumed_budget.phase,
        haider_protocol::request_budget::RequestBudgetPhaseV1::Progress
    );
    assert_eq!(resumed_budget.used, 1);
    assert_eq!(
        resumed_budget.budget.hard_cap, 1,
        "child policy survives continuation"
    );
    assert_eq!(resumed_budget.continuation.session_id, child_session);
    assert_eq!(
        resumed_budget.continuation.agent_id,
        Some(established.ticket.manifest.agent)
    );
    assert_eq!(events.iter().filter(|event| matches!(
        event.payload.decode_event(),
        Ok(EventPayload::Item(ItemEvent::Completed { item: TurnItem::ToolCall { call_id, .. }, .. })) if call_id == "budget-child-read"
    )).count(), 1, "completed tool is not repeated");
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: authorize by target id alone or by ancestry instead of
/// exact direct ownership. Expected RUNTIME failure: the foreign parent call
/// succeeds or loses the typed `not_owned_child` detail.
#[tokio::test]
async fn only_own_children_are_messageable_with_typed_error() {
    use haider_protocol::ids::ItemId;

    let root = tempfile::tempdir().expect("temp profile");
    let workspace = tempfile::tempdir().expect("workspace");
    let workspace = std::fs::canonicalize(workspace.path())
        .expect("canonical workspace")
        .to_string_lossy()
        .into_owned();
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let owner = SessionId::new("message-owner-parent");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-message-owner-parent".into(),
        request_digest: "create-message-owner-parent-digest".into(),
        request_json: r#"{"session":"message-owner-parent"}"#.into(),
        session_id: owner.clone(),
        cwd: workspace.clone(),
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
        event_id: EventId::new("created-message-owner-parent"),
        device_id: DeviceId::new("message-owner-device"),
    })
    .await
    .expect("create owner");
    let delegation = DelegationHandle::new(hub.clone());
    let established = delegation
        .establish(
            SpawnCoordinates {
                parent_session_id: owner,
                parent_run_id: RunId::new("message-owner-run"),
                parent_branch_id: None,
                parent_agent_id: None,
                tool_item_id: ItemId::new("message-owner-item"),
                call_id: "message-owner-call".into(),
                agent_type: None,
                lockdown: false,
                auto_hermetic: false,
                metadata: SessionMetadataV1 {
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
                    cwd: workspace,
                    provider: "fake".into(),
                    account_alias: None,
                    model_catalog_key: None,
                    model: "fake-model".into(),
                    max_tokens: 4096,
                    max_tokens_source: None,
                    system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
                    permission_overrides: None,
                    interaction_mode: Default::default(),
                    title: None,
                    effort: None,
                    fast: false,
                    cache_policy: Default::default(),
                    context_economy: Default::default(),
                    created_at_ms: 1,
                    agent_type: None,
                },
            },
            SpawnSubagent {
                background: false,
                wait_ms: None,
                request_budget: None,
                task: "owned child".into(),
                prompt: "do not cross parents".into(),
                model: None,
                provider: None,
                workflow: None,
                workflow_trigger: None,
                parent_slot: None,
                workflow_author: false,
                agent_type: None,
            },
        )
        .await
        .expect("establish owned child");
    let error = delegation
        .message(
            MessageCoordinates {
                parent_session_id: SessionId::new("foreign-parent"),
                parent_agent_id: None,
                command_id: "foreign-message".into(),
            },
            MessageSubagent {
                agent: established.ticket.manifest.agent,
                message: "steal this child".into(),
            },
        )
        .await
        .expect_err("foreign parent rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details["kind"].as_str()),
        Some("not_owned_child")
    );
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: submit the child before terminalizing AgentSpawn, keep the
/// tool effect open for the child's lifetime, skip Waiting(LocalChild), or
/// resume without the report. Expected runtime failure: the child provider
/// observes no spawn outcome, the parent state chain is wrong, or its second
/// request lacks `child report`.
#[tokio::test]
async fn production_spawn_effect_wait_and_report_chain_is_end_to_end() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let parent_session = SessionId::new("w6a-parent-session");
    let provider = Arc::new(InspectingProvider {
        inner: FakeProvider::new(vec![
            FakeStep::EmitToolCall {
                call_id: "spawn-call".into(),
                name: "spawn_subagent".into(),
                args: serde_json::json!({
                    "task": "tests",
                    "prompt": "run the focused test suite"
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
                call_id: "spawn-call".into(),
            },
            FakeStep::EmitText {
                text: "parent merged report".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]),
        store: store.clone(),
        parent_session: parent_session.clone(),
        outcome_preceded_child: AtomicBool::new(false),
    });
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            // Exercise the unpromoted default coding surface; no explicit
            // spawn exposure may conceal a conformance regression.
            tool_factory: crate::worker::DaemonDependencies::default()
                .with_tool_exposure(Some(Vec::new()))
                .tool_factory,
            delegation: None,
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
        .expect("canonical cwd")
        .to_string_lossy()
        .into_owned();
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-w6a-parent".into(),
        request_digest: "create-w6a-parent-digest".into(),
        request_json: r#"{"session":"w6a-parent"}"#.into(),
        session_id: parent_session.clone(),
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
        event_id: EventId::new("created-w6a-parent"),
        device_id: DeviceId::new("w6a-test-device"),
    })
    .await
    .expect("create parent");
    let fork_run = RunId::new("w6a-parent-fork-run");
    hub.accept_internal_turn(TurnAcceptCommand {
        command_id: "submit-w6a-parent-fork".into(),
        request_digest: "submit-w6a-parent-fork-digest".into(),
        request_json: r#"{"turn":"w6a-parent-fork"}"#.into(),
        session_id: parent_session.clone(),
        worker_generation: store.worker_generation(),
        run_id: fork_run.clone(),
        agent_id: None,
        branch_id: None,
        text: "stable delegation fork".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new("w6a-parent-fork-queued"),
        user_event_id: EventId::new("w6a-parent-fork-user"),
        active_event_id: EventId::new("w6a-parent-fork-active"),
        device_id: DeviceId::new("w6a-test-device"),
    })
    .await
    .expect("accept delegation fork");
    let mut fork_done = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("w6a-parent-fork-done"),
        seq: 0,
        session_id: parent_session.clone(),
        branch_id: None,
        run_id: Some(fork_run.clone()),
        agent_id: None,
        device_id: DeviceId::new("w6a-test-device"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Done))
            .expect("fork done payload")
            .into(),
    }];
    hub.append(&mut fork_done)
        .await
        .expect("terminalize delegation fork");
    let fork_events = store
        .read(&parent_session, 0, 64)
        .await
        .expect("fork events");
    let (fork_node, fork_seq) = fork_events
        .iter()
        .find_map(|event| {
            let EventPayload::NodeCommitted(node) = event.payload.decode_event().ok()? else {
                return None;
            };
            (event.run_id.as_ref() == Some(&fork_run)).then_some((node.node, event.seq))
        })
        .expect("delegation fork node");
    let branch_a = BranchId::new("w6a-parent-branch-a");
    let branch_b = BranchId::new("w6a-parent-branch-b");
    for (command_id, branch_id) in [
        ("create-w6a-parent-a", branch_a.clone()),
        ("create-w6a-parent-b", branch_b),
    ] {
        let request_json = serde_json::json!({"branch": branch_id}).to_string();
        store
            .create_branch(BranchCreateCommand {
                command_id: command_id.into(),
                request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
                request_json,
                session_id: parent_session.clone(),
                worker_generation: store.worker_generation(),
                branch_id,
                source_branch_id: None,
                fork_node_id: fork_node.clone(),
                fork_seq,
                name: None,
                event_id: EventId::new(format!("event-{command_id}")),
                device_id: DeviceId::new("w6a-test-device"),
            })
            .await
            .expect("create parent branch");
    }
    let parent_run = RunId::new("w6a-parent-run");
    let accepted = hub
        .accept_internal_turn(TurnAcceptCommand {
            command_id: "submit-w6a-parent".into(),
            request_digest: "submit-w6a-parent-digest".into(),
            request_json: r#"{"turn":"w6a-parent"}"#.into(),
            session_id: parent_session.clone(),
            worker_generation: store.worker_generation(),
            run_id: parent_run.clone(),
            agent_id: None,
            branch_id: Some(branch_a.clone()),
            text: "delegate the tests".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Steer,
            queued_event_id: EventId::new("w6a-parent-queued"),
            user_event_id: EventId::new("w6a-parent-user"),
            active_event_id: EventId::new("w6a-parent-active"),
            device_id: DeviceId::new("w6a-test-device"),
        })
        .await
        .expect("accept parent");
    assert_eq!(accepted.disposition, TurnAdmissionDisposition::Started);
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent worker");

    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let events = store
                .read(&parent_session, 0, 512)
                .await
                .expect("read parent");
            if events.iter().any(|event| {
                event.run_id.as_ref() == Some(&parent_run)
                    && event.payload.decode_event().is_ok_and(|payload| {
                        matches!(payload, EventPayload::RunState(RunState::Done))
                    })
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("parent completes");

    let requests = provider.inner.requests();
    assert!(
        provider.outcome_preceded_child.load(Ordering::SeqCst),
        "spawn outcome must commit before child provider work: {requests:?}"
    );
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.model == "fake-model"));
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "spawn_subagent"),
        "the first parent request advertises delegation without discovery"
    );
    // W6c deliberately supersedes W6a's nonrecursive assertion: children
    // retain the tool so the depth cap can return a provider-readable result.
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "spawn_subagent"),
        "W6c children may recurse through the same production tool"
    );
    assert!(requests[2].messages.iter().any(|message| {
        message.blocks.iter().any(|block| {
            matches!(
                block,
                Block::ToolResult { call_id, preview, .. }
                    if call_id == "spawn-call"
                        && preview.starts_with("agent: agent-")
                        && preview.ends_with("\n\nchild report")
            )
        })
    }));
    let parent_events = store.read(&parent_session, 0, 512).await.expect("parent");
    for event in parent_events
        .iter()
        .filter(|event| event.run_id.as_ref() == Some(&parent_run))
    {
        if matches!(
            event.payload.decode_event(),
            Ok(EventPayload::SessionState(_))
        ) {
            assert_eq!(event.branch_id, None);
        } else {
            assert_eq!(event.branch_id, Some(branch_a.clone()));
        }
    }
    let payloads = parent_events
        .iter()
        .filter_map(|event| event.payload.decode_event().ok())
        .collect::<Vec<_>>();
    let waiting = payloads
        .iter()
        .position(|payload| {
            matches!(
                payload,
                EventPayload::RunState(RunState::Waiting {
                    reason: WaitReason::LocalChild
                })
            )
        })
        .expect("parent waited");
    let resumed = payloads
        .iter()
        .enumerate()
        .skip(waiting + 1)
        .find_map(|(index, payload)| {
            matches!(payload, EventPayload::RunState(RunState::Thinking)).then_some(index)
        })
        .expect("parent resumed");
    assert!(
        !payloads[waiting + 1..resumed]
            .iter()
            .any(|payload| matches!(payload, EventPayload::SessionState(_)))
    );
    assert!(payloads.iter().any(|payload| {
        matches!(
            payload,
            EventPayload::Item(ItemEvent::Completed {
                item: TurnItem::ChildResult { report },
                ..
            }) if report.summary == "child report"
        )
    }));
    let spawned = payloads
        .iter()
        .find_map(|payload| match payload {
            EventPayload::AgentSpawned(manifest) => Some(manifest.clone()),
            _ => None,
        })
        .expect("spawn manifest");
    assert_eq!(spawned.task, "tests");
    let projected_prompt = parent_events
        .iter()
        .find(|event| {
            event.agent_id.as_ref() == Some(&spawned.agent)
                && event.payload.decode_event().is_ok_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::UserMessage { text, .. }
                            if text.contains("run the focused test suite")
                    )
                })
        })
        .expect("spawn prompt projected into child-scoped parent timeline");
    assert_eq!(projected_prompt.branch_id, Some(branch_a.clone()));
    assert!(projected_prompt.render.ui && projected_prompt.render.durable);
    assert_eq!(projected_prompt.render.prompt, PromptRender::Omit);
    // X1: the handle is stable identity data, not a restatement or parsing of
    // the already-separate task. Malformed/non-digest input stays unnamed.
    let identity = spawned
        .agent
        .as_str()
        .strip_prefix("agent-")
        .expect("minted agent id prefix");
    assert_eq!(
        spawned.callsign,
        callsign_from_identity(identity),
        "manifest persists the deterministic digest handle"
    );
    assert_ne!(spawned.callsign.as_deref(), Some(spawned.task.as_str()));
    assert_eq!(callsign_from_identity("not-a-delegation-digest"), None);
    let delegation = hub
        .delegation(spawned.agent.clone())
        .await
        .expect("delegation lookup")
        .expect("delegation row");
    let child_events = store
        .read(&delegation.child_session_id, 0, 512)
        .await
        .expect("child events");
    assert!(child_events.iter().all(|event| {
        event.run_id.as_ref() != Some(&delegation.child_run_id)
            || event.agent_id.as_ref() == Some(&spawned.agent)
    }));
    let child_attempts = child_events
        .iter()
        .filter(|event| event.run_id.as_ref() == Some(&delegation.child_run_id))
        .filter_map(|event| match event.payload.decode_event().ok()? {
            EventPayload::Item(ItemEvent::Completed { item, .. }) => {
                haider_protocol::cache::CacheRequestAttemptV1::from_extension_item(&item)
                    .and_then(|attempt| attempt.correlation)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !child_attempts.is_empty(),
        "delegated provider attempt is journaled"
    );
    assert!(child_attempts.iter().all(|attempt| {
        attempt.session_id == delegation.child_session_id
            && attempt.run_id == delegation.child_run_id
            && attempt.turn_ordinal == 1
            && attempt.request_kind == haider_protocol::cache::ProviderRequestKind::Side
    }));

    // OWNER DIRECTIVE (W6d): delegation is AUTOMATIC — the child is
    // created with writes+exec pre-allowed regardless of the parent's own
    // overrides (the parent here carries None), so a child tool call can
    // never park on a human.
    // MUTATION CHECK: inherit the parent's overrides (or None) in
    // `spawn_child`'s create — this assertion fails.
    let child_metadata = store
        .session_metadata(&delegation.child_session_id)
        .await
        .expect("child metadata read")
        .expect("child metadata present");
    assert_eq!(child_metadata.provider, "fake");
    assert_eq!(child_metadata.model, "fake-model");
    let child_pair = store
        .session_output_pair_at(
            delegation.child_session_id.clone(),
            child_events.last().expect("child journal").seq,
        )
        .await
        .expect("child pair snapshot")
        .expect("typed delegated creation receipt");
    assert_eq!(
        (
            child_pair.provider.as_str(),
            child_pair.model.as_str(),
            child_pair.max_tokens,
            child_pair.source
        ),
        (
            child_metadata.provider.as_str(),
            child_metadata.model.as_str(),
            child_metadata.max_tokens,
            child_metadata.max_tokens_source
        )
    );
    let overrides = child_metadata
        .permission_overrides
        .expect("child overrides present");
    assert!(overrides.allow_writes && overrides.allow_exec);

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

fn test_cwd() -> String {
    std::fs::canonicalize(std::env::current_dir().expect("cwd"))
        .expect("canonical cwd")
        .to_string_lossy()
        .into_owned()
}

async fn accept_parent(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    label: &str,
) -> haider_core::AcceptedTurn {
    accept_parent_with_interaction_mode(
        hub,
        session_id,
        run_id,
        label,
        haider_protocol::session::SessionInteractionModeV1::Interactive,
    )
    .await
}

async fn accept_parent_with_interaction_mode(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    label: &str,
    interaction_mode: haider_protocol::session::SessionInteractionModeV1,
) -> haider_core::AcceptedTurn {
    hub.create_internal_session_with_interaction_mode(
        SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-{label}"),
            request_digest: format!("create-{label}-digest"),
            request_json: format!(r#"{{"session":"{label}"}}"#),
            session_id: session_id.clone(),
            cwd: test_cwd(),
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
            event_id: EventId::new(format!("created-{label}")),
            device_id: DeviceId::new("w6c-test-device"),
        },
        interaction_mode,
        None,
        None,
    )
    .await
    .expect("create parent");
    hub.accept_internal_turn(TurnAcceptCommand {
        command_id: format!("submit-{label}"),
        request_digest: format!("submit-{label}-digest"),
        request_json: format!(r#"{{"turn":"{label}"}}"#),
        session_id: session_id.clone(),
        worker_generation: hub.worker_generation(),
        run_id: run_id.clone(),
        agent_id: None,
        branch_id: None,
        text: "delegate recursively".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Steer,
        queued_event_id: EventId::new(format!("queued-{label}")),
        user_event_id: EventId::new(format!("user-{label}")),
        active_event_id: EventId::new(format!("active-{label}")),
        device_id: DeviceId::new("w6c-test-device"),
    })
    .await
    .expect("accept parent")
}

async fn terminalize_test_parent(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    label: &str,
) {
    hub.accept_internal_turn(TurnAcceptCommand {
        command_id: format!("submit-{label}-parent"),
        request_digest: format!("submit-{label}-parent-digest"),
        request_json: format!(r#"{{"turn":"{label}-parent"}}"#),
        session_id: session_id.clone(),
        worker_generation: hub.worker_generation(),
        run_id: run_id.clone(),
        agent_id: None,
        branch_id: None,
        text: format!("parent coordinates for {label}"),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
        queued_event_id: EventId::new(format!("queued-{label}-parent")),
        user_event_id: EventId::new(format!("user-{label}-parent")),
        active_event_id: EventId::new(format!("active-{label}-parent")),
        device_id: DeviceId::new("s1-message-test-device"),
    })
    .await
    .expect("accept test parent");
    let mut terminal = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("done-{label}-parent")),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(run_id.clone()),
        agent_id: None,
        device_id: DeviceId::new("s1-message-test-device"),
        authority_epoch: 0,
        worker_generation: hub.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Done))
            .expect("parent done payload")
            .into(),
    }];
    hub.append(&mut terminal)
        .await
        .expect("terminalize test parent");
}

async fn wait_for_state(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    expected: impl Fn(&RunState) -> bool,
) {
    wait_for_state_within(
        store,
        session_id,
        haider_platform::TEST_WAIT_TIMEOUT,
        expected,
    )
    .await;
}

/// Multi-level delegation callers can select an explicit observation window.
/// The caller still asserts the durable state it expects.
async fn wait_for_state_within(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    within: Duration,
    expected: impl Fn(&RunState) -> bool,
) {
    let wall_started = std::time::Instant::now();
    let observed = timeout(within, async {
        loop {
            if wall_started.elapsed() >= within {
                break false;
            }
            let events = store.read(session_id, 0, 1024).await.expect("read run");
            if wall_started.elapsed() >= within {
                break false;
            }
            if events.iter().any(|event| {
                event.payload.decode_event().is_ok_and(
                    |payload| matches!(payload, EventPayload::RunState(state) if expected(&state)),
                )
            }) {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if !matches!(observed, Ok(true)) {
        let events = store
            .read(session_id, 0, 1024)
            .await
            .expect("diagnostic run read");
        let states = events
            .iter()
            .filter_map(|event| {
                let payload = event.payload.decode_event().ok()?;
                match payload {
                    EventPayload::RunState(state) => Some(format!("run:{state:?}")),
                    EventPayload::RunFailed { code, message, .. } => {
                        Some(format!("failed:{code:?}:{message}"))
                    }
                    EventPayload::MenuAnswered(answer) => {
                        Some(format!("menu_answered:{:?}", answer.via))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        panic!(
            "expected run state for {}; observed {states:?}",
            session_id.as_str()
        );
    }
}

#[cfg(unix)]
async fn wait_for_journal_event(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    observation_timeout: Duration,
    label: &str,
    expected: impl Fn(&EventPayload) -> bool,
) -> RawEnvelope {
    let observed = timeout(observation_timeout, async {
        loop {
            let events = store.read(session_id, 0, 1024).await.expect("read run");
            for event in events {
                if event
                    .payload
                    .decode_event()
                    .is_ok_and(|payload| expected(&payload))
                {
                    return event;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    match observed {
        Ok(event) => event,
        Err(_) => {
            let last = store
                .read(session_id, 0, 1024)
                .await
                .expect("read timed-out journal");
            panic!("timed out waiting for {label}; last child journal: {last:?}");
        }
    }
}

#[cfg(unix)]
async fn wait_for_wall_clock_after(
    committed_at_ms: u64,
    observation_timeout: Duration,
    label: &str,
) {
    timeout(observation_timeout, async {
        loop {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if now_ms > u128::from(committed_at_ms) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

/// A headless/autonomous parent projects automatic permission approval into
/// its delegated child while preserving the child's parent-answerable
/// request_input lifecycle.
#[cfg(unix)]
#[tokio::test]
async fn autonomous_parent_keeps_delegated_request_input_answerable() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "autonomous-child-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"ask","prompt":"ask, then continue"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitRequestInput {
            call_id: "autonomous-child-ask".into(),
            kind: FakeInputKind::Question,
            title: "which value?".into(),
            body: Vec::new(),
            options: Vec::new(),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "autonomous-child-ask".into(),
        },
        FakeStep::EmitText {
            text: "child continued without invented input".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "autonomous-child-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent collected autonomous child".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_stall_deadline(
                hub.clone(),
                Duration::from_secs(3),
            )),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("autonomous-child-parent");
    let parent_run = RunId::new("autonomous-child-parent-run");
    let accepted = accept_parent_with_interaction_mode(
        &hub,
        &parent_session,
        &parent_run,
        "autonomous-child",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    let child = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if let Some(child) = hub
                .delegations_for_parent_run(parent_session.clone(), parent_run.clone())
                .await
                .expect("delegation")
                .pop()
            {
                return child;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("delegated child is admitted");
    let child_metadata = store
        .session_metadata(&child.child_session_id)
        .await
        .expect("metadata read")
        .expect("metadata");
    assert_eq!(
        child_metadata.interaction_mode,
        haider_protocol::session::SessionInteractionModeV1::Interactive
    );
    assert!(
        child_metadata
            .permission_overrides
            .is_some_and(|overrides| overrides.auto_allow)
    );
    let (parent_menu, request_seq, worker_generation) =
        wait_for_parent_delegated_menu(&store, &parent_session, &child.agent_id).await;
    wait_for_state(&store, &child.child_session_id, |state| {
        matches!(state, RunState::InputRequired { .. })
    })
    .await;
    let mut control = UdsControlClient::connect(hub.clone()).await;
    let _ = control.attach_control(parent_session.clone()).await;
    control
        .answer_question(
            parent_session.clone(),
            parent_menu.id,
            request_seq,
            worker_generation,
        )
        .await;
    wait_for_state(&store, &child.child_session_id, |state| {
        matches!(state, RunState::Done)
    })
    .await;
    wait_for_state(&store, &parent_session, |state| {
        matches!(state, RunState::Done)
    })
    .await;
    let payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child events"),
    );
    assert!(!payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::ToolResult { result, .. }
            if serde_json::from_str::<serde_json::Value>(&result.preview)
                .is_ok_and(|value| value["code"] == "no_human_available")
    )));
    assert!(payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::MenuAnswered(answer) if answer.via == AnswerVia::Hook
    )));

    control.close().await;
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

// Every caller of this helper lives in a `cfg(unix)` test (the UDS/menu
// scenarios), so on Windows it has no callers at all and `-D warnings`
// turns dead_code into a build failure. Gate the helper with its callers.
#[cfg(unix)]
fn typed_payloads(events: &[haider_protocol::envelope::RawEnvelope]) -> Vec<EventPayload> {
    events
        .iter()
        // Raw journals may contain additive payload kinds introduced after
        // this exhaustive core enum. Keep this helper scoped to the typed
        // W6 payloads it is named for instead of rejecting forward facts.
        .filter_map(|event| serde_json::from_value(event.payload.clone().into()).ok())
        .collect()
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ParkedChildMode {
    Complete,
    StallAfterApproval,
    ParentWaitTimeout,
    ParentWaitTimeoutHang,
}

#[cfg(unix)]
struct ParkedChildHarness {
    _root: tempfile::TempDir,
    store: SqliteStoreHandle,
    hub: SessionHub,
    manager: WorkerManager,
    provider: Arc<FakeProvider>,
    parent_session: SessionId,
    child: haider_core::DelegationRecord,
    menu: Menu,
    request_seq: u64,
}

#[cfg(unix)]
struct UsageLimitChildHarness {
    _root: tempfile::TempDir,
    store: SqliteStoreHandle,
    hub: SessionHub,
    manager: WorkerManager,
    provider: Arc<FakeProvider>,
    parent_session: SessionId,
    parent_run: RunId,
    child: haider_core::DelegationRecord,
}

#[cfg(unix)]
enum UsageChildWait {
    Production,
    Supervised {
        budget: Duration,
        clock: Arc<StallDeadlineTestClock>,
    },
}

#[cfg(unix)]
async fn start_usage_limited_child(label: &str) -> UsageLimitChildHarness {
    start_usage_limited_child_with_timing(label, 8, 0, UsageChildWait::Production, Duration::ZERO)
        .await
}

#[cfg(unix)]
async fn start_usage_limited_child_with_timing(
    label: &str,
    reset_seconds: u64,
    delay_ms: u64,
    wait: UsageChildWait,
    admission_delay: Duration,
) -> UsageLimitChildHarness {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let call_id = format!("{label}-spawn");
    let (provider, quota_error) = FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: call_id.clone(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"usage-limit","prompt":"finish after reset"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ReplayHttpError {
            family: "openai".into(),
            status: 429,
            body: serde_json::json!({"error":{"code":"usage_limit_reached","resets_in_seconds":reset_seconds}})
                .to_string(),
        },
        FakeStep::Delay { ms: delay_ms },
        FakeStep::EmitText {
            text: "child resumed after reset".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult { call_id },
        FakeStep::EmitText {
            text: "parent collected resumed child".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ])
    .with_stream_barrier(2, 0);
    let provider = Arc::new(provider);
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    crate::worker::worker_limit_wait_tests::install_declared_quota_test_catalog(
        &hub,
        &["fake"],
        &["fake-model"],
    );
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(match wait {
                UsageChildWait::Production => DelegationHandle::new(hub.clone()),
                UsageChildWait::Supervised { budget, clock } => {
                    DelegationHandle::with_wait_budgets_and_stall_clock(
                        hub.clone(),
                        Duration::from_secs(2),
                        budget,
                        Duration::from_millis(100),
                        clock,
                    )
                }
            }),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new(format!("limit-{label}-parent"));
    let parent_run = RunId::new(format!("limit-{label}-parent-run"));
    let accepted = accept_parent(&hub, &parent_session, &parent_run, label).await;
    if !admission_delay.is_zero() {
        tokio::time::sleep(admission_delay).await;
    }
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&store, &parent_session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: WaitReason::LocalChild
            }
        )
    })
    .await;
    // Establish the parent wait before the provider publishes its quota response.
    quota_error.release();
    let child = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run.clone())
        .await
        .expect("delegation")
        .pop()
        .expect("child");
    wait_for_state(&store, &child.child_session_id, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: WaitReason::UsageLimit { .. }
            }
        )
    })
    .await;
    UsageLimitChildHarness {
        _root: root,
        store,
        hub,
        manager,
        provider,
        parent_session,
        parent_run,
        child,
    }
}

#[tokio::test]
#[cfg(unix)]
async fn production_stall_nudge_does_not_interrupt_a_usage_parked_child() {
    let harness = start_usage_limited_child("nudge-during-quota").await;
    // Start the actual production watcher only after the durable quota park,
    // so a possible pre-request stall cannot satisfy this observation.
    let watcher = DelegationHandle::with_nudge_deadline(harness.hub.clone(), Duration::ZERO);
    let agent = harness.child.agent_id.clone();
    let task = tokio::spawn(async move { watcher.watch_stall_nudge(agent).await });
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let payloads = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("parked child journal"),
    );
    assert!(!payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::UserMessage { text, .. } if text == "report your status or conclude"
    )));
    assert!(matches!(
        payloads.iter().rev().find_map(|payload| match payload {
            EventPayload::RunState(state) => Some(state),
            _ => None,
        }),
        Some(RunState::Waiting {
            reason: WaitReason::UsageLimit { .. }
        })
    ));
    task.abort();
    let _ = task.await;
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test(start_paused = true)]
#[cfg(unix)]
async fn parent_wait_survives_a_child_usage_reset_and_collects_its_result() {
    // Native store setup must not consume the short policy deadline.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let wait_clock = Arc::new(StallDeadlineTestClock::for_paused_wait_deadline());
    let harness = start_usage_limited_child_with_timing(
        "child-reset",
        8,
        0,
        UsageChildWait::Supervised {
            budget: Duration::from_secs(1),
            clock: wait_clock.clone(),
        },
        Duration::ZERO,
    )
    .await;
    tokio::time::resume();
    wait_clock.finish_wait_setup();
    clock_guard.abort();
    let _ = clock_guard.await;

    tokio::time::sleep(Duration::from_secs(6)).await;
    let child_events = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("child journal"),
    );
    assert!(
        child_events
            .iter()
            .any(|event| matches!(event, EventPayload::RunParked(_)))
    );
    assert!(!child_events.iter().any(|event| matches!(
        event,
        EventPayload::RunState(RunState::Cancelled | RunState::Errored)
    )));
    let parent_events = typed_payloads(
        &harness
            .store
            .read(&harness.parent_session, 0, 1024)
            .await
            .expect("parent journal"),
    );
    assert!(!parent_events.iter().any(|event| matches!(
        event,
        EventPayload::RunState(RunState::Cancelled | RunState::Errored)
    )));
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Done
    })
    .await;
    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Done
    })
    .await;
    assert_eq!(harness.provider.requests().len(), 4);
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test]
#[cfg(unix)]
async fn cancelling_a_usage_parked_child_leaves_the_parent_run_live() {
    let harness = start_usage_limited_child("child-cancel").await;
    let mut control = UdsControlClient::connect(harness.hub.clone()).await;
    let _ = control.attach_control(harness.parent_session.clone()).await;
    let status = control
        .cancel_agent(
            harness.parent_session.clone(),
            harness.child.agent_id.clone(),
            harness.store.worker_generation(),
        )
        .await;
    assert_eq!(status, CancelStatus::Accepted);
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Cancelled
    })
    .await;
    let parent_events = typed_payloads(
        &harness
            .store
            .read(&harness.parent_session, 0, 1024)
            .await
            .expect("parent journal"),
    );
    assert!(
        !parent_events
            .iter()
            .any(|event| matches!(event, EventPayload::RunState(RunState::Cancelled)))
    );
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test]
#[cfg(unix)]
async fn explicitly_stopping_parent_and_child_cancels_the_usage_park() {
    let harness = start_usage_limited_child("stop-all").await;
    let delegation = DelegationHandle::new(harness.hub.clone());
    // An older/different run in this session must not sweep this run's child.
    delegation
        .stop_subagent_tree(
            crate::delegation::SubagentTreeRoot::Run {
                session_id: harness.parent_session.clone(),
                run_id: RunId::new("unrelated-parent-run"),
            },
            "usage-park-stop-other-run",
        )
        .await
        .expect("unrelated run has no owned children");
    let child_events = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("child journal"),
    );
    let current = child_events.iter().rev().find_map(|event| match event {
        EventPayload::RunState(state) => Some(state),
        _ => None,
    });
    assert!(matches!(
        current,
        Some(RunState::Waiting {
            reason: haider_protocol::state::WaitReason::UsageLimit { .. }
        })
    ));
    let request_json = serde_json::json!({
        "session_id": harness.parent_session,
        "worker_generation": harness.store.worker_generation(),
        "run_id": harness.parent_run,
    })
    .to_string();
    harness
        .hub
        .cancel_internal_turn(TurnCancelCommand {
            command_id: "usage-park-stop-all".into(),
            request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
            request_json,
            session_id: harness.parent_session.clone(),
            worker_generation: harness.store.worker_generation(),
            run_id: harness.parent_run.clone(),
            cancelling_event_id: EventId::new("usage-park-stop-all-cancelling"),
            device_id: DeviceId::new("usage-park-stop-all-device"),
        })
        .await
        .expect("stop parent and its parked child");
    // Match headless.run.stop: persist the main cancellation before stopping
    // children, whose settlement can otherwise resume and finish the parent.
    delegation
        .stop_subagent_tree(
            crate::delegation::SubagentTreeRoot::Run {
                session_id: harness.parent_session.clone(),
                run_id: harness.parent_run.clone(),
            },
            "usage-park-stop-all",
        )
        .await
        .expect("headless stop-all sweeps its parked child");
    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Cancelled
    })
    .await;
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Cancelled
    })
    .await;
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test]
#[cfg(unix)]
async fn stopping_main_leaves_a_usage_parked_child_live_until_reset() {
    for (label, admission_delay) in [
        ("stop-main", Duration::ZERO),
        ("stop-main-delayed", Duration::from_secs(2)),
    ] {
        let harness = start_usage_limited_child_with_timing(
            label,
            8,
            0,
            UsageChildWait::Production,
            admission_delay,
        )
        .await;
        let request_json = serde_json::json!({
            "session_id": harness.parent_session,
            "worker_generation": harness.store.worker_generation(),
            "run_id": harness.parent_run,
        })
        .to_string();
        harness
            .hub
            .cancel_internal_turn(TurnCancelCommand {
                command_id: "usage-park-stop-main".into(),
                request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
                request_json,
                session_id: harness.parent_session.clone(),
                worker_generation: harness.store.worker_generation(),
                run_id: harness.parent_run.clone(),
                cancelling_event_id: EventId::new("usage-park-stop-main-cancelling"),
                device_id: DeviceId::new("usage-park-stop-main-device"),
            })
            .await
            .expect("stop only parent");
        wait_for_state(&harness.store, &harness.parent_session, |state| {
            *state == RunState::Cancelled
        })
        .await;
        let child_events = typed_payloads(
            &harness
                .store
                .read(&harness.child.child_session_id, 0, 1024)
                .await
                .expect("child journal"),
        );
        assert!(!child_events.iter().any(|payload| matches!(
            payload,
            EventPayload::RunState(RunState::Cancelling | RunState::Cancelled)
        )));
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if typed_payloads(
                    &harness
                        .store
                        .read(&harness.child.child_session_id, 0, 1024)
                        .await
                        .expect("child journal"),
                )
                .iter()
                .any(|payload| matches!(payload, EventPayload::RunState(RunState::Done)))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child resumes independently");
        harness.manager.shutdown().await.expect("manager shutdown");
        harness.hub.shutdown().await.expect("hub shutdown");
        harness.store.close().await.expect("store close");
    }
}

#[cfg(unix)]
async fn start_parked_child(
    label: &str,
    mode: ParkedChildMode,
    stall_deadline: Duration,
) -> ParkedChildHarness {
    start_parked_child_with_wait_budgets(
        label,
        mode,
        stall_deadline,
        Duration::from_secs(241),
        Duration::from_secs(1),
        None,
        None,
    )
    .await
}

#[cfg(unix)]
async fn start_parked_child_with_wait_budgets(
    label: &str,
    mode: ParkedChildMode,
    stall_deadline: Duration,
    run_wait_timeout: Duration,
    settlement_tail_timeout: Duration,
    observation_wait_ms: Option<u64>,
    stall_clock: Option<Arc<StallDeadlineTestClock>>,
) -> ParkedChildHarness {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let mut spawn_args = serde_json::json!({"task":"permission","prompt":"run one command"});
    if let Some(wait_ms) = observation_wait_ms {
        spawn_args["wait_ms"] = serde_json::json!(wait_ms);
    }
    let mut script = vec![
        FakeStep::EmitToolCall {
            call_id: format!("{label}-spawn"),
            name: "spawn_subagent".into(),
            args: spawn_args,
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        // W6d owner directive: children are AUTO-ALLOWED for writes/exec —
        // a permission park is unreachable. The parked-on-human laws ride
        // the still-real `request_input` (InputRequired) park instead.
        FakeStep::EmitRequestInput {
            call_id: format!("{label}-ask"),
            kind: FakeInputKind::Question,
            title: "which value?".into(),
            body: Vec::new(),
            options: Vec::new(),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
    ];
    match mode {
        ParkedChildMode::Complete => script.extend([
            FakeStep::ExpectToolResult {
                call_id: format!("{label}-ask"),
            },
            FakeStep::EmitText {
                text: "child continued after permission".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]),
        ParkedChildMode::StallAfterApproval => script.extend([
            FakeStep::ExpectToolResult {
                call_id: format!("{label}-ask"),
            },
            FakeStep::Hang,
        ]),
        ParkedChildMode::ParentWaitTimeout | ParkedChildMode::ParentWaitTimeoutHang => {
            // The child is still parked. The next provider request belongs to
            // the parent and must consume the bounded spawn observation.
            script.push(FakeStep::ExpectToolResult {
                call_id: format!("{label}-spawn"),
            });
            if matches!(mode, ParkedChildMode::ParentWaitTimeoutHang) {
                script.push(FakeStep::Hang);
            } else {
                script.extend([
                    FakeStep::EmitText {
                        text: "parent received a live child handle".into(),
                    },
                    FakeStep::Finish {
                        reason: FinishReason::EndTurn,
                    },
                ]);
            }
        }
    }
    if !matches!(
        mode,
        ParkedChildMode::ParentWaitTimeout | ParkedChildMode::ParentWaitTimeoutHang
    ) {
        script.extend([
            FakeStep::ExpectToolResult {
                call_id: format!("{label}-spawn"),
            },
            FakeStep::EmitText {
                text: "parent collected permission child".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]);
    }
    let provider = Arc::new(FakeProvider::new(script));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    crate::worker::worker_limit_wait_tests::install_declared_quota_test_catalog(
        &hub,
        &["fake"],
        &["fake-model"],
    );
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(match stall_clock {
                Some(clock) => DelegationHandle::with_wait_budgets_and_stall_clock(
                    hub.clone(),
                    stall_deadline,
                    run_wait_timeout,
                    settlement_tail_timeout,
                    clock,
                ),
                None if observation_wait_ms.is_some() => DelegationHandle::new(hub.clone()),
                None => DelegationHandle::with_wait_budgets(
                    hub.clone(),
                    stall_deadline,
                    run_wait_timeout,
                    settlement_tail_timeout,
                ),
            }),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new(format!("w6d-{label}-parent"));
    let parent_run = RunId::new(format!("w6d-{label}-parent-run"));
    let accepted = accept_parent(&hub, &parent_session, &parent_run, label).await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit permission parent");
    wait_for_state(&store, &parent_session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: WaitReason::LocalChild
            }
        )
    })
    .await;
    let child = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run)
        .await
        .expect("permission delegation")
        .pop()
        .expect("permission child");
    wait_for_state(&store, &child.child_session_id, |state| {
        matches!(state, RunState::InputRequired { .. })
    })
    .await;
    let events = store
        .read(&child.child_session_id, 0, 1024)
        .await
        .expect("permission child events");
    let permission_menu = events
        .iter()
        .find_map(|envelope| {
            let payload = envelope.payload.decode_event().ok()?;
            match payload {
                EventPayload::MenuOpened(menu)
                    if matches!(menu.kind, haider_protocol::menu::MenuKind::Question) =>
                {
                    Some((menu, envelope.seq))
                }
                _ => None,
            }
        })
        .expect("permission menu and opening sequence");
    ParkedChildHarness {
        _root: root,
        store,
        hub,
        manager,
        provider,
        parent_session,
        child,
        menu: permission_menu.0,
        request_seq: permission_menu.1,
    }
}

#[cfg(unix)]
async fn wait_for_parent_delegated_menu(
    store: &SqliteStoreHandle,
    parent_session: &SessionId,
    agent: &AgentId,
) -> (Menu, u64, u64) {
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let events = store
                .read(parent_session, 0, 1024)
                .await
                .expect("parent delegated menu journal");
            if let Some(opening) = events.iter().find_map(|envelope| {
                let EventPayload::MenuOpened(menu) =
                    envelope.payload.decode_event().ok()?
                else {
                    return None;
                };
                (menu.origin == crate::delegation::DELEGATED_MENU_ORIGIN
                    && matches!(&menu.scope, MenuScope::Subagent { agent: observed } if observed == agent)
                    && envelope.agent_id.as_ref() == Some(agent))
                .then_some((menu, envelope.seq, envelope.worker_generation))
            }) {
                return opening;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("delegated question is surfaced in the parent journal")
}

#[cfg(unix)]
struct UdsControlClient {
    stream: UnixStream,
    decoder: uds_codec::Decoder,
    pending: VecDeque<WireFrame>,
    drain_sender: watch::Sender<Option<DrainNotice>>,
    serve_task: tokio::task::JoinHandle<()>,
    writer_owner: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl UdsControlClient {
    async fn connect(hub: SessionHub) -> Self {
        let (server, stream) = UnixStream::pair().expect("live UDS pair");
        let (writers, mut writer_tasks) = mpsc::unbounded_channel();
        let writer_owner = tokio::spawn(async move {
            while let Some(task) = writer_tasks.recv().await {
                let _ = task.await;
            }
        });
        let context = ConnectionContext {
            profile_id: "w6d-test-profile".into(),
            instance_id: "w6d-test-instance".into(),
            daemon_generation: hub.worker_generation(),
            frame_limit: haider_rpc::DEFAULT_FRAME_LIMIT,
            outbound_queue_capacity: 64,
            outbound_queued_bytes: 4 * 1024 * 1024,
            max_connections: 4,
            handshake_timeout: Duration::from_secs(5),
            writers,
            owner_uid: rustix::process::geteuid().as_raw(),
            hub,
            shutdown: crate::lifecycle::ShutdownHandle::channel().0,
            endpoint_path: PathBuf::from("/tmp/w6d-child-control.sock"),
            pid_file_path: PathBuf::from("/tmp/haiderd.pid"),
            idle_ttl_ms: None,
            warm: false,
            readiness: crate::lifecycle::ready_for_tests(),
        };
        let (drain_sender, drain) = watch::channel(Option::<DrainNotice>::None);
        let serve_task = tokio::spawn(async move {
            let _ = serve(server, context, drain).await;
        });
        let mut client = Self {
            stream,
            decoder: uds_codec::Decoder::new(haider_rpc::DEFAULT_FRAME_LIMIT),
            pending: VecDeque::new(),
            drain_sender,
            serve_task,
            writer_owner,
        };
        client
            .send(WireFrame::Hello(Hello {
                protocol_min: WIRE_PROTOCOL_VERSION,
                protocol_max: WIRE_PROTOCOL_VERSION,
                client_name: "w6d-child-control".into(),
                client_version: "test".into(),
                client_instance_id: "w6d-child-control-1".into(),
                client_kind: ClientKind::Cli,
                capabilities_requested: CapabilitySet::from([
                    Capability::View,
                    Capability::Control,
                ]),
                features_requested: Default::default(),
                max_receive_frame: u32::try_from(haider_rpc::DEFAULT_FRAME_LIMIT)
                    .expect("test frame limit fits u32"),
                encodings: Vec::new(),
            }))
            .await;
        loop {
            if matches!(client.next().await, WireFrame::Welcome(_)) {
                break;
            }
        }
        client
    }

    async fn send(&mut self, frame: WireFrame) {
        let bytes =
            uds_codec::encode(&frame, haider_rpc::DEFAULT_FRAME_LIMIT).expect("UDS frame encodes");
        self.stream
            .write_all(&bytes)
            .await
            .expect("UDS frame writes");
    }

    async fn next(&mut self) -> WireFrame {
        if let Some(frame) = self.pending.pop_front() {
            return frame;
        }
        let mut buffer = [0_u8; 8192];
        loop {
            let read = self
                .stream
                .read(&mut buffer)
                .await
                .expect("UDS frame reads");
            assert_ne!(read, 0, "UDS server closed before the expected frame");
            let batch = self.decoder.push(&buffer[..read]);
            assert!(
                batch.error.is_none(),
                "UDS decoder error: {:?}",
                batch.error
            );
            self.pending.extend(batch.frames);
            if let Some(frame) = self.pending.pop_front() {
                return frame;
            }
        }
    }

    async fn attach_control(&mut self, session_id: SessionId) -> Vec<RawEnvelope> {
        let request_id = RequestId::new("w6d-child-attach");
        self.send(WireFrame::Request {
            request_id: request_id.clone(),
            body: RequestBody::SessionAttach {
                session_id,
                after_seq: 0,
                mode: AttachMode::Control,
                sealed_replay: false,
            },
        })
        .await;
        let attachment_id = loop {
            match self.next().await {
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::SessionAttach { attachment_id, .. },
                } if observed == request_id => break attachment_id,
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::Error { code, message, .. },
                } if observed == request_id => panic!("child attach failed: {code}: {message}"),
                _ => {}
            }
        };
        let mut replayed = Vec::new();
        loop {
            match self.next().await {
                WireFrame::Event {
                    attachment_id: observed,
                    envelope,
                    ..
                } if observed == attachment_id => replayed.push(envelope),
                WireFrame::AttachCaughtUp {
                    attachment_id: observed,
                    ..
                } if observed == attachment_id => return replayed,
                _ => {}
            }
        }
    }

    async fn cancel_turn(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        worker_generation: u64,
    ) -> haider_rpc::CancelStatus {
        let request_id = RequestId::new("detached-parent-cancel");
        self.send(WireFrame::Request {
            request_id: request_id.clone(),
            body: RequestBody::TurnCancel {
                command_id: CommandId::new("detached-parent-cancel-command"),
                session_id,
                worker_generation,
                run_id,
            },
        })
        .await;
        loop {
            match self.next().await {
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::TurnCancel { status, .. },
                } if observed == request_id => return status,
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::Error { code, message, .. },
                } if observed == request_id => panic!("parent cancel failed: {code}: {message}"),
                _ => {}
            }
        }
    }

    async fn answer_question(
        &mut self,
        session_id: SessionId,
        menu_id: MenuId,
        request_seq: u64,
        worker_generation: u64,
    ) {
        let request_id = RequestId::new("w6d-child-answer");
        self.send(WireFrame::MenuAnswer {
            request_id: Some(request_id.clone()),
            command_id: CommandId::new("w6d-child-answer-command"),
            session_id,
            menu_id,
            request_seq,
            worker_generation,
            // A zero-option Question menu: empty key, index 0, the typed
            // text rides `input` (the store's option-less validation arm).
            option_key: "".into(),
            option_index: 0,
            input: Some(haider_rpc::MenuInput::Text {
                text: "w6d-answer".into(),
            }),
        })
        .await;
        loop {
            match self.next().await {
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::MenuAnswer { .. },
                } if observed == request_id => return,
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::Error { code, message, .. },
                } if observed == request_id => {
                    panic!("child menu answer failed: {code}: {message}")
                }
                _ => {}
            }
        }
    }

    async fn cancel_agent(
        &mut self,
        session_id: SessionId,
        agent: AgentId,
        worker_generation: u64,
    ) -> CancelStatus {
        let request_id = RequestId::new("usage-park-child-cancel");
        self.send(WireFrame::Request {
            request_id: request_id.clone(),
            body: RequestBody::AgentCancel {
                command_id: CommandId::new("usage-park-child-cancel-command"),
                session_id,
                worker_generation,
                agent,
            },
        })
        .await;
        loop {
            match self.next().await {
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::AgentCancel { status, .. },
                } if observed == request_id => return status,
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::Error { code, message, .. },
                } if observed == request_id => {
                    panic!("usage-park child cancel failed: {code}: {message}")
                }
                _ => {}
            }
        }
    }

    async fn message_agent(
        &mut self,
        command_id: &str,
        session_id: SessionId,
        worker_generation: u64,
        agent: AgentId,
        text: String,
    ) -> Result<AgentMessageReceipt, (String, String)> {
        let request_id = RequestId::new(format!("agent-message-{command_id}"));
        self.send(WireFrame::Request {
            request_id: request_id.clone(),
            body: RequestBody::AgentMessage {
                command_id: CommandId::new(command_id),
                session_id,
                worker_generation,
                agent,
                text,
            },
        })
        .await;
        loop {
            match self.next().await {
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::AgentMessage { receipt },
                } if observed == request_id => return Ok(receipt),
                WireFrame::Response {
                    request_id: observed,
                    body: ResponseBody::Error { code, message, .. },
                } if observed == request_id => return Err((code, message)),
                _ => {}
            }
        }
    }

    async fn close(self) {
        let Self {
            mut stream,
            drain_sender,
            serve_task,
            writer_owner,
            ..
        } = self;
        drop(drain_sender);
        let _ = stream.shutdown().await;
        drop(stream);
        timeout(haider_platform::TEST_WAIT_TIMEOUT, serve_task)
            .await
            .expect("UDS serve task stops")
            .expect("UDS serve task joins");
        timeout(haider_platform::TEST_WAIT_TIMEOUT, writer_owner)
            .await
            .expect("UDS writer owner stops")
            .expect("UDS writer owner joins");
    }
}

#[cfg(unix)]
async fn wait_for_chip(
    store: &SqliteStoreHandle,
    session_id: &SessionId,
    agent: &haider_protocol::ids::AgentId,
    expected: ChipState,
) {
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let payloads = typed_payloads(
                &store
                    .read(session_id, 0, 1024)
                    .await
                    .expect("read parent chips"),
            );
            if payloads.iter().any(|payload| {
                matches!(
                    payload,
                    EventPayload::AgentChipState { agent: observed, chip }
                        if observed == agent && *chip == expected
                )
            }) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected parent chip state");
}

/// MUTATION CHECK: drop the child's run-state mirror or map permission parks
/// to Thinking. Expected RUNTIME failure: the parent journal never carries
/// the exact PermissionRequired chip for the delegated agent.
#[tokio::test]
#[cfg(unix)]
async fn child_permission_park_is_visible_in_the_parent_chip_journal() {
    let harness = start_parked_child(
        "permission-chip",
        ParkedChildMode::Complete,
        Duration::from_secs(30),
    )
    .await;
    wait_for_chip(
        &harness.store,
        &harness.parent_session,
        &harness.child.agent_id,
        ChipState::InputRequired,
    )
    .await;

    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

/// MUTATION CHECK: let the stall clock ignore a PermissionRequired park or
/// leave supervision disabled after the park resolves. Expected RUNTIME
/// failure: the child is nudged/cancelled before approval, or it never receives
/// exactly one nudge and cancellation after unpark.
#[tokio::test]
#[cfg(unix)]
async fn permission_park_pauses_stall_supervision_and_unpark_rearms_it() {
    // Freeze the stall clock throughout child startup. No amount of executor
    // delay can consume a stall interval before the durable human-input park.
    let stall_clock = Arc::new(StallDeadlineTestClock::default());
    let harness = start_parked_child_with_wait_budgets(
        "permission-stall",
        ParkedChildMode::StallAfterApproval,
        Duration::from_millis(300),
        Duration::from_secs(241),
        Duration::from_secs(1),
        None,
        Some(Arc::clone(&stall_clock)),
    )
    .await;
    stall_clock.set_now_ms(u64::MAX);
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while stall_clock.parked_checks_at(u64::MAX) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("collector observes the park after the stall clock expires");
    let parked_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("parked child events"),
    );
    assert!(!parked_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::UserMessage { text, .. } if text == "report your status or conclude"
    )));
    assert!(
        !parked_payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
    );

    let mut control = UdsControlClient::connect(harness.hub.clone()).await;
    let _ = control
        .attach_control(harness.child.child_session_id.clone())
        .await;
    control
        .answer_question(
            harness.child.child_session_id.clone(),
            harness.menu.id.clone(),
            harness.request_seq,
            harness.store.worker_generation(),
        )
        .await;
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Cancelled
    })
    .await;
    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Done
    })
    .await;
    let resumed_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("resumed child events"),
    );
    assert_eq!(
        resumed_payloads
            .iter()
            .filter(|payload| matches!(
                payload,
                EventPayload::UserMessage { text, .. }
                    if text == "report your status or conclude"
            ))
            .count(),
        1
    );

    control.close().await;
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

/// MUTATION CHECK: attach to the child instead of surfacing its typed menu in
/// the parent, omit the durable answer forward, or wake the parent's harness.
/// Expected RUNTIME failure: the proxy menu is absent, the child's Hook answer
/// is absent, or either run fails to reach Done.
#[tokio::test]
#[cfg(unix)]
async fn parent_user_answers_delegated_question_over_uds_and_child_continues() {
    let harness = start_parked_child(
        "permission-uds",
        ParkedChildMode::Complete,
        Duration::from_secs(30),
    )
    .await;
    let (parent_menu, _, _) = wait_for_parent_delegated_menu(
        &harness.store,
        &harness.parent_session,
        &harness.child.agent_id,
    )
    .await;
    let terminal_mirror = DelegationHandle::with_settlement_tail_timeout(
        harness.hub.clone(),
        Duration::from_millis(75),
    );
    // The 75ms mirror deadline is policy input. The outer watchdog only
    // detects a stuck fixture; the returned timeout outcome is the assertion.
    let first_wait_timeout = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        terminal_mirror.terminal_mirror_timeout_for_test(&harness.child, Duration::from_millis(75)),
    )
    .await
    .expect("terminal mirror returns its timeout outcome")
    .expect("terminal mirror reads child journal")
    .expect("an InputRequired child is not terminal completion evidence");
    assert_eq!(
        first_wait_timeout.operation(),
        "delegated child terminal mirror"
    );
    assert!(
        first_wait_timeout.limit() <= Duration::from_millis(75),
        "the production wait must use the requested mirror budget: {first_wait_timeout}"
    );
    let mut control = UdsControlClient::connect(harness.hub.clone()).await;
    let replayed = control.attach_control(harness.parent_session.clone()).await;
    let (parent_menu, parent_request_seq, parent_generation) = replayed
        .into_iter()
        .find_map(|envelope| {
            let EventPayload::MenuOpened(menu) = envelope.payload.decode_event().ok()? else {
                return None;
            };
            (menu.id == parent_menu.id
                && menu.origin == crate::delegation::DELEGATED_MENU_ORIGIN
                && matches!(&menu.scope, MenuScope::Subagent { agent }
                    if agent == &harness.child.agent_id))
            .then_some((menu, envelope.seq, envelope.worker_generation))
        })
        .expect("parent user receives the typed delegated menu over UDS replay");
    control
        .answer_question(
            harness.parent_session.clone(),
            parent_menu.id,
            parent_request_seq,
            parent_generation,
        )
        .await;
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Done
    })
    .await;
    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Done
    })
    .await;
    let parent_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.parent_session, 0, 1024)
            .await
            .expect("parent collected events"),
    );
    assert!(parent_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::AgentReport(report)
            if report.agent == harness.child.agent_id
                && report.summary == "child continued after permission"
    )));
    let child_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("child answered menu events"),
    );
    assert!(child_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::MenuAnswered(answer)
            if answer.menu == harness.menu.id && answer.via == AnswerVia::Hook
    )));

    control.close().await;
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

/// MUTATION CHECK: make parent→child answer forwarding volatile, or reset the
/// delegated wait deadline at recovery. Expected RUNTIME failure: the durable
/// parent answer is present after restart but the child remains InputRequired.
#[tokio::test]
#[cfg(unix)]
async fn durable_parent_answer_replays_into_child_after_coordinator_restart() {
    use crate::turn_recovery::{RecoveredWork, recover_interrupted_turns};

    let harness = start_parked_child(
        "answer-restart",
        ParkedChildMode::Complete,
        Duration::from_secs(30),
    )
    .await;
    let (parent_menu, request_seq, opening_generation) = wait_for_parent_delegated_menu(
        &harness.store,
        &harness.parent_session,
        &harness.child.agent_id,
    )
    .await;
    let ParkedChildHarness {
        _root: root,
        store: first_store,
        hub: first_hub,
        manager: first_manager,
        provider,
        parent_session,
        child,
        ..
    } = harness;

    first_manager.crash().await;
    let mut control = UdsControlClient::connect(first_hub.clone()).await;
    let _ = control.attach_control(parent_session.clone()).await;
    control
        .answer_question(
            parent_session.clone(),
            parent_menu.id,
            request_seq,
            opening_generation,
        )
        .await;
    control.close().await;
    let before_restart = typed_payloads(
        &first_store
            .read(&parent_session, 0, 1024)
            .await
            .expect("durable parent answer before restart"),
    );
    assert!(before_restart.iter().any(|payload| matches!(
        payload,
        EventPayload::MenuAnswered(answer) if answer.via == AnswerVia::Rpc
    )));

    first_hub.shutdown().await.expect("first hub shutdown");
    drop(first_hub);
    first_store.close().await.expect("first store close");

    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("restarted store");
    let recovered = recover_interrupted_turns(&store, &DeviceId::new("answer-restart-device"))
        .await
        .expect("recover durable child and parent waits");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("restarted hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::new(hub.clone())),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install restarted manager");
    let mut recovered_parent = false;
    let mut recovered_child = false;
    for work in recovered {
        match work {
            RecoveredWork::ChildWait(recovered) => {
                recovered_parent = true;
                assert_eq!(recovered.provider_request_ordinal, 1);
                manager_handle
                    .recover_child_wait(
                        recovered.accepted,
                        recovered.checkpoint,
                        recovered.provider_request_ordinal,
                    )
                    .await
                    .expect("recover parent child wait");
            }
            RecoveredWork::Checkpoint(recovered) => {
                if recovered.accepted.session_id == child.child_session_id {
                    recovered_child = true;
                }
                manager_handle
                    .recover_checkpoint(
                        recovered.accepted,
                        recovered.checkpoint,
                        recovered.committed_answer,
                        recovered.provider_request_ordinal,
                    )
                    .await
                    .expect("recover child input checkpoint");
            }
            RecoveredWork::Queued(recovered) => manager_handle
                .recover_queued(recovered.accepted, recovered.provider_request_ordinal)
                .await
                .expect("recover queued work"),
            RecoveredWork::Retry(recovered) => manager_handle
                .recover_retry(recovered.accepted, recovered.provider_request_ordinal)
                .await
                .expect("recover retry work"),
            RecoveredWork::PartialStream(recovered) => manager_handle
                .recover_partial_stream(
                    recovered.accepted,
                    recovered.checkpoint,
                    recovered.committed_answer,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover partial stream"),
            RecoveredWork::RouteWait(recovered) => manager_handle
                .recover_route_wait(
                    recovered.accepted,
                    recovered.checkpoint,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover route wait"),
            RecoveredWork::AdmissionRetry(recovered) => manager_handle
                .recover_admission_retry(
                    recovered.accepted,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover admission retry"),
            RecoveredWork::WorkflowContinuation(recovered) => manager_handle
                .recover_workflow_continuation(
                    recovered.accepted,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover workflow continuation"),
            RecoveredWork::DelegationMirror(recovered) => DelegationHandle::new(hub.clone())
                .recover_terminal_mirror_handoff(recovered.record, recovered.handoff)
                .await
                .expect("recover delegation mirror"),
            RecoveredWork::LimitWait(_) => panic!("unexpected usage-reset recovery"),
            RecoveredWork::DetachedChildren(recovered) => DelegationHandle::new(hub.clone())
                .rearm_detached_deliveries(&recovered.agents)
                .await
                .expect("re-arm detached deliveries"),
        }
    }
    assert!(recovered_parent && recovered_child);
    wait_for_state(&store, &child.child_session_id, |state| {
        *state == RunState::Done
    })
    .await;
    wait_for_state(&store, &parent_session, |state| *state == RunState::Done).await;
    let child_payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("recovered child answer"),
    );
    assert!(child_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::MenuAnswered(answer) if answer.via == AnswerVia::Hook
    )));

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: remove the pending handoff fact, discard it when the child
/// becomes terminal, or derive a fresh deadline during recovery. Expected
/// runtime failure: the second restart has no `DelegationMirror`, or its
/// deadline differs from the originally committed coordinate.
#[tokio::test]
#[cfg(unix)]
async fn cancellation_mirror_handoff_survives_crash_until_durable_completion() {
    assert_cancellation_mirror_handoff_recovery(Duration::from_secs(2)).await;
}

/// An expired legacy handoff is reconciled before startup admits live collectors.
#[tokio::test]
#[cfg(unix)]
async fn expired_cancellation_mirror_handoff_survives_restart() {
    assert_cancellation_mirror_handoff_recovery(Duration::ZERO).await;
}

#[cfg(unix)]
async fn assert_cancellation_mirror_handoff_recovery(budget: Duration) {
    use crate::delegation::DelegationMirrorHandoffPhase;
    use crate::turn_recovery::{RecoveredWork, recover_interrupted_turns};

    let harness = start_parked_child(
        "cancel-mirror-restart",
        ParkedChildMode::Complete,
        Duration::from_secs(30),
    )
    .await;
    let ParkedChildHarness {
        _root: root,
        store: first_store,
        hub: first_hub,
        manager: first_manager,
        provider,
        parent_session,
        child,
        ..
    } = harness;
    first_manager.crash().await;

    let handoff = DelegationHandle::new(first_hub.clone())
        .begin_terminal_mirror_handoff_for_test(&child, budget)
        .await
        .expect("journal pending terminal-mirror handoff");
    let mut parent_cancelling = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("cancel-mirror-restart-parent-cancelling"),
        seq: 0,
        session_id: parent_session.clone(),
        branch_id: child.parent_branch_id.clone(),
        run_id: Some(child.parent_run_id.clone()),
        agent_id: child.parent_agent_id.clone(),
        device_id: DeviceId::new("cancel-mirror-restart-device"),
        authority_epoch: 0,
        worker_generation: first_hub.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Cancelling))
            .expect("parent cancelling payload")
            .into(),
    }];
    first_hub
        .append(&mut parent_cancelling)
        .await
        .expect("journal parent cancellation before crash");
    first_hub.shutdown().await.expect("first hub shutdown");
    drop(first_hub);
    first_store.close().await.expect("first store close");

    // First restart terminalizes the child from the pending cancellation fact,
    // then crashes before executing the returned mirror obligation.
    let first_recovered_store = SqliteStoreHandle::open(root.path())
        .await
        .expect("first recovered store");
    let first_recovered = recover_interrupted_turns(
        &first_recovered_store,
        &DeviceId::new("cancel-mirror-first-recovery"),
    )
    .await
    .expect("first cancellation recovery");
    assert!(first_recovered.iter().any(|work| matches!(
        work,
        RecoveredWork::DelegationMirror(recovered)
            if recovered.handoff.handoff_id == handoff.handoff_id
                && recovered.handoff.deadline_at_ms == handoff.deadline_at_ms
    )));
    let first_child_payloads = typed_payloads(
        &first_recovered_store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("first recovered child journal"),
    );
    let cancelled = first_child_payloads
        .iter()
        .position(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
        .expect("recovery commits child cancellation");
    let idle = first_child_payloads
        .iter()
        .position(|payload| {
            matches!(
                payload,
                EventPayload::SessionState(haider_protocol::state::SessionState::Idle { .. })
            )
        })
        .expect("recovery commits the child idle fence");
    assert!(idle > cancelled, "child idle follows cancellation");
    drop(first_recovered);
    first_recovered_store
        .close()
        .await
        .expect("crash-window store close");

    tokio::time::sleep(Duration::from_millis(100)).await;
    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("second recovered store");
    let mut recovered =
        recover_interrupted_turns(&store, &DeviceId::new("cancel-mirror-second-recovery"))
            .await
            .expect("second cancellation recovery");
    let mirror_index = recovered
        .iter()
        .position(|work| {
            matches!(
                work,
                RecoveredWork::DelegationMirror(recovered)
                    if recovered.handoff.handoff_id == handoff.handoff_id
                        && recovered.handoff.deadline_at_ms == handoff.deadline_at_ms
            )
        })
        .expect("pending mirror survives a second process crash");
    let RecoveredWork::DelegationMirror(recovered_mirror) = recovered.remove(mirror_index) else {
        unreachable!("position selected the delegation mirror");
    };
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("second hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory { provider }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install recovery manager");
    timeout(
        // The persisted deadline includes the first restart and crash window.
        // This is only the outer scheduling watchdog; the recovered handoff
        // must retain the original deadline, including an already expired one.
        Duration::from_millis(2_500),
        DelegationHandle::new(hub.clone())
            .recover_terminal_mirror_handoff(recovered_mirror.record, recovered_mirror.handoff),
    )
    .await
    .expect("recovered mirror completes inside the original bound")
    .expect("recovered mirror reconciliation");

    let child_events = store
        .read(&child.child_session_id, 0, 1024)
        .await
        .expect("completed handoff journal");
    assert!(child_events.iter().any(|event| {
        let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
            event.payload.decode_event()
        else {
            return false;
        };
        crate::delegation::DelegationMirrorHandoff::from_item(&item).is_some_and(|observed| {
            observed.handoff_id == handoff.handoff_id
                && observed.deadline_at_ms == handoff.deadline_at_ms
                && observed.phase == DelegationMirrorHandoffPhase::Completed
        })
    }));
    manager.shutdown().await.expect("recovery manager shutdown");
    hub.shutdown().await.expect("second hub shutdown");
    store.close().await.expect("second store close");

    let final_store = SqliteStoreHandle::open(root.path())
        .await
        .expect("final recovered store");
    let final_work =
        recover_interrupted_turns(&final_store, &DeviceId::new("cancel-mirror-final-recovery"))
            .await
            .expect("final cancellation recovery");
    assert!(
        final_work
            .iter()
            .all(|work| !matches!(work, RecoveredWork::DelegationMirror(_))),
        "the durable completion fact retires the restart obligation"
    );
    final_store.close().await.expect("final store close");
}

/// A bounded observation returns a handle while the child remains answerable.
#[tokio::test(start_paused = true)]
#[cfg(unix)]
async fn unanswered_delegated_question_returns_child_still_running() {
    // Keep fixture policy time fixed while real store work settles.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let wait_clock = Arc::new(StallDeadlineTestClock::for_paused_wait_deadline());
    let harness = start_parked_child_with_wait_budgets(
        "unanswered-bound",
        ParkedChildMode::ParentWaitTimeout,
        Duration::from_secs(1),
        Duration::from_millis(2_250),
        Duration::from_millis(250),
        Some(2_250),
        Some(wait_clock),
    )
    .await;
    let _ = wait_for_parent_delegated_menu(
        &harness.store,
        &harness.parent_session,
        &harness.child.agent_id,
    )
    .await;

    tokio::time::advance(Duration::from_millis(2_250)).await;
    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Done
    })
    .await;
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        matches!(state, RunState::InputRequired { .. })
    })
    .await;
    let parent_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.parent_session, 0, 1024)
            .await
            .expect("timed-out parent journal"),
    );
    assert!(parent_payloads.iter().any(|payload| matches!(payload,
        EventPayload::ToolResult { result, .. }
            if result.preview.contains("child_still_running")
                && result.preview.contains(harness.child.agent_id.as_str())
                && matches!(&result.data,
                    Some(haider_protocol::tool::ToolResultData::ChildStillRunning { agent, collect, .. })
                        if agent == &harness.child.agent_id && collect.contains("haider agent wait"))
    )));
    assert!(
        !parent_payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunFailed { .. }))
    );
    tokio::time::advance(Duration::from_millis(100)).await;
    let child_payloads = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("detached child journal"),
    );
    assert!(
        !child_payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
    );

    // Completing the parent did not cancel its detached child. Owner
    // decision 2026-09-25: turn.cancel of that completed run is a main-only
    // stop and leaves the child running (this assertion previously required
    // the opposite cascade); the explicit stop-all walk reaches it.
    let mut control = UdsControlClient::connect(harness.hub.clone()).await;
    control.attach_control(harness.parent_session.clone()).await;
    let status = control
        .cancel_turn(
            harness.parent_session.clone(),
            harness.child.parent_run_id.clone(),
            harness.hub.worker_generation(),
        )
        .await;
    assert_eq!(status, haider_rpc::CancelStatus::AlreadyTerminal);
    tokio::time::advance(Duration::from_millis(250)).await;
    assert!(
        !typed_payloads(
            &harness
                .store
                .read(&harness.child.child_session_id, 0, 1024)
                .await
                .expect("detached child journal"),
        )
        .iter()
        .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled))),
        "a main-only stop must not cancel the detached child"
    );
    clock_guard.abort();
    let _ = clock_guard.await;
    let stopped = crate::delegation::DelegationHandle::new(harness.hub.clone())
        .stop_subagent_tree(
            crate::delegation::SubagentTreeRoot::Run {
                session_id: harness.parent_session.clone(),
                run_id: harness.child.parent_run_id.clone(),
            },
            "test-stop-all",
        )
        .await
        .expect("stop-all walk");
    assert_eq!(stopped.cancelled_runs, 1);
    wait_for_state(&harness.store, &harness.child.child_session_id, |state| {
        *state == RunState::Cancelled
    })
    .await;
    control.close().await;

    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[tokio::test]
#[cfg(unix)]
async fn cancelling_parent_after_wait_ms_detach_leaves_child_running() {
    // Owner decision 2026-09-25 (973-LANES.md "subagent stop semantics"):
    // turn.cancel (TUI Esc) stops ONLY the main thread. This test previously
    // asserted the opposite cascade (`..._cancels_child`); it now pins that
    // the wait_ms-detached child keeps running and that the stop journals
    // the durable still-running marker with the child's result owed.
    let harness = start_parked_child_with_wait_budgets(
        "detached-cancel",
        ParkedChildMode::ParentWaitTimeoutHang,
        Duration::from_secs(1),
        Duration::from_millis(2_250),
        Duration::from_millis(250),
        Some(2_250),
        None,
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let payloads = typed_payloads(
                &harness
                    .store
                    .read(&harness.parent_session, 0, 1024)
                    .await
                    .expect("parent journal"),
            );
            if payloads.iter().any(|payload| matches!(payload,
                EventPayload::ToolResult { result, .. }
                    if matches!(&result.data, Some(haider_protocol::tool::ToolResultData::ChildStillRunning { .. }))
            )) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("detached handle returned to parent");
    let mut control = UdsControlClient::connect(harness.hub.clone()).await;
    control.attach_control(harness.parent_session.clone()).await;
    let status = control
        .cancel_turn(
            harness.parent_session.clone(),
            harness.child.parent_run_id.clone(),
            harness.hub.worker_generation(),
        )
        .await;
    assert_eq!(status, haider_rpc::CancelStatus::Accepted);
    wait_for_state_within(
        &harness.store,
        &harness.parent_session,
        Duration::from_secs(30),
        |state| *state == RunState::Cancelled,
    )
    .await;
    let marker = timeout(Duration::from_secs(30), async {
        loop {
            let marker = typed_payloads(
                &harness
                    .store
                    .read(&harness.parent_session, 0, 1024)
                    .await
                    .expect("parent journal"),
            )
            .into_iter()
            .find_map(|payload| match payload {
                EventPayload::Item(ItemEvent::Completed { item, .. }) => {
                    haider_protocol::subagent_stop::SubagentsStillRunningV1::from_extension_item(
                        &item,
                    )
                }
                _ => None,
            });
            if let Some(marker) = marker {
                break marker;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("still-running marker journalled by the main-only stop");
    assert_eq!(marker.still_running, 1);
    assert_eq!(marker.agents.len(), 1);
    assert_eq!(marker.agents[0].agent, harness.child.agent_id);
    assert!(marker.agents[0].result_pending);
    tokio::time::sleep(Duration::from_millis(750)).await;
    let child_live = harness
        .store
        .read(&harness.child.child_session_id, 0, 1024)
        .await
        .expect("child journal")
        .iter()
        .rev()
        .find_map(|envelope| match envelope.payload.decode_event() {
            Ok(EventPayload::RunState(state)) => Some(state),
            _ => None,
        })
        .is_some_and(|state| !state.is_terminal() && state != RunState::Cancelling);
    assert!(
        child_live,
        "the detached child must keep running after a main-only stop"
    );
    control.close().await;
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

// Owner decision 2026-09-25: the parent-cleanup cancellation path
// (`cancel_ticket` / "cleanup_fallback" handoff) was removed — a stopped
// parent detaches its children instead of cancelling them — so the former
// `expired_cancellation_handoff_reaps_live_child_without_restart` pin has no
// production path left. Legacy recovery is covered with both live and expired
// deadlines by `assert_cancellation_mirror_handoff_recovery`.

#[tokio::test]
#[cfg(unix)]
async fn stalled_child_is_nudged_once_cancelled_and_settles_the_parent_report() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "stall-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"stall","prompt":"wait forever"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Hang,
        FakeStep::ExpectToolResult {
            call_id: "stall-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent resumed after stall".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let delegation = DelegationHandle::with_stall_deadline(hub.clone(), Duration::from_millis(35));
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(delegation),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("w6c-stall-parent");
    let parent_run = RunId::new("w6c-stall-parent-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "w6c-stall").await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&store, &parent_session, |state| *state == RunState::Done).await;

    let delegations = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run)
        .await
        .expect("delegations");
    assert_eq!(delegations.len(), 1);
    let child = &delegations[0];
    let child_events = store
        .read(&child.child_session_id, 0, 1024)
        .await
        .expect("child events");
    let child_payloads = typed_payloads(&child_events);
    assert_eq!(
        child_payloads
            .iter()
            .filter(|payload| matches!(
                payload,
                EventPayload::UserMessage { text, .. }
                    if text == "report your status or conclude"
            ))
            .count(),
        1,
        "stall policy permits exactly one durable nudge"
    );
    assert!(
        child_payloads
            .iter()
            .any(|payload| { matches!(payload, EventPayload::RunState(RunState::Cancelled)) })
    );
    let parent_payloads = typed_payloads(
        &store
            .read(&parent_session, 0, 1024)
            .await
            .expect("parent events"),
    );
    assert!(parent_payloads.iter().any(|payload| {
        matches!(
            payload,
            EventPayload::AgentReport(report)
                if report.summary.contains("stalled after one nudge")
        )
    }));

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
#[cfg(unix)]
async fn default_stall_nudge_is_once_and_never_cancels_child() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "nudge-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"stall","prompt":"stay active"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Hang,
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory { provider }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_nudge_deadline(
                hub.clone(),
                Duration::from_millis(35),
            )),
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    let parent = SessionId::new("nudge-only-parent");
    let run = RunId::new("nudge-only-run");
    manager
        .handle()
        .submit(accept_parent(&hub, &parent, &run, "nudge-only").await)
        .await
        .expect("submit parent");
    let child = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(child) = hub
                .delegations_for_parent_run(parent.clone(), run.clone())
                .await
                .expect("delegations")
                .pop()
            {
                let payloads = typed_payloads(
                    &store
                        .read(&child.child_session_id, 0, 1024)
                        .await
                        .expect("child journal"),
                );
                if payloads.iter().any(|payload| matches!(payload,
                    EventPayload::UserMessage { text, .. } if text == "report your status or conclude"
                )) {
                    break child;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("production nudge");
    tokio::time::sleep(Duration::from_millis(120)).await;
    let payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child journal"),
    );
    assert_eq!(
        payloads
            .iter()
            .filter(|payload| matches!(payload,
                EventPayload::UserMessage { text, .. } if text == "report your status or conclude"
            ))
            .count(),
        1
    );
    assert!(
        !payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
    );
    let request_json =
        serde_json::json!({"session_id":parent,"run_id":run,"reason":"test-cleanup"}).to_string();
    hub.cancel_internal_turn(TurnCancelCommand {
        command_id: "nudge-only-cleanup".into(),
        request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
        request_json,
        session_id: parent,
        worker_generation: hub.worker_generation(),
        run_id: run,
        cancelling_event_id: EventId::new("nudge-only-cancelling"),
        device_id: DeviceId::new("nudge-only-device"),
    })
    .await
    .expect("cancel parent");
    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: base the deadline on spawn time instead of the newest
/// committed progress. Expected runtime failure: a nudge UserMessage appears
/// while the slow child is still emitting reasoning deltas.
#[tokio::test]
#[cfg(unix)]
async fn committed_child_progress_resets_the_stall_deadline() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let mut script = vec![
        FakeStep::EmitToolCall {
            call_id: "slow-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"slow","prompt":"make steady progress"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
    ];
    for index in 0..7 {
        script.push(FakeStep::Delay { ms: 100 });
        script.push(FakeStep::EmitReasoning {
            text: format!("heartbeat-{index}"),
        });
    }
    script.extend([
        FakeStep::EmitText {
            text: "slow child report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "slow-spawn".into(),
        },
        FakeStep::EmitText {
            text: "slow child merged".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]);
    let provider = Arc::new(FakeProvider::new(script));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_stall_deadline(
                hub.clone(),
                Duration::from_millis(500),
            )),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("w6c-progress-parent");
    let parent_run = RunId::new("w6c-progress-parent-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "w6c-progress").await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&store, &parent_session, |state| *state == RunState::Done).await;

    let child = hub
        .delegations_for_parent_run(parent_session, parent_run)
        .await
        .expect("delegations")
        .pop()
        .expect("child");
    let child_payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child events"),
    );
    assert!(!child_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::UserMessage { text, .. } if text == "report your status or conclude"
    )));

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK (review round, W6c): make the post-nudge cancel window
/// ignore committed progress (deadline from `nudge_at_ms` alone). Expected
/// runtime failure: the recovering child below — silent long enough to
/// draw the nudge, then steadily productive — is cancelled anyway, so the
/// no-Cancelled assertion (and the child's own report reaching the
/// parent) dies. A nudge is a question, not a sentence.
#[tokio::test]
#[cfg(unix)]
async fn a_child_that_recovers_after_the_nudge_is_never_cancelled() {
    const STALL_DEADLINE: Duration = Duration::from_millis(100);
    // The injected stall clock and durable progress receipts define the
    // semantic boundaries. This outer watchdog only catches a stuck fixture.
    const OBSERVATION_TIMEOUT: Duration = haider_platform::TEST_WAIT_TIMEOUT;

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let script = vec![
        FakeStep::EmitToolCall {
            call_id: "recover-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"recover","prompt":"pause then work"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitReasoning {
            text: "recovered-heartbeat-0".into(),
        },
        FakeStep::EmitText {
            text: "recovered child report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        // The nudge landed as a MID-RUN steer: the child's run continues
        // with one more provider round to answer it before terminalizing
        // (by design — a steered turn is the same logical run).
        FakeStep::EmitText {
            text: "status acknowledged — concluding".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "recover-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent merged the recovered report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ];
    let provider = Arc::new(GatedRecoveryProvider::new(script));
    let stall_clock = Arc::new(StallDeadlineTestClock::default());
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let delegation = DelegationHandle::with_stall_deadline_clock(
        hub.clone(),
        STALL_DEADLINE,
        Arc::clone(&stall_clock),
    );
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(delegation),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("w6c-recover-parent");
    let parent_run = RunId::new("w6c-recover-parent-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "w6c-recover").await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");

    timeout(OBSERVATION_TIMEOUT, provider.child_stream_opened.notified())
        .await
        .expect("child provider stream opens");

    let child = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run.clone())
        .await
        .expect("delegations")
        .pop()
        .expect("child");
    wait_for_journal_event(
        &store,
        &child.child_session_id,
        OBSERVATION_TIMEOUT,
        "child Streaming state",
        |payload| matches!(payload, EventPayload::RunState(RunState::Streaming)),
    )
    .await;
    let latest_before_nudge = store
        .read(&child.child_session_id, 0, 1024)
        .await
        .expect("child journal before nudge")
        .into_iter()
        .map(|event| event.committed_at_ms)
        .max()
        .expect("child has durable progress before nudge");
    wait_for_wall_clock_after(
        latest_before_nudge,
        OBSERVATION_TIMEOUT,
        "wall clock to pass pre-nudge progress",
    )
    .await;
    let stall_deadline_ms = u64::try_from(STALL_DEADLINE.as_millis()).expect("deadline fits u64");
    let initial_stall_boundary_ms = latest_before_nudge.saturating_add(stall_deadline_ms);
    stall_clock.set_now_ms(initial_stall_boundary_ms);

    let nudge = wait_for_journal_event(
        &store,
        &child.child_session_id,
        OBSERVATION_TIMEOUT,
        "durable stall nudge",
        |payload| {
            matches!(
                payload,
                EventPayload::UserMessage { text, .. }
                    if text == "report your status or conclude"
            )
        },
    )
    .await;
    wait_for_wall_clock_after(
        nudge.committed_at_ms,
        OBSERVATION_TIMEOUT,
        "wall clock to pass the durable nudge",
    )
    .await;

    provider.release_progress.notify_one();
    let heartbeat = wait_for_journal_event(
        &store,
        &child.child_session_id,
        OBSERVATION_TIMEOUT,
        "durable recovered heartbeat",
        |payload| {
            matches!(
                payload,
                EventPayload::Item(ItemEvent::Delta {
                    delta: ItemDelta::Reasoning { text },
                    ..
                }) if text == "recovered-heartbeat-0"
            )
        },
    )
    .await;
    assert!(
        heartbeat.committed_at_ms > nudge.committed_at_ms,
        "recovery progress must be durably newer than the nudge"
    );

    // Flush any supervision check that took its progress snapshot before the
    // heartbeat commit. At the nudge timestamp even that stale snapshot is
    // safe; after this observed check, the collector's next loop must reread
    // the journal before it can evaluate the grace boundary below.
    let safe_flush_ms = if nudge.committed_at_ms == initial_stall_boundary_ms {
        nudge.committed_at_ms.saturating_add(1)
    } else {
        nudge.committed_at_ms
    };
    stall_clock.set_now_ms(safe_flush_ms);
    timeout(OBSERVATION_TIMEOUT, async {
        while stall_clock.checks_at(safe_flush_ms) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pre-heartbeat supervision snapshot is flushed safely");

    // Arm the grace boundary only after the recovered heartbeat is durable.
    // Two observed checks prove the correct path continued polling; the
    // nudge-only mutation cancels on the first check and is observed instead.
    let grace_boundary_ms = nudge.committed_at_ms.saturating_add(stall_deadline_ms);
    stall_clock.set_now_ms(grace_boundary_ms);
    timeout(OBSERVATION_TIMEOUT, async {
        loop {
            let events = store
                .read(&child.child_session_id, 0, 1024)
                .await
                .expect("child journal during grace evaluation");
            let cancelled = events.iter().any(|event| {
                event.payload.decode_event().is_ok_and(|payload| {
                    matches!(payload, EventPayload::RunState(RunState::Cancelled))
                })
            });
            if cancelled || stall_clock.checks_at(grace_boundary_ms) >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("grace boundary is evaluated or cancellation becomes durable");
    provider.release_completion.notify_one();

    wait_for_state(&store, &parent_session, |state| *state == RunState::Done).await;

    let child_payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child events"),
    );
    assert_eq!(
        child_payloads
            .iter()
            .filter(|payload| matches!(
                payload,
                EventPayload::UserMessage { text, .. }
                    if text == "report your status or conclude"
            ))
            .count(),
        1,
        "the nudge DID fire — without it this pin proves nothing"
    );
    assert!(
        !child_payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled))),
        "post-nudge progress averts the cancel"
    );
    let parent_payloads = typed_payloads(
        &store
            .read(&parent_session, 0, 1024)
            .await
            .expect("parent events"),
    );
    assert!(
        parent_payloads.iter().any(|payload| matches!(
            payload,
            EventPayload::Item(haider_protocol::item::ItemEvent::Completed { item, .. })
                if matches!(item, haider_protocol::item::TurnItem::AgentMessage { text }
                    if text == "parent merged the recovered report")
        )),
        "the parent merges the child's OWN report, not a stall summary"
    );

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// Owner decision 2026-09-25 (973-LANES.md "subagent stop semantics"): this
/// test previously required a parent cancel to cancel the waited-on child
/// through the `cleanup_fallback` handoff. A parent stop now DETACHES the
/// child: the parent cancel completes, the child keeps running, and the
/// durable owed-delivery fact and still-running marker are journalled.
/// The explicit stop-all walk then cancels the child, whose terminal metrics
/// still mirror to the parent through the detached-delivery watcher.
///
/// MUTATION CHECK: restore the cancel cascade in `detach_outstanding_deferred`
/// or drop the watcher's terminal mirror tail. Expected runtime failure: the
/// child is Cancelled by the parent stop, or no terminal metrics mirror.
#[tokio::test]
async fn cancel_while_waiting_on_child_detaches_it_within_bound() {
    use haider_protocol::subagent_stop::{
        DetachedDeliveryPhaseV1, DetachedDeliveryV1, DetachedReasonV1,
    };

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "cancel-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"orphan","prompt":"hang"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Hang,
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("w6c-cancel-parent");
    let parent_run = RunId::new("w6c-cancel-parent-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "w6c-cancel").await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&store, &parent_session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: WaitReason::LocalChild
            }
        )
    })
    .await;
    let child = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run.clone())
        .await
        .expect("delegations")
        .pop()
        .expect("child");
    let cancel_json = serde_json::json!({
        "session_id": parent_session,
        "run_id": parent_run,
        "reason": "test-parent-cancel",
    })
    .to_string();
    timeout(
        // Observe the main-only stop without making it wait for the live
        // child; this deadline bounds the fixture's scheduling wait.
        haider_platform::TEST_WAIT_TIMEOUT,
        hub.cancel_internal_turn(TurnCancelCommand {
            command_id: "cancel-w6c-parent".into(),
            request_digest: blake3::hash(cancel_json.as_bytes()).to_hex().to_string(),
            request_json: cancel_json,
            session_id: parent_session.clone(),
            worker_generation: hub.worker_generation(),
            run_id: parent_run,
            cancelling_event_id: EventId::new("w6c-parent-cancelling"),
            device_id: DeviceId::new("w6c-test-device"),
        }),
    )
    .await
    .expect("parent cancellation completes without waiting for its child")
    .expect("cancel parent");
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let owed = store
                .read(&parent_session, 0, 1024)
                .await
                .expect("parent detached-delivery journal")
                .iter()
                .filter_map(|event| match event.payload.decode_event() {
                    Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) => {
                        DetachedDeliveryV1::from_extension_item(&item)
                    }
                    _ => None,
                })
                .any(|delivery| {
                    delivery.agent == child.agent_id
                        && delivery.phase == DetachedDeliveryPhaseV1::Owed
                        && delivery.reason == DetachedReasonV1::MainStopped
                });
            if owed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("main-only stop durably owes the detached child's result");
    wait_for_state(&store, &parent_session, |state| {
        *state == RunState::Cancelled
    })
    .await;
    let marker = timeout(Duration::from_secs(5), async {
        loop {
            let found = store
                .read(&parent_session, 0, 1024)
                .await
                .expect("parent journal")
                .iter()
                .find_map(|event| match event.payload.decode_event() {
                    Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) => {
                        haider_protocol::subagent_stop::SubagentsStillRunningV1::from_extension_item(
                            &item,
                        )
                    }
                    _ => None,
                });
            if let Some(found) = found {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("main-only stop journals the still-running marker");
    assert_eq!(marker.still_running, 1);
    assert!(
        marker
            .agents
            .iter()
            .any(|agent| agent.agent == child.agent_id && agent.result_pending)
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child journal")
            .iter()
            .any(|event| event.payload.decode_event().is_ok_and(|payload| {
                matches!(
                    payload,
                    EventPayload::RunState(RunState::Cancelling | RunState::Cancelled)
                )
            })),
        "a parent stop must not cancel the waited-on child"
    );
    let stopped = crate::delegation::DelegationHandle::new(hub.clone())
        .stop_subagent_tree(
            crate::delegation::SubagentTreeRoot::Run {
                session_id: parent_session.clone(),
                run_id: RunId::new("w6c-cancel-parent-run"),
            },
            "w6c-stop-all",
        )
        .await
        .expect("explicit stop-all");
    assert_eq!(stopped.cancelled_runs, 1);
    wait_for_state(&store, &child.child_session_id, |state| {
        *state == RunState::Cancelled
    })
    .await;
    let child_head = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let events = store
                .read(&child.child_session_id, 0, 1024)
                .await
                .expect("child terminal journal");
            let cancelled = events
                .iter()
                .filter_map(|event| {
                    event
                        .payload
                        .decode_event()
                        .is_ok_and(|payload| {
                            matches!(payload, EventPayload::RunState(RunState::Cancelled))
                        })
                        .then_some(event.seq)
                })
                .max();
            let idle = events
                .iter()
                .filter_map(|event| {
                    event
                        .payload
                        .decode_event()
                        .is_ok_and(|payload| {
                            matches!(
                                payload,
                                EventPayload::SessionState(
                                    haider_protocol::state::SessionState::Idle { .. }
                                )
                            )
                        })
                        .then_some(event.seq)
                })
                .max();
            if let Some(head) = cancelled
                .zip(idle)
                .and_then(|(cancelled, idle)| (idle > cancelled).then_some(idle))
            {
                break head;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child reaches durable idle fence");
    let terminal_metrics = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            let events = store
                .read(&parent_session, 0, 1024)
                .await
                .expect("parent metrics journal");
            if let Some(snapshot) = events
                .iter()
                .filter_map(|event| {
                    haider_protocol::agent::AgentMetricsSnapshot::from_payload_value(&event.payload)
                })
                .filter(|snapshot| snapshot.agent.as_ref() == Some(&child.agent_id))
                .max_by_key(|snapshot| snapshot.head_seq)
                .filter(|snapshot| snapshot.head_seq == child_head)
            {
                break snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("terminal child metrics mirrored to parent");
    assert_eq!(terminal_metrics.head_seq, child_head);
    assert!(!terminal_metrics.live);
    assert!(terminal_metrics.terminal_at_ms.is_some());

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: reset depth to one for recursive children, ignore the
/// explicit opt-in cap, or return a dispatcher error at the cap. Expected
/// runtime failure: the ancestry chain/depths differ, a fourth delegation
/// appears, or the root turn does not reach Done after receiving the typed
/// cap result. Depth is unbounded by default; this pins the OPT-IN cap.
#[tokio::test]
async fn opt_in_depth_cap_three_rejects_depth_four_as_a_typed_continuable_error() {
    exercise_opt_in_depth_cap_completion("w6c-recursion", Duration::from_secs(60)).await;
}

/// Continued-session latency must not delay a local child's terminal result.
/// Retain the original five-second bound independently of the wave's longer
/// general recursion observation window. An explicit depth cap preserves the
/// current unbounded-by-default policy.
#[tokio::test]
async fn recursive_completion_preserves_five_second_bound() {
    exercise_opt_in_depth_cap_completion("turn-latency-recursion-bound", Duration::from_secs(5))
        .await;
}

async fn exercise_opt_in_depth_cap_completion(prefix: &str, completion_deadline: Duration) {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "depth-1".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"depth-1","prompt":"spawn depth two"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitToolCall {
            call_id: "depth-2".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"depth-2","prompt":"spawn depth three"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitToolCall {
            call_id: "depth-3".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"depth-3","prompt":"test the cap"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitToolCall {
            call_id: "depth-4-rejected".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"depth-4","prompt":"must be rejected"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "depth-4-rejected".into(),
        },
        FakeStep::EmitText {
            text: "depth three continued".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "depth-3".into(),
        },
        FakeStep::EmitText {
            text: "depth two report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "depth-2".into(),
        },
        FakeStep::EmitText {
            text: "depth one report".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::ExpectToolResult {
            call_id: "depth-1".into(),
        },
        FakeStep::EmitText {
            text: "root merged recursion".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_max_depth(hub.clone(), Some(3))),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new(format!("{prefix}-root"));
    let parent_run = RunId::new(format!("{prefix}-root-run"));
    let accepted = accept_parent(&hub, &parent_session, &parent_run, prefix).await;
    manager_handle.submit(accepted).await.expect("submit root");
    wait_for_state_within(&store, &parent_session, completion_deadline, |state| {
        *state == RunState::Done
    })
    .await;

    let depth_one = hub
        .delegations_for_parent_run(parent_session.clone(), parent_run)
        .await
        .expect("depth one")
        .pop()
        .expect("depth one row");
    let depth_two = hub
        .delegations_for_parent_run(
            depth_one.child_session_id.clone(),
            depth_one.child_run_id.clone(),
        )
        .await
        .expect("depth two")
        .pop()
        .expect("depth two row");
    let depth_three = hub
        .delegations_for_parent_run(
            depth_two.child_session_id.clone(),
            depth_two.child_run_id.clone(),
        )
        .await
        .expect("depth three")
        .pop()
        .expect("depth three row");
    assert_eq!(
        (depth_one.depth, depth_two.depth, depth_three.depth),
        (1, 2, 3)
    );
    assert_eq!(depth_one.root_session_id, parent_session);
    assert_eq!(depth_two.root_session_id, parent_session);
    assert_eq!(depth_three.root_session_id, parent_session);
    assert_eq!(depth_two.parent_agent_id, Some(depth_one.agent_id.clone()));
    assert_eq!(
        depth_three.parent_agent_id,
        Some(depth_two.agent_id.clone())
    );
    assert!(
        hub.delegations_for_parent_run(
            depth_three.child_session_id.clone(),
            depth_three.child_run_id.clone(),
        )
        .await
        .expect("cap children")
        .is_empty(),
        "the rejected depth-four call must not establish a delegation"
    );
    let requests = provider.requests();
    assert!(requests.iter().any(|request| {
        request.messages.iter().any(|message| {
            message.blocks.iter().any(|block| {
                matches!(
                    block,
                    Block::ToolResult { call_id, preview, .. }
                        if call_id == "depth-4-rejected"
                            && preview.contains("recursion_depth_limit")
                            && preview.contains("\"limit\":3")
                )
            })
        })
    }));

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// OWNER RULE (no default caps for automated agents): with no opt-in cap,
/// a five-deep delegation chain establishes every level, each child reports
/// to its parent, and the root turn completes productively.
/// MUTATION CHECK: restore any default depth ceiling below five. Expected
/// failure: a level is missing and the root never merges the chain.
#[tokio::test]
async fn default_subagent_depth_is_unbounded_five_deep_chain_completes() {
    const DEPTH: u32 = 5;
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let mut steps = Vec::new();
    for level in 1..=DEPTH {
        steps.push(FakeStep::EmitToolCall {
            call_id: format!("depth-{level}"),
            name: "spawn_subagent".into(),
            args: serde_json::json!({
                "task": format!("depth-{level}"),
                "prompt": format!("work at depth {level}")
            }),
        });
        steps.push(FakeStep::Finish {
            reason: FinishReason::ToolUse,
        });
    }
    steps.push(FakeStep::EmitText {
        text: format!("depth {DEPTH} leaf report"),
    });
    steps.push(FakeStep::Finish {
        reason: FinishReason::EndTurn,
    });
    for level in (1..=DEPTH).rev() {
        steps.push(FakeStep::ExpectToolResult {
            call_id: format!("depth-{level}"),
        });
        steps.push(FakeStep::EmitText {
            text: format!("merged depth {level}"),
        });
        steps.push(FakeStep::Finish {
            reason: FinishReason::EndTurn,
        });
    }
    let provider = Arc::new(FakeProvider::new(steps));
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_max_depth(hub.clone(), None)),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("depth-unbounded-root");
    let parent_run = RunId::new("depth-unbounded-root-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "depth-unbounded").await;
    manager_handle.submit(accepted).await.expect("submit root");
    wait_for_state_within(&store, &parent_session, Duration::from_secs(60), |state| {
        *state == RunState::Done
    })
    .await;

    let (mut session, mut run) = (parent_session.clone(), parent_run.clone());
    let mut parent_agent = None;
    for level in 1..=DEPTH {
        let row = hub
            .delegations_for_parent_run(session.clone(), run.clone())
            .await
            .expect("level rows")
            .pop()
            .unwrap_or_else(|| panic!("depth {level} delegation must exist"));
        assert_eq!(row.depth, level);
        assert_eq!(row.root_session_id, parent_session);
        assert_eq!(row.parent_agent_id, parent_agent);
        assert!(
            row.report.is_some(),
            "depth {level} must report to its parent"
        );
        parent_agent = Some(row.agent_id.clone());
        session = row.child_session_id;
        run = row.child_run_id;
    }
    assert!(
        hub.delegations_for_parent_run(session, run)
            .await
            .expect("leaf children")
            .is_empty()
    );
    let requests = provider.requests();
    for level in 1..=DEPTH {
        let call = format!("depth-{level}");
        assert!(
            requests.iter().any(|request| {
                request.messages.iter().any(|message| {
                    message.blocks.iter().any(|block| {
                        matches!(
                            block,
                            Block::ToolResult { call_id, preview, .. }
                                if *call_id == call && !preview.contains("recursion_depth_limit")
                        )
                    })
                })
            }),
            "depth {level} must return a child report, not a depth rejection"
        );
    }

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[test]
fn subagent_max_depth_env_is_an_explicit_opt_in() {
    use crate::delegation::configured_max_depth;
    assert_eq!(configured_max_depth(None), None);
    assert_eq!(configured_max_depth(Some("")), None);
    assert_eq!(configured_max_depth(Some("0")), None);
    assert_eq!(configured_max_depth(Some("not-a-number")), None);
    assert_eq!(configured_max_depth(Some(" 7 ")), Some(7));
    assert_eq!(configured_max_depth(Some("64")), Some(64));
}

/// HARD-CAP E2 LAW: after 512 durable live children across unrelated trees,
/// `spawn_subagent` returns the owner-pinned rejected tool card and the parent
/// reaches Done on its next provider round. No seeded child runs provider work.
#[tokio::test]
async fn global_subagent_cap_is_a_typed_tool_rejection_and_parent_continues() {
    use haider_core::{DelegationRecord, DelegationState, SUBAGENT_LIVE_LIMIT};
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::error::ErrorAction;
    use haider_protocol::ids::{ItemId, LeaseId};

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let seed_parent = SessionId::new("cap-seed-parent");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-cap-seed-parent".into(),
        request_digest: "create-cap-seed-parent-digest".into(),
        request_json: r#"{"session":"cap-seed-parent"}"#.into(),
        session_id: seed_parent.clone(),
        cwd: test_cwd(),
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
        event_id: EventId::new("created-cap-seed-parent"),
        device_id: DeviceId::new("cap-test-device"),
    })
    .await
    .expect("seed parent");
    for index in 0..SUBAGENT_LIVE_LIMIT {
        let suffix = format!("{index:03}");
        let child_session_id = SessionId::new(format!("cap-seed-child-{suffix}"));
        hub.create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-cap-seed-child-{suffix}"),
            request_digest: format!("create-cap-seed-child-{suffix}-digest"),
            request_json: format!(r#"{{"session":"cap-seed-child-{suffix}"}}"#),
            session_id: child_session_id.clone(),
            cwd: test_cwd(),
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
            event_id: EventId::new(format!("created-cap-seed-child-{suffix}")),
            device_id: DeviceId::new("cap-test-device"),
        })
        .await
        .expect("seed child session");
        let agent_id = AgentId::new(format!("cap-seed-agent-{suffix}"));
        hub.create_delegation(DelegationRecord {
            agent_id: agent_id.clone(),
            child_session_id,
            child_run_id: RunId::new(format!("cap-seed-run-{suffix}")),
            parent_session_id: seed_parent.clone(),
            parent_run_id: RunId::new(format!("cap-seed-parent-run-{suffix}")),
            parent_branch_id: None,
            call_id: format!("cap-seed-call-{suffix}"),
            tool_item_id: ItemId::new(format!("cap-seed-item-{suffix}")),
            parent_agent_id: None,
            root_session_id: seed_parent.clone(),
            depth: 1,
            task: format!("seed {suffix}"),
            prompt: "remain live without provider work".into(),
            manifest: AgentManifest {
                agent: agent_id,
                role: AgentRole::Subagent,
                task: format!("seed {suffix}"),
                callsign: None,
                model_profile: "fake-model".into(),
                grant: Grant {
                    tools: Vec::new(),
                    effect_ceiling: Vec::new(),
                },
                budget_tokens: Some(4096),
                placement: Placement::Local,
                lease: LeaseId::new(format!("cap-seed-lease-{suffix}")),
                fencing_epoch: hub.worker_generation(),
                attempt: 0,
                parent: None,
                coordinates: None,
                cli_scope: None,
            },
            state: DelegationState::Spawned,
            report: None,
        })
        .await
        .expect("seed live delegation");
    }

    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "cap-513-rejected".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"overflow","prompt":"must reject typed"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "cap-513-rejected".into(),
        },
        FakeStep::EmitText {
            text: "parent continued after cap".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("cap-rejection-parent");
    let parent_run = RunId::new("cap-rejection-parent-run");
    let accepted = accept_parent(&hub, &parent_session, &parent_run, "cap-rejection").await;
    manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&store, &parent_session, RunState::is_terminal).await;
    let terminal_events = store
        .read(&parent_session, 0, 1024)
        .await
        .expect("parent terminal journal");
    assert!(
        terminal_events.iter().any(|event| {
            event
                .payload
                .decode_event()
                .is_ok_and(|payload| matches!(payload, EventPayload::RunState(RunState::Done)))
        }),
        "parent must continue to Done after cap rejection: {terminal_events:#?}"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().any(|message| {
        message.blocks.iter().any(|block| {
            matches!(
                block,
                Block::ToolResult { call_id, preview, .. }
                    if call_id == "cap-513-rejected"
                        && preview.contains("subagent_limit_reached")
                        && preview.contains("\"live_count\":512")
            )
        })
    }));
    let events = store
        .read(&parent_session, 0, 1024)
        .await
        .expect("parent journal");
    let presentation = events
        .into_iter()
        .filter_map(|event| event.payload.decode_event().ok())
        .find_map(|payload| match payload {
            EventPayload::ToolResult { call_id, result } if call_id == "cap-513-rejected" => {
                result.presentation
            }
            _ => None,
        })
        .expect("typed cap tool presentation");
    assert_eq!(presentation.subcode.as_str(), "subagent-limit-reached");
    assert_eq!(presentation.title, "Subagent limit reached");
    assert!(presentation.detail.contains("512"));
    assert_eq!(presentation.allowed_actions, vec![ErrorAction::Retry]);

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// MUTATION CHECK: terminalize delegated children during startup recovery or
/// arm supervision only at spawn time. Expected runtime failure: the resumed
/// parent receives a generic restart failure (or waits forever) instead of
/// the one-nudge stall report.
#[tokio::test]
#[cfg(unix)]
async fn coordinator_restart_mid_wait_rearms_supervision_from_durable_progress() {
    use crate::turn_recovery::{RecoveredWork, recover_interrupted_turns};

    let root = tempfile::tempdir().expect("temp profile");
    let first_store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "restart-spawn".into(),
            name: "spawn_subagent".into(),
            args: serde_json::json!({"task":"restart","prompt":"remain stalled"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Hang,
        FakeStep::ExpectToolResult {
            call_id: "restart-spawn".into(),
        },
        FakeStep::EmitText {
            text: "parent resumed after daemon restart".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let first_hub = SessionHub::new(first_store.clone(), SessionHubConfig::default()).expect("hub");
    let manager = WorkerManager::start(
        first_hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: None,
            web_search: None,
        },
        false,
    );
    let first_manager_handle = manager.handle();
    first_hub
        .install_worker_manager(first_manager_handle.clone())
        .expect("install manager");
    let parent_session = SessionId::new("w6c-restart-parent");
    let parent_run = RunId::new("w6c-restart-parent-run");
    let accepted = accept_parent(&first_hub, &parent_session, &parent_run, "w6c-restart").await;
    first_manager_handle
        .submit(accepted)
        .await
        .expect("submit parent");
    wait_for_state(&first_store, &parent_session, |state| {
        matches!(
            state,
            RunState::Waiting {
                reason: WaitReason::LocalChild
            }
        )
    })
    .await;
    let child = first_hub
        .delegations_for_parent_run(parent_session.clone(), parent_run.clone())
        .await
        .expect("delegation")
        .pop()
        .expect("child");

    manager.crash().await;
    first_hub.shutdown().await.expect("first hub shutdown");
    drop(first_hub);
    first_store.close().await.expect("first store close");
    tokio::time::sleep(Duration::from_millis(40)).await;

    let store = SqliteStoreHandle::open(root.path())
        .await
        .expect("restarted store");
    let recovered = recover_interrupted_turns(&store, &DeviceId::new("w6c-restart-device"))
        .await
        .expect("turn recovery");
    let child_before_resume = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("preserved child"),
    );
    assert!(
        !child_before_resume
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(state) if state.is_terminal()))
    );

    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("restarted hub");
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            tool_factory: delegation_tool_factory(),
            delegation: Some(DelegationHandle::with_stall_deadline(
                hub.clone(),
                Duration::from_millis(30),
            )),
            web_search: None,
        },
        false,
    );
    let manager_handle = manager.handle();
    hub.install_worker_manager(manager_handle.clone())
        .expect("install restarted manager");
    let mut resumed_parent = false;
    for work in recovered {
        match work {
            RecoveredWork::ChildWait(recovered) => {
                resumed_parent = true;
                assert_eq!(recovered.provider_request_ordinal, 1);
                manager_handle
                    .recover_child_wait(
                        recovered.accepted,
                        recovered.checkpoint,
                        recovered.provider_request_ordinal,
                    )
                    .await
                    .expect("resume parent child wait");
            }
            RecoveredWork::Queued(recovered) => manager_handle
                .recover_queued(recovered.accepted, recovered.provider_request_ordinal)
                .await
                .expect("recover queued work"),
            RecoveredWork::Retry(recovered) => manager_handle
                .recover_retry(recovered.accepted, recovered.provider_request_ordinal)
                .await
                .expect("recover retry work"),
            RecoveredWork::Checkpoint(recovered) => manager_handle
                .recover_checkpoint(
                    recovered.accepted,
                    recovered.checkpoint,
                    recovered.committed_answer,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover checkpoint"),
            RecoveredWork::PartialStream(recovered) => manager_handle
                .recover_partial_stream(
                    recovered.accepted,
                    recovered.checkpoint,
                    recovered.committed_answer,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover partial stream"),
            RecoveredWork::AdmissionRetry(recovered) => manager_handle
                .recover_admission_retry(
                    recovered.accepted,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover admission retry"),
            RecoveredWork::WorkflowContinuation(recovered) => manager_handle
                .recover_workflow_continuation(
                    recovered.accepted,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover workflow continuation"),
            RecoveredWork::DelegationMirror(recovered) => DelegationHandle::new(hub.clone())
                .recover_terminal_mirror_handoff(recovered.record, recovered.handoff)
                .await
                .expect("recover delegation mirror"),
            RecoveredWork::DetachedChildren(recovered) => DelegationHandle::new(hub.clone())
                .rearm_detached_deliveries(&recovered.agents)
                .await
                .expect("re-arm detached deliveries"),
            RecoveredWork::RouteWait(recovered) => manager_handle
                .recover_route_wait(
                    recovered.accepted,
                    recovered.checkpoint,
                    recovered.provider_requests_consumed,
                    recovered.provider_request_ordinal,
                )
                .await
                .expect("recover route wait"),
            RecoveredWork::LimitWait(_) => panic!("unexpected usage-reset recovery"),
        }
    }
    assert!(resumed_parent, "parent child wait must survive restart");
    wait_for_state(&store, &parent_session, |state| *state == RunState::Done).await;
    let parent_payloads = typed_payloads(
        &store
            .read(&parent_session, 0, 1024)
            .await
            .expect("resumed parent"),
    );
    assert!(parent_payloads.iter().any(|payload| matches!(
        payload,
        EventPayload::AgentReport(report) if report.summary.contains("stalled after one nudge")
    )));
    let payloads = typed_payloads(
        &store
            .read(&child.child_session_id, 0, 1024)
            .await
            .expect("child after resume"),
    );
    assert_eq!(
        payloads
            .iter()
            .filter(|payload| matches!(
                payload,
                EventPayload::UserMessage { text, .. }
                    if text == "report your status or conclude"
            ))
            .count(),
        1
    );
    assert!(
        payloads
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunState(RunState::Cancelled)))
    );

    manager.shutdown().await.expect("manager shutdown");
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// Lineage truth (`session_lineage_v1`): the sessions listing reduces the
/// durable delegation record — a delegation's child summarizes as
/// `Subagent` carrying its exact parent id; a session no delegation names
/// summarizes as `Root` with no parent. Id shape plays no part.
///
/// MUTATION CHECK: drop the `delegation_for_child_session` lookup from
/// `session_summaries` (hardcode `Root`/`None`), or derive the kind from a
/// `session-child-` id prefix. Expected runtime failure: the child row
/// below loses its parent/kind (or a prefix-free child id misclassifies).
#[tokio::test]
async fn session_summaries_carry_typed_lineage_from_the_delegation_record() {
    use haider_core::{DelegationRecord, DelegationState};
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{ItemId, LeaseId};

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("lineage-parent");
    // Deliberately prefix-free child id: the delegation record, not the id
    // shape, must drive the classification.
    let child = SessionId::new("lineage-offspring");
    for (session_id, label) in [(&parent, "parent"), (&child, "child")] {
        hub.create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-lineage-{label}"),
            request_digest: format!("create-lineage-{label}-digest"),
            request_json: format!(r#"{{"session":"lineage-{label}"}}"#),
            session_id: session_id.clone(),
            cwd: test_cwd(),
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
            event_id: EventId::new(format!("created-lineage-{label}")),
            device_id: DeviceId::new("lineage-device"),
        })
        .await
        .expect("seed session");
    }
    let agent_id = AgentId::new("lineage-agent");
    hub.create_delegation(DelegationRecord {
        agent_id: agent_id.clone(),
        child_session_id: child.clone(),
        child_run_id: RunId::new("lineage-child-run"),
        parent_session_id: parent.clone(),
        parent_run_id: RunId::new("lineage-parent-run"),
        parent_branch_id: None,
        call_id: "lineage-call".into(),
        tool_item_id: ItemId::new("lineage-item"),
        parent_agent_id: None,
        root_session_id: parent.clone(),
        depth: 1,
        task: "lineage".into(),
        prompt: "lineage".into(),
        manifest: AgentManifest {
            agent: agent_id,
            role: AgentRole::Subagent,
            task: "lineage".into(),
            callsign: None,
            model_profile: "fake-model".into(),
            grant: Grant {
                tools: Vec::new(),
                effect_ceiling: Vec::new(),
            },
            budget_tokens: Some(4096),
            placement: Placement::Local,
            lease: LeaseId::new("lineage-lease"),
            fencing_epoch: hub.worker_generation(),
            attempt: 0,
            parent: None,
            coordinates: None,
            cli_scope: None,
        },
        state: DelegationState::Spawned,
        report: None,
    })
    .await
    .expect("record delegation");

    let summaries =
        crate::session_hub::rpc::session_summaries(&hub, &[parent.clone(), child.clone()])
            .await
            .expect("summaries");
    let by_id = |id: &SessionId| {
        summaries
            .iter()
            .find(|summary| &summary.session_id == id)
            .expect("summary present")
    };
    let child_summary = by_id(&child);
    assert_eq!(
        child_summary.kind,
        Some(haider_rpc::SessionKindWire::Subagent)
    );
    assert_eq!(child_summary.parent_session_id.as_ref(), Some(&parent));
    let parent_summary = by_id(&parent);
    assert_eq!(parent_summary.kind, Some(haider_rpc::SessionKindWire::Root));
    assert_eq!(parent_summary.parent_session_id, None);

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// W-flow inline identity: `session.select_agent_type` is registry-
/// validated, receipted, and reversible — a registered id binds (metadata
/// + fact through the actor arm), an unregistered id is a typed refusal
/// that binds NOTHING, and `None` reverts to plain.
///
/// MUTATION CHECK: drop the loom-registry existence check from
/// `select_session_agent_type`, or stop writing `metadata.agent_type`.
/// Expected runtime failure: the typo below binds silently, or the bound
/// metadata read returns `None`.
#[tokio::test]
async fn agent_type_selection_is_registry_validated_receipted_and_reversible() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    crate::loom_seed::seed_loom_registry(&store)
        .await
        .expect("seed registry");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = SessionId::new("agent-type-session");
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-agent-type".into(),
        request_digest: "create-agent-type-digest".into(),
        request_json: r#"{"session":"agent-type"}"#.into(),
        session_id: session.clone(),
        cwd: test_cwd(),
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
        event_id: EventId::new("created-agent-type"),
        device_id: DeviceId::new("agent-type-device"),
    })
    .await
    .expect("seed session");
    let command =
        |suffix: &str, agent_type: Option<&str>| haider_core::SessionSelectAgentTypeCommand {
            command_id: format!("select-agent-type-{suffix}"),
            request_digest: format!("select-agent-type-{suffix}-digest"),
            request_json: format!(r#"{{"select":"{suffix}"}}"#),
            session_id: session.clone(),
            worker_generation: hub.worker_generation(),
            agent_type: agent_type.map(str::to_owned),
            event_id: EventId::new(format!("agent-type-selected-{suffix}")),
            device_id: DeviceId::new("agent-type-device"),
        };

    let outcome = hub
        .select_session_agent_type(command("bind", Some("scout")))
        .await
        .expect("bind scout");
    let haider_core::SessionSelectAgentTypeOutcome::Committed { selected, .. } = outcome else {
        panic!("fresh bind commits");
    };
    assert_eq!(selected.agent_type.as_deref(), Some("scout"));
    let metadata = hub
        .session_metadata(&session)
        .await
        .expect("metadata read")
        .expect("metadata present");
    assert_eq!(metadata.agent_type.as_deref(), Some("scout"));

    let refusal = hub
        .select_session_agent_type(command("typo", Some("scoot")))
        .await
        .expect_err("unregistered id refuses");
    assert!(
        refusal.to_string().contains("not registered"),
        "the refusal names the registry miss: {refusal}"
    );
    let metadata = hub
        .session_metadata(&session)
        .await
        .expect("metadata read")
        .expect("metadata present");
    assert_eq!(
        metadata.agent_type.as_deref(),
        Some("scout"),
        "a refused selection binds nothing"
    );

    let outcome = hub
        .select_session_agent_type(command("revert", None))
        .await
        .expect("revert to plain");
    let haider_core::SessionSelectAgentTypeOutcome::Committed { selected, .. } = outcome else {
        panic!("revert commits");
    };
    assert_eq!(selected.agent_type, None);
    let metadata = hub
        .session_metadata(&session)
        .await
        .expect("metadata read")
        .expect("metadata present");
    assert_eq!(metadata.agent_type, None, "None reverts to plain");

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// The child journal retains the unbounded original after the bounded report
/// has been persisted in the delegation record. First collection and a fresh
/// coordinator's recollection must recover the same original-byte metadata.
#[tokio::test]
async fn toolshape_collect_and_recollect_long_utf8_report_hash_original_child_journal() {
    use haider_protocol::ids::{BranchId, ItemId};

    let root = tempfile::tempdir().expect("temp profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent_session = SessionId::new("toolshape-report-parent");
    let parent_run = RunId::new("toolshape-report-parent-run");
    let parent_branch = BranchId::new("toolshape-report-a");
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd"))
        .expect("canonical cwd")
        .to_string_lossy()
        .into_owned();
    hub.create_internal_session(SessionCreateCommand {
        resolved_model: None,
        command_id: "create-toolshape-report-parent".into(),
        request_digest: "create-toolshape-report-parent-digest".into(),
        request_json: r#"{"session":"toolshape-report-parent"}"#.into(),
        session_id: parent_session.clone(),
        cwd: cwd.clone(),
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
        event_id: EventId::new("created-toolshape-report-parent"),
        device_id: DeviceId::new("toolshape-report-device"),
    })
    .await
    .expect("create parent");
    let metadata = SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        cwd,
        provider: "fake".into(),
        account_alias: None,
        model_catalog_key: None,
        model: "fake-model".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        system_prompt_version: Some(crate::worker::SystemPromptBuilder::VERSION.into()),
        permission_overrides: None,
        interaction_mode: Default::default(),
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
        provider_base_url: None,
        provider_rebind_id: None,
    };
    // The production collector derives its one fallback deadline from the
    // accepted parent's first durable run fact. Keep this direct coordinator
    // fixture honest by establishing that anchor before the child is spawned.
    let mut parent_started = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("toolshape-report-parent-started"),
        seq: 0,
        session_id: parent_session.clone(),
        branch_id: Some(parent_branch.clone()),
        run_id: Some(parent_run.clone()),
        agent_id: None,
        device_id: DeviceId::new("toolshape-report-device"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Thinking))
            .expect("parent run start payload")
            .into(),
    }];
    hub.append(&mut parent_started)
        .await
        .expect("append parent run start");
    let coordinates = || SpawnCoordinates {
        parent_session_id: parent_session.clone(),
        parent_run_id: parent_run.clone(),
        parent_branch_id: Some(parent_branch.clone()),
        parent_agent_id: None,
        tool_item_id: ItemId::new("toolshape-report-item"),
        call_id: "toolshape-report-call".into(),
        metadata: metadata.clone(),
        agent_type: None,
        lockdown: false,
        auto_hermetic: false,
    };
    let request = SpawnSubagent {
        background: false,
        wait_ms: None,
        request_budget: Some(haider_protocol::request_budget::RequestBudgetV1 {
            tranche: 40,
            hard_cap: 96,
        }),
        task: "test branch pin".into(),
        prompt: "report after branch switch".into(),
        model: None,
        provider: None,
        workflow: None,
        workflow_trigger: None,
        parent_slot: None,
        workflow_author: false,
        agent_type: None,
    };
    let delegation = DelegationHandle::new(hub.clone());
    let first = delegation
        .establish(coordinates(), request.clone())
        .await
        .expect("establish child");
    let records = hub
        .delegations_for_parent_run(parent_session, parent_run)
        .await
        .expect("parent delegations");
    assert_eq!(records.len(), 1);
    assert!(records[0].report.is_none());
    let child_session = records[0].child_session_id.clone();
    let child_run = records[0].child_run_id.clone();
    // A three-byte scalar crosses the 16 KiB boundary, leaving a 16,383-byte
    // stored prefix; the original-only tail must still influence both hashes.
    let original = format!("{}ORIGINAL-REPORT-TAIL", "€".repeat(6_000));
    let expected_hash =
        haider_protocol::tool::ToolTruncation::from_bytes(original.as_bytes(), 0).sha256;
    let terminal = [EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("toolshape-report-child-done"),
        seq: 0,
        session_id: child_session,
        branch_id: None,
        run_id: Some(child_run),
        agent_id: Some(first.ticket.manifest.agent.clone()),
        device_id: DeviceId::new("toolshape-report-device"),
        authority_epoch: 0,
        worker_generation: store.worker_generation(),
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(EventPayload::RunState(RunState::Done))
            .expect("child terminal payload")
            .into(),
    }];
    let item_id = ItemId::new("toolshape-report-text");
    let mut report_events = [
        EventEnvelope {
            event_id: EventId::new("toolshape-report-text-started"),
            payload: haider_protocol::envelope::RawPayload::from_event(EventPayload::Item(
                ItemEvent::Started {
                    item_id: item_id.clone(),
                    item: TurnItem::AgentMessage { text: "".into() },
                },
            ))
            .expect("started report payload"),
            ..terminal[0].clone()
        },
        EventEnvelope {
            event_id: EventId::new("toolshape-report-text-completed"),
            payload: haider_protocol::envelope::RawPayload::from_event(EventPayload::Item(
                ItemEvent::Completed {
                    item_id,
                    item: TurnItem::AgentMessage {
                        text: original.clone().into(),
                    },
                },
            ))
            .expect("complete original report payload"),
            ..terminal[0].clone()
        },
        terminal[0].clone(),
    ];
    hub.append(&mut report_events)
        .await
        .expect("journal original report and terminal without idle settlement");
    let bounded =
        DelegationHandle::with_settlement_tail_timeout(hub.clone(), Duration::from_millis(50));
    let collected = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        bounded.collect(
            &first.ticket,
            &CancelToken::new(),
            Some(tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT),
        ),
    )
    .await
    .expect("durable child terminal releases the parent without idle settlement")
    .expect("collect terminal child");
    assert!(collected.truncated);
    assert_eq!(collected.report.summary, original[..16_383]);
    let first_marker = collected
        .truncation
        .as_ref()
        .expect("first collection original provenance");
    assert_eq!(first_marker.original_bytes, original.len() as u64);
    assert_eq!(first_marker.sha256, expected_hash);
    assert_ne!(
        first_marker.sha256,
        haider_protocol::tool::ToolTruncation::from_bytes(collected.report.summary.as_bytes(), 0)
            .sha256
    );
    let stored = hub
        .delegation(first.ticket.manifest.agent.clone())
        .await
        .expect("stored delegation")
        .expect("delegation exists");
    assert_eq!(
        stored.report.as_ref(),
        Some(&collected.report),
        "recollection must exercise the already-stored report branch"
    );
    let restarted =
        DelegationHandle::with_settlement_tail_timeout(hub.clone(), Duration::from_millis(50));
    let recollected = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        restarted.collect(
            &first.ticket,
            &CancelToken::new(),
            Some(tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT),
        ),
    )
    .await
    .expect("bounded recollection")
    .expect("recollect stored bounded report");
    assert!(recollected.truncated);
    assert_eq!(recollected.report, collected.report);
    assert_eq!(recollected.truncation, collected.truncation);
    let child_replay = store
        .read(&records[0].child_session_id, 0, 128)
        .await
        .expect("child report replay");
    assert!(child_replay.iter().any(|event| matches!(event.payload.decode_event(), Ok(EventPayload::Item(ItemEvent::Completed { item: TurnItem::AgentMessage { text }, .. })) if text.to_owned_string() == original)));

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn activity_typed_spawn_freezes_display_identity_in_the_replayed_manifest() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("activity-type-parent");
    let run = RunId::new("activity-type-run");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &run,
        "activity-type",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    let record = haider_protocol::loom::LoomAgentType {
        id: "reviewer".into(),
        name: "Code reviewer".into(),
        job: "Review code".into(),
        in_type: "Brief".into(),
        out_type: "Brief".into(),
        clis: vec![],
        apis: vec![],
        denials: vec![],
        skills: vec![],
        scripts: vec![],
        color: "#abcdef".into(),
        glyph: "✦".into(),
        rev: 1,
    };
    let metadata = hub
        .session_metadata(&parent)
        .await
        .expect("metadata")
        .expect("parent");
    let coordinates = |record| SpawnCoordinates {
        parent_session_id: parent.clone(),
        parent_run_id: run.clone(),
        parent_branch_id: None,
        parent_agent_id: None,
        tool_item_id: haider_protocol::ids::ItemId::new("activity-type-item"),
        call_id: "activity-type-call".into(),
        metadata: metadata.clone(),
        agent_type: Some(record),
        lockdown: false,
        auto_hermetic: false,
    };
    let request = SpawnSubagent::from_tool_args(serde_json::json!({
        "task":"Review", "prompt":"Review the fixture", "workflow":"plain"
    }))
    .expect("spawn request");
    let delegation = DelegationHandle::new(hub.clone());
    let first = delegation
        .establish(coordinates(record.clone()), request.clone())
        .await
        .expect("typed spawn");
    let expected = serde_json::json!({"id":"reviewer", "name":"Code reviewer", "color":"#abcdef", "glyph":"✦"});
    assert_eq!(
        first
            .ticket
            .manifest
            .coordinates
            .as_ref()
            .expect("coordinates")["agent_type"],
        expected
    );
    let mut edited = record;
    edited.name = "Renamed later".into();
    edited.color = "#000000".into();
    edited.glyph = "!".into();
    let replay = delegation
        .establish(coordinates(edited.clone()), request.clone())
        .await
        .expect("replay");
    assert_eq!(replay.ticket.id, first.ticket.id);
    assert_eq!(
        replay
            .ticket
            .manifest
            .coordinates
            .as_ref()
            .expect("coordinates")["agent_type"],
        expected
    );
    edited.clis = vec!["git".into()];
    let changed_grant = delegation.establish(coordinates(edited), request).await;
    let error = changed_grant
        .err()
        .expect("changed execution semantics still reject");
    assert_eq!(
        error.code,
        haider_protocol::error::ErrorCode::InvalidArgument
    );
    drop(delegation);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close store");
}

#[tokio::test(start_paused = true)]
#[cfg(unix)]
async fn parent_wait_survives_a_completed_park_before_the_original_implicit_deadline() {
    // Native store setup must not consume the short policy deadline.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let wait_clock = Arc::new(StallDeadlineTestClock::for_paused_wait_deadline());
    let harness = start_usage_limited_child_with_timing(
        "reset-before-deadline",
        1,
        1_500,
        UsageChildWait::Supervised {
            budget: Duration::from_secs(2),
            clock: wait_clock.clone(),
        },
        Duration::ZERO,
    )
    .await;
    tokio::time::resume();
    wait_clock.finish_wait_setup();
    clock_guard.abort();
    let _ = clock_guard.await;

    wait_for_state(&harness.store, &harness.parent_session, |state| {
        *state == RunState::Done
    })
    .await;
    let child = typed_payloads(
        &harness
            .store
            .read(&harness.child.child_session_id, 0, 1024)
            .await
            .expect("child journal"),
    );
    assert!(
        child
            .iter()
            .any(|payload| matches!(payload, EventPayload::RunResumed(_)))
    );
    assert!(!child.iter().any(|payload| matches!(
        payload,
        EventPayload::RunState(RunState::Cancelling | RunState::Cancelled)
    )));
    harness.manager.shutdown().await.expect("manager shutdown");
    harness.hub.shutdown().await.expect("hub shutdown");
    harness.store.close().await.expect("store close");
}

#[test]
fn process_repair_index_obeys_envelope_and_execution_limit_caps() {
    let path = "directory/".repeat(600);
    let output = (0..16).map(|n| format!("error[E0308]: mismatch {n}\n  --> {path}src/lib.rs:{n}:2\n   | ^^^ wrong type\n   = note: {}\n\n", "noise".repeat(1000))).collect::<String>();
    for limit in [None, Some(haider_tools::ProcessLimit::OutputCap)] {
        let mut input = process_accounting_fixture("repair-index", &output, true);
        input.limit_reached = limit;
        input.artifact = Some(haider_protocol::ids::ArtifactRef::new("blake3:index"));
        let bounded = crate::worker::process_result_with_command("cargo check", input, None, None);
        let payload: serde_json::Value =
            serde_json::from_str(bounded.payload_text()).expect("process envelope");
        let view = payload["output"].as_str().expect("model view");
        assert!(view.len() <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES);
        assert!(bounded.payload_text().len() <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES + 4096);
        assert!(
            haider_tools::provider_request_text_projection_bytes(view)
                <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
        );
        assert_eq!(payload["output_adapter"], "rust_compiler");
        let omitted: usize = view
            .lines()
            .find_map(|line| {
                line.strip_suffix(" more compiler output lines omitted; page with task_output")
            })
            .expect("exact omitted source-line count and paging hint")
            .parse()
            .expect("omitted line count");
        let source_lines: std::collections::HashSet<_> = output.lines().collect();
        let shown = view
            .lines()
            .filter(|line| !line.is_empty() && source_lines.contains(line))
            .count();
        assert_eq!(shown + omitted, output.lines().count());
        assert!(omitted > 0);
        assert!(view.contains("list_tools({\"filter\":\"task_output\"}) first"));
        assert!(view.contains("error[E0308]: mismatch 0\n"));
        assert!(view.contains(&format!("  --> {path}src/lib.rs:0:2\n")));
        assert!(view.contains("   | ^^^ wrong type\n"));
        eprintln!("compiler-cap limit={limit:?} shown={shown} omitted={omitted}");
    }
}

#[test]
fn process_presentation_caps_include_paging_and_json_control_characters() {
    let complete_view = |bounded: &haider_protocol::tool::BoundedResult, terminal: &str| {
        let payload: serde_json::Value =
            serde_json::from_str(bounded.payload_text()).expect("process envelope");
        let mut projected = bounded.clone();
        projected.preview = payload["output"].as_str().expect("model view").to_owned();
        projected.truncation = None;
        if !terminal.is_empty() {
            if !projected.preview.is_empty() && !projected.preview.ends_with('\n') {
                projected.preview.push('\n');
            }
            projected.preview.push_str(terminal);
        }
        if let Some(marker) = &bounded.truncation {
            projected.declare_truncation(marker.clone());
        }
        assert!(
            haider_tools::provider_request_text_projection_bytes(&projected.preview)
                <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
            "worker must budget the entire actor projection before its final safety cap"
        );
        assert!(bounded.preview.len() <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES + 4096);
        projected.preview
    };
    let output = (0..150)
        .map(|n| {
            format!(
                "error[E0308]: mismatch {n}\n  --> src/lib.rs:{n}:2\n   | ^^^ {}\n\n",
                "\0".repeat(63)
            )
        })
        .collect::<String>();
    for artifact in [
        None,
        Some(haider_protocol::ids::ArtifactRef::new("blake3:controls")),
    ] {
        let has_artifact = artifact.is_some();
        let mut input = process_accounting_fixture("controls", &output, true);
        input.artifact = artifact;
        let bounded = crate::worker::process_result_with_command("cargo check", input, None, None);
        assert!(bounded.truncated);
        let payload: serde_json::Value =
            serde_json::from_str(bounded.payload_text()).expect("process envelope");
        let view = payload["output"].as_str().expect("model view");
        assert!(
            haider_tools::provider_request_text_projection_bytes(view)
                <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
        );
        assert!(bounded.payload_text().len() <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES + 4096);
        assert!(view.contains("error[E0308]: mismatch 0"));
        assert!(view.contains("haider_elision_v1"));
        complete_view(&bounded, "[exit_code=1]");
        if has_artifact {
            assert!(view.contains("list_tools({\"filter\":\"task_output\"}) first"));
        }
    }
    // A complete output can fit exactly before the actor adds its exit line.
    for (exit, status, signal, line) in [
        (
            Some(i32::MIN),
            haider_protocol::item::ToolStatus::Failed,
            None,
            format!("[exit_code={}]", i32::MIN),
        ),
        (
            None,
            haider_protocol::item::ToolStatus::Failed,
            None,
            "process failed".into(),
        ),
        (
            None,
            haider_protocol::item::ToolStatus::Failed,
            Some(9),
            "process ended by signal 9".into(),
        ),
        (
            None,
            haider_protocol::item::ToolStatus::Cancelled,
            None,
            "process cancelled".into(),
        ),
    ] {
        for artifact in [
            None,
            Some(haider_protocol::ids::ArtifactRef::new("blake3:terminal")),
        ] {
            let output = "x".repeat(haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES - 2);
            let mut input = process_accounting_fixture("terminal", &output, true);
            input.exit_code = exit;
            input.status = status;
            input.signal = signal;
            input.artifact = artifact;
            let bounded = crate::worker::process_result(input);
            let payload: serde_json::Value =
                serde_json::from_str(bounded.payload_text()).expect("terminal envelope");
            let mut view = payload["output"]
                .as_str()
                .expect("terminal view")
                .to_owned();
            if !view.ends_with('\n') {
                view.push('\n');
            }
            view.push_str(&line);
            assert!(
                haider_tools::provider_request_text_projection_bytes(&view)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
            complete_view(&bounded, &line);
        }
    }
    // The actual 400-failure CLI probe fit before its typed footer, then
    // exceeded the cap by seven bytes and lost most bodies at the actor cap.
    for (name, command, raw, minimum_bodies) in [
        (
            "gen-many-fail-tests",
            "cargo test",
            include_str!("../../haider-tools/tests/fixtures/output_budget/gen-many-fail-tests.log"),
            155,
        ),
        (
            "gen-over-cap-build",
            "cargo build",
            include_str!("../../haider-tools/tests/fixtures/output_budget/gen-over-cap-build.log"),
            // The wave selects compiler output. The lane's source-line presentation
            // retains 149 complete bodies after reserving paging and terminal
            // metadata; 155 was the removed command-based compiler presentation.
            149,
        ),
    ] {
        let mut input = process_accounting_fixture(name, raw, true);
        input.call_id = format!("sol3-{name}-exec");
        input.exit_code = Some(101);
        input.artifact = Some(haider_protocol::ids::ArtifactRef::new("blake3:footer"));
        let terminal = format!("[exit_code={}]", input.exit_code.expect("failure exit"));
        let wave_presentation = crate::worker::process_result(input.clone());
        let bounded = crate::worker::process_result_with_command(command, input, None, None);
        assert_eq!(
            bounded, wave_presentation,
            "{name}: command changed the output route"
        );
        let view = complete_view(&bounded, &terminal);
        let bodies = if name == "gen-many-fail-tests" {
            view.matches("assertion `left == right` failed:").count()
        } else {
            view.matches("expected due to this").count()
        };
        assert!(
            bodies >= minimum_bodies,
            "{name}: only {bodies} complete bodies"
        );
        let projected_bytes = haider_tools::provider_request_text_projection_bytes(&view);
        assert!(projected_bytes >= 64_000);
        assert!(view.contains("list_tools({\"filter\":\"task_output\"}) first"));
        eprintln!(
            "presentation-cap fixture={name} bodies={bodies} projected_bytes={projected_bytes} paging=true"
        );
    }
    let output = "x".repeat(haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES - 2);
    let bounded =
        crate::worker::process_result(process_accounting_fixture("complete", &output, false));
    let payload: serde_json::Value =
        serde_json::from_str(bounded.payload_text()).expect("complete envelope");
    assert_eq!(
        payload["output"], output,
        "complete success at the ceiling stays verbatim"
    );
    eprintln!("presentation-cap complete-success=true");
}

#[cfg(unix)]
mod subagent_monitor_boundary_tests {
    use super::*;

    // Astra's ordering regressions and controls, retained as library tests.
    #[cfg(unix)]
    async fn astra22_queued_monitor_boundary(scope: &str, once: bool, stale_snapshot: bool) {
        let label = format!(
            "a22-queue-{scope}-{}-{}",
            if once { "once" } else { "every" },
            if stale_snapshot { "snapshot" } else { "queued" }
        );
        let harness = start_parked_child_with_wait_budgets(
            &label,
            ParkedChildMode::ParentWaitTimeoutHang,
            Duration::from_secs(1),
            Duration::from_secs(20),
            Duration::from_millis(250),
            Some(2_250),
            None,
        )
        .await;
        let child = harness.child.clone();
        let monitor = harness.hub.inner_monitor();
        let registered = monitor
            .client_register(
                &harness.hub,
                crate::monitor::MonitorClientRegistrationRequest {
                    command_id: haider_rpc::CommandId::new(format!("{label}-register")),
                    session_id: child.child_session_id.clone(),
                    worker_generation: harness.hub.worker_generation(),
                    source: haider_rpc::MonitorSourceWire::Sms,
                    filter: None,
                    action: haider_rpc::MonitorActionWire {
                        report: true,
                        follow_up: None,
                    },
                    occurrence: if once {
                        haider_rpc::MonitorOccurrenceWire::Once
                    } else {
                        haider_rpc::MonitorOccurrenceWire::Every
                    },
                    lifetime: haider_rpc::MonitorLifetimeWire::Session,
                },
            )
            .await;
        assert!(
            matches!(
                registered.outcome,
                haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
            ),
            "{registered:?}"
        );
        // A different completion operation can own this existing production lock.
        // Hold it before the report arrives, then stop after durable outbox enqueue.
        let mut completion_guard = Some(monitor.completion_lock().await);
        let barrier = stale_snapshot
            .then(|| crate::completion::astra22_boundary_hook::install(&child.child_session_id));
        crate::monitor::publish_sms_incoming(
            &harness.hub.monitor_source_hub(),
            "+15550000000",
            "synthetic boundary probe",
            1,
        )
        .expect("synthetic event");
        timeout(Duration::from_secs(20), async {
            loop {
                let events = harness
                    .store
                    .read(&child.child_session_id, 0, 2048)
                    .await
                    .expect("child events");
                if events.iter().any(|e| {
                    e.payload.get("type").and_then(|v| v.as_str()) == Some("monitor_report_pending")
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("durable pending report before stop");
        let resume = if let Some((arrived, resume)) = barrier {
            drop(completion_guard.take());
            timeout(Duration::from_secs(20), arrived)
                .await
                .expect("wake reached post-attempt barrier")
                .expect("barrier sender");
            Some(resume)
        } else {
            None
        };
        let coordinator = crate::delegation::DelegationHandle::new(harness.hub.clone());
        if scope == "main" {
            let request_json = serde_json::json!({"session_id": harness.parent_session, "run_id": child.parent_run_id, "reason": "manual"}).to_string();
            harness
                .hub
                .cancel_internal_turn(TurnCancelCommand {
                    command_id: format!("{label}-main-cancel"),
                    request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
                    request_json,
                    session_id: harness.parent_session.clone(),
                    worker_generation: harness.hub.worker_generation(),
                    run_id: child.parent_run_id.clone(),
                    cancelling_event_id: EventId::new(format!("{label}-main-cancelling")),
                    device_id: harness.hub.device_id(),
                })
                .await
                .expect("main-only stop must preserve child monitor wake");
        } else if scope == "tree" {
            timeout(
                Duration::from_secs(30),
                coordinator.stop_subagent_tree(
                    crate::delegation::SubagentTreeRoot::Session(harness.parent_session.clone()),
                    &label,
                ),
            )
            .await
            .expect("tree stop while delivery queued")
            .expect("tree stop");
        } else if scope == "named" {
            let request_json = serde_json::json!({"session_id": child.child_session_id, "run_id": child.child_run_id, "reason": "manual"}).to_string();
            timeout(
                Duration::from_secs(30),
                coordinator.cancel_single_subagent(
                    &child,
                    TurnCancelCommand {
                        command_id: format!("{label}-cancel"),
                        request_digest: blake3::hash(request_json.as_bytes()).to_hex().to_string(),
                        request_json,
                        session_id: child.child_session_id.clone(),
                        worker_generation: harness.hub.worker_generation(),
                        run_id: child.child_run_id.clone(),
                        cancelling_event_id: EventId::new(format!("{label}-cancelling")),
                        device_id: harness.hub.device_id(),
                    },
                    &label,
                ),
            )
            .await
            .expect("named stop while delivery queued")
            .expect("named stop");
        }
        timeout(Duration::from_secs(30), async {
            while monitor
                .stop_fences()
                .session_fenced(&child.child_session_id)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stop fence released");
        let before = harness
            .store
            .read(&child.child_session_id, 0, 2048)
            .await
            .expect("before release");
        let monitor_users = |events: &[RawEnvelope]| {
            events
                .iter()
                .filter_map(|e| {
                    if e.event_id.as_str().starts_with("monitor-user-") {
                        e.run_id.as_ref().map(ToString::to_string)
                    } else if e.payload.get("type").and_then(|v| v.as_str())
                        == Some("completion_admitted")
                        && e.payload
                            .get("obligation_id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|id| id.starts_with("monitor:"))
                    {
                        e.payload
                            .get("run_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    } else {
                        None
                    }
                })
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        };
        assert_eq!(
            monitor_users(&before),
            0,
            "lock must block monitor admission"
        );
        drop(completion_guard.take());
        if let Some(resume) = resume {
            resume.send(()).expect("resume wake after completed stop");
        }
        let mut after = before.clone();
        for _ in 0..500 {
            after = harness
                .store
                .read(&child.child_session_id, 0, 2048)
                .await
                .expect("after release");
            if monitor_users(&after) > 0
                || after.iter().any(|e| {
                    e.payload.get("type").and_then(|v| v.as_str())
                        == Some("monitor_report_delivered")
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let admitted = monitor_users(&after);
        let delivery_observed = admitted > 0
            || after.iter().any(|e| {
                e.payload.get("type").and_then(|v| v.as_str()) == Some("monitor_report_delivered")
            });
        let timeline = after
            .iter()
            .filter(|e| {
                e.payload
                    .get("type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| {
                        t.starts_with("monitor_")
                            || t.starts_with("completion_")
                            || t == "run_state"
                            || t == "user_message"
                    })
            })
            .map(|e| serde_json::json!({"seq":e.seq,"run":e.run_id,"payload":e.payload}))
            .collect::<Vec<_>>();
        println!(
            "ASTRA22_BOUNDARY {}",
            serde_json::json!({"scope":scope,"once":once,"stale_snapshot":stale_snapshot,"monitor_runs_admitted_after_release":admitted,"delivery_observed":delivery_observed,"timeline":timeline})
        );
        harness.manager.shutdown().await.expect("manager shutdown");
        harness.hub.shutdown().await.expect("hub shutdown");
        harness.store.close().await.expect("store close");
        assert!(
            delivery_observed,
            "no completed report delivery observed; do not count a vacuous pass"
        );
        if scope == "control" || scope == "main" {
            assert!(
                admitted > 0,
                "negative control must admit the real queued report"
            );
        } else {
            assert_eq!(
                admitted, 0,
                "a pre-stop durable monitor report must not create work after the stop settles"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_control_every() {
        astra22_queued_monitor_boundary("control", false, false).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_after_tree_stop_every() {
        astra22_queued_monitor_boundary("tree", false, false).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_after_named_stop_every() {
        astra22_queued_monitor_boundary("named", false, false).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_after_tree_stop_once() {
        astra22_queued_monitor_boundary("tree", true, false).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_after_named_stop_once() {
        astra22_queued_monitor_boundary("named", true, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_stale_snapshot_control() {
        astra22_queued_monitor_boundary("control", false, true).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_stale_snapshot_tree_every() {
        astra22_queued_monitor_boundary("tree", false, true).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_stale_snapshot_named_every() {
        astra22_queued_monitor_boundary("named", false, true).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_stale_snapshot_tree_once() {
        astra22_queued_monitor_boundary("tree", true, true).await;
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_stale_snapshot_named_once() {
        astra22_queued_monitor_boundary("named", true, true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_main_only_every_queued() {
        astra22_queued_monitor_boundary("main", false, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_main_only_every_snapshot() {
        astra22_queued_monitor_boundary("main", false, true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_main_only_once_queued() {
        astra22_queued_monitor_boundary("main", true, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn astra22_queued_monitor_main_only_once_snapshot() {
        astra22_queued_monitor_boundary("main", true, true).await;
    }
}
// Review-only fixture: exact pre-b444 child receipt JSON omits max_tokens_source.
#[tokio::test]
async fn astra_legacy_child_receipt_replay_is_compatible() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("astra-legacy-parent");
    let run = RunId::new("astra-legacy-run");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &run,
        "astra-legacy",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    let mut metadata = hub
        .session_metadata(&parent)
        .await
        .expect("metadata")
        .expect("parent");
    metadata.model = "fake-other".into();
    metadata.max_tokens = 20_000;
    metadata.max_tokens_source = Some(
        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet { requested: 20_000 },
    );
    let coordinates = || SpawnCoordinates {
        parent_session_id: parent.clone(),
        parent_run_id: run.clone(),
        parent_branch_id: None,
        parent_agent_id: None,
        tool_item_id: haider_protocol::ids::ItemId::new("astra-legacy-tool"),
        call_id: "astra-legacy-call".into(),
        metadata: metadata.clone(),
        agent_type: None,
        lockdown: false,
        auto_hermetic: false,
    };
    let request=SpawnSubagent::from_tool_args(serde_json::json!({"task":"legacy","prompt":"fixture","provider":"fake","model":"fake-other"})).expect("spawn args");
    let delegation = DelegationHandle::new(hub.clone());
    let first = delegation
        .establish(coordinates(), request.clone())
        .await
        .expect("first establishment");
    let child = first
        .ticket
        .manifest
        .coordinates
        .as_ref()
        .expect("coordinates")["child_session_id"]
        .as_str()
        .expect("child id")
        .to_owned();
    let control = delegation
        .establish(coordinates(), request.clone())
        .await
        .expect("current-format replay control");
    println!("ASTRA current-format child receipt replay succeeds");
    drop(control);
    drop(first);
    drop(delegation);
    hub.shutdown().await.expect("shutdown");
    drop(hub);
    store.close().await.expect("close");
    let db = rusqlite::Connection::open(root.path().join("store.sqlite")).expect("fixture db");
    let (command,json):(String,String)=db.query_row("SELECT command_id, request_json FROM command_receipts WHERE session_id=?1 AND method='session.create'",[&child],|r|Ok((r.get(0)?,r.get(1)?))).expect("child receipt");
    let mut json: serde_json::Value = serde_json::from_str(&json).expect("json");
    let removed = json
        .as_object_mut()
        .expect("object")
        .remove("max_tokens_source");
    assert!(removed.is_some());
    let old_json = serde_json::to_string(&json).expect("old receipt JSON");
    let old_digest = blake3::hash(old_json.as_bytes()).to_hex().to_string();
    db.execute(
        "UPDATE command_receipts SET request_json=?1,request_digest=?2 WHERE command_id=?3",
        rusqlite::params![old_json, old_digest, command],
    )
    .expect("install old-format receipt");
    drop(db);
    let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("reopened hub");
    let delegation = DelegationHandle::new(hub.clone());
    let replay = delegation.establish(coordinates(), request).await;
    println!(
        "ASTRA old-child receipt same pair/budget/request replay error={:?}",
        replay.as_ref().err()
    );
    let okay = replay.is_ok();
    drop(replay);
    drop(delegation);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    assert!(
        okay,
        "pre-b444 child receipt must replay without semantic change"
    );
}

/// Historical receipt shapes, retained routes and catalog drift are replay
/// coordinates. Changed caller intent must still be refused.
#[tokio::test]
async fn child_budget_replay_uses_original_admission_across_legacy_shapes_and_catalog_edits() {
    use haider_protocol::output_budget::SessionOutputBudgetSourceV1;
    for (variant, selector_pin, omitted_route) in [
        ("absent_source", false, 0_u8),
        ("absent_clamp_display", false, 0_u8),
        ("changed_catalog", false, 0_u8),
        ("pre_route_digest", false, 0_u8),
        ("pre_classified_source", false, 0_u8),
        ("absent_source", true, 0_u8),
        ("absent_clamp_display", true, 0_u8),
        ("pre_route_digest", true, 0_u8),
        ("pre_classified_source", true, 0_u8),
        ("pre_witness_digest", true, 0_u8),
        ("pre_witness_reply_missing_route", true, 1_u8),
        ("pre_witness_reply_missing_route", true, 2_u8),
        ("pre_witness_reply_missing_route", true, 3_u8),
        ("pre_witness_reply_missing_route", true, 4_u8),
        ("pre_witness_reply_missing_route", true, 5_u8),
        ("pre_witness_reply_missing_route", true, 6_u8),
        ("pre_witness_reply_missing_route", true, 7_u8),
        ("ce9_current_receipt_same_provider", true, 0_u8),
        ("ce9_current_receipt_same_provider", false, 0_u8),
        ("ce9_current_receipt_same_provider", true, 1_u8),
        ("ce9_current_receipt_same_provider", true, 2_u8),
        ("ce9_current_receipt_same_provider", true, 3_u8),
        ("ce9_current_receipt_same_provider", true, 4_u8),
        ("ce9_current_receipt_same_provider", true, 5_u8),
        ("ce9_current_receipt_same_provider", true, 6_u8),
        ("ce9_current_receipt_same_provider", true, 7_u8),
        ("ce9_current_receipt_changed_model", true, 0_u8),
    ] {
        let root = tempfile::tempdir().expect("profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let parent = SessionId::new(format!("parent-{variant}"));
        let run = RunId::new(format!("run-{variant}"));
        accept_parent_with_interaction_mode(
            &hub,
            &parent,
            &run,
            variant,
            haider_protocol::session::SessionInteractionModeV1::Autonomous,
        )
        .await;
        let mut child_metadata = hub
            .session_metadata(&parent)
            .await
            .expect("metadata")
            .expect("parent");
        child_metadata.model = "small".into();
        child_metadata.max_tokens = if matches!(variant, "absent_source" | "pre_classified_source")
        {
            4096
        } else {
            8192
        };
        child_metadata.max_tokens_source =
            if matches!(variant, "absent_source" | "pre_classified_source") {
                None
            } else {
                Some(SessionOutputBudgetSourceV1::UserSet { requested: 20_000 })
            };
        if selector_pin {
            let route_mask = if variant == "ce9_current_receipt_same_provider" && omitted_route != 0
            {
                omitted_route
            } else {
                7
            };
            child_metadata.account_alias = (route_mask & 1 != 0).then(|| "legacy-pin".into());
            child_metadata.provider_base_url =
                (route_mask & 2 != 0).then(|| "http://127.0.0.1:8011/v1".into());
            child_metadata.provider_rebind_id =
                (route_mask & 4 != 0).then(|| "legacy-rebind".into());
        }
        let original_metadata = child_metadata.clone();
        let args = serde_json::json!({
            "task":"replay", "prompt":"same call", "provider":" fake ", "model":"small"
        });
        let request = SpawnSubagent::from_tool_args(args).expect("spawn args");
        let coordinates = |metadata| SpawnCoordinates {
            parent_session_id: parent.clone(),
            parent_run_id: run.clone(),
            parent_branch_id: None,
            parent_agent_id: None,
            tool_item_id: haider_protocol::ids::ItemId::new("tool"),
            call_id: "same-call".into(),
            metadata,
            agent_type: None,
            lockdown: false,
            auto_hermetic: false,
        };
        let delegation = DelegationHandle::new(hub.clone());
        let first = delegation
            .establish(coordinates(child_metadata.clone()), request.clone())
            .await
            .expect("first establishment");
        let child = first
            .ticket
            .manifest
            .coordinates
            .as_ref()
            .expect("coordinates")["child_session_id"]
            .as_str()
            .expect("child id")
            .to_owned();
        drop(first);
        drop(delegation);
        hub.shutdown().await.expect("shutdown");
        drop(hub);
        store.close().await.expect("close");
        let db = rusqlite::Connection::open(root.path().join("store.sqlite")).expect("fixture db");
        if matches!(
            variant,
            "absent_source"
                | "pre_route_digest"
                | "pre_classified_source"
                | "pre_witness_digest"
                | "pre_witness_reply_missing_route"
        ) || (selector_pin && variant == "absent_clamp_display")
        {
            let (command, request_json): (String, String) = db.query_row(
                "SELECT command_id, request_json FROM command_receipts WHERE session_id=?1 AND method='session.create'",
                [&child], |row| Ok((row.get(0)?, row.get(1)?))).expect("receipt");
            let mut json: serde_json::Value = serde_json::from_str(&request_json).expect("json");
            let fields = json.as_object_mut().expect("object");
            if variant == "absent_source" {
                fields.remove("max_tokens_source");
            } else if variant == "pre_classified_source" {
                fields.insert(
                    "max_tokens_source".into(),
                    serde_json::json!(original_metadata.max_tokens_source),
                );
            }
            if matches!(variant, "pre_route_digest" | "pre_classified_source")
                || (selector_pin && matches!(variant, "absent_source" | "absent_clamp_display"))
            {
                for key in [
                    "inheritance_parent_session_id",
                    "inherited_account_alias",
                    "inherited_provider_base_url",
                    "inherited_provider_rebind_id",
                ] {
                    fields.remove(key);
                }
            } else if matches!(
                variant,
                "pre_witness_digest" | "pre_witness_reply_missing_route"
            ) {
                fields.remove("inheritance_parent_session_id");
            }
            let old = serde_json::to_string(&json).expect("canonical");
            db.execute("UPDATE command_receipts SET request_json=?1, request_digest=?2 WHERE command_id=?3",
                rusqlite::params![old, blake3::hash(old.as_bytes()).to_hex().to_string(), command])
                .expect("old-format receipt");
            if variant == "pre_witness_reply_missing_route" {
                let response: String = db
                    .query_row(
                        "SELECT response_json FROM command_receipts WHERE command_id=?1",
                        [&command],
                        |row| row.get(0),
                    )
                    .expect("original reply");
                let mut response: serde_json::Value =
                    serde_json::from_str(&response).expect("reply json");
                // Every nonempty subset can be omitted by old replies. The
                // digest must retain all three original choices on replay.
                for (bit, key) in ["account_alias", "provider_base_url", "provider_rebind_id"]
                    .into_iter()
                    .enumerate()
                {
                    if omitted_route & (1 << bit) == 0 {
                        continue;
                    }
                    assert!(
                        response["metadata"]
                            .as_object_mut()
                            .expect("metadata")
                            .remove(key)
                            .is_some()
                    );
                }
                db.execute(
                    "UPDATE command_receipts SET response_json=?1 WHERE command_id=?2",
                    rusqlite::params![serde_json::to_string(&response).expect("reply"), command],
                )
                .expect("old reply missing route fields");
            }
        }
        if variant == "absent_clamp_display" {
            let manifest: String = db
                .query_row(
                    "SELECT manifest_json FROM delegations WHERE child_session_id=?1",
                    [&child],
                    |row| row.get(0),
                )
                .expect("manifest");
            let mut json: serde_json::Value =
                serde_json::from_str(&manifest).expect("manifest json");
            assert!(
                json["coordinates"]
                    .as_object_mut()
                    .expect("coordinates")
                    .remove("output_budget")
                    .is_some(),
                "first spawn has a clamp display"
            );
            db.execute(
                "UPDATE delegations SET manifest_json=?1 WHERE child_session_id=?2",
                rusqlite::params![serde_json::to_string(&json).expect("manifest"), child],
            )
            .expect("legacy absent display");
        }
        drop(db);
        let store = SqliteStoreHandle::open(root.path()).await.expect("reopen");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        if variant == "changed_catalog" {
            child_metadata.max_tokens = 16_384;
        }
        let delegation = DelegationHandle::new(hub.clone());
        if selector_pin {
            // The current selector clears the old route and a catalog edit
            // re-derives 16384. Both derived changes must keep the original
            // admission, including ce9d0976's current-schema receipt.
            install_child_selection_test_catalog(&hub, 16_384);
            let mut parent_metadata = child_metadata.clone();
            if variant == "ce9_current_receipt_changed_model" {
                parent_metadata.model = "wide".into();
            }
            child_metadata = delegation
                .resolve_child_metadata(&parent_metadata, &request)
                .expect("resolve current selector")
                .expect("selected metadata");
            assert_eq!(child_metadata.model, "small");
            assert_eq!(child_metadata.max_tokens, 16_384);
            assert_eq!(child_metadata.account_alias, None);
            assert_eq!(child_metadata.provider_base_url, None);
            assert_eq!(child_metadata.provider_rebind_id, None);
            for change in [
                "budget", "provider", "model", "alias", "endpoint", "rebind", "task", "prompt",
            ] {
                let mut changed = child_metadata.clone();
                let mut changed_request = request.clone();
                match change {
                    "budget" => {
                        changed.max_tokens_source =
                            Some(SessionOutputBudgetSourceV1::UserSet { requested: 10_000 })
                    }
                    "provider" => {
                        changed.provider = "fake-next".into();
                        changed_request.provider = Some("fake-next".into());
                    }
                    "model" => {
                        changed.model = "changed-model".into();
                        changed_request.model = Some("changed-model".into());
                    }
                    "alias" => changed.account_alias = Some("changed-pin".into()),
                    "endpoint" => {
                        changed.provider_base_url = Some("http://127.0.0.1:8022/v1".into())
                    }
                    "rebind" => changed.provider_rebind_id = Some("changed-rebind".into()),
                    "task" => changed_request.task = "changed-task".into(),
                    "prompt" => changed_request.prompt = "changed-prompt".into(),
                    _ => unreachable!(),
                }
                assert!(
                    delegation
                        .establish(coordinates(changed), changed_request)
                        .await
                        .is_err(),
                    "{variant}: changed {change} must not borrow the original admission"
                );
            }
        }
        let replay = delegation
            .establish(coordinates(child_metadata), request.clone())
            .await
            .expect("unchanged child request replays");
        assert_eq!(
            replay.ticket.manifest.budget_tokens,
            Some(original_metadata.max_tokens)
        );
        if selector_pin {
            let admitted = hub
                .session_metadata(&SessionId::new(child.clone()))
                .await
                .expect("child metadata")
                .expect("child");
            assert_eq!(admitted.account_alias, original_metadata.account_alias);
            assert_eq!(
                admitted.provider_base_url,
                original_metadata.provider_base_url
            );
            assert_eq!(
                admitted.provider_rebind_id,
                original_metadata.provider_rebind_id
            );
            assert_eq!(admitted.max_tokens, original_metadata.max_tokens);
        }
        if variant == "absent_clamp_display" {
            assert!(
                replay
                    .ticket
                    .manifest
                    .coordinates
                    .as_ref()
                    .expect("coordinates")
                    .get("output_budget")
                    .is_none()
            );
        }
        if variant == "changed_catalog" {
            let mut changed = original_metadata.clone();
            changed.max_tokens_source =
                Some(SessionOutputBudgetSourceV1::UserSet { requested: 10_000 });
            assert!(
                delegation
                    .establish(coordinates(changed), request.clone())
                    .await
                    .is_err(),
                "a changed requested budget must not borrow the old receipt"
            );
        }
        drop(replay);
        drop(delegation);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

fn install_child_selection_test_catalog(hub: &SessionHub, limit: u64) {
    hub.install_creatable_providers(std::collections::BTreeSet::from([
        "fake".into(),
        "fake-next".into(),
    ]))
    .expect("providers");
    let profiles = ["fake", "fake-next"].into_iter().map(|provider| {
        serde_json::from_value::<haider_rpc::ProviderSummaryWire>(serde_json::json!({
            "provider": provider, "api_family":"openai_responses", "availability":"available",
            "enabled":true, "trust":"full", "inventory":{"state":"static"},
            "models":["small"], "model_details":[{"name":"small","context_window":1048576,"max_output_tokens":limit}]
        })).expect("summary")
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
        vault: None,
        sources: Arc::new(std::sync::Mutex::new(Vec::new())),
    })
    .expect("accounts");
}

#[tokio::test]
async fn explicit_child_provider_pick_clears_inherited_route_and_reapplies_budget() {
    use haider_protocol::output_budget::SessionOutputBudgetSourceV1;
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("child-route-parent");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &RunId::new("child-route-run"),
        "route",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    install_child_selection_test_catalog(&hub, 8192);
    let mut metadata = hub
        .session_metadata(&parent)
        .await
        .expect("metadata")
        .expect("parent");
    metadata.account_alias = Some("parent-pin".into());
    metadata.provider_base_url = Some("http://127.0.0.1:8011/v1".into());
    metadata.provider_rebind_id = Some("parent-route".into());
    metadata.resolved_route_alias = Some("parent-resolved".into());
    metadata.resolved_route_seen = true;
    metadata.max_tokens = 20_000;
    let delegation = DelegationHandle::new(hub.clone());
    for source in [
        SessionOutputBudgetSourceV1::Derived,
        SessionOutputBudgetSourceV1::UserSet { requested: 20_000 },
    ] {
        metadata.max_tokens_source = Some(source);
        for parent_model in [metadata.model.as_str(), "small"] {
            for provider in ["fake", " fake ", "fake-next", " fake-next "] {
                let mut routed_parent = metadata.clone();
                routed_parent.model = parent_model.into();
                let request = SpawnSubagent::from_tool_args(serde_json::json!({
                    "task":"route", "prompt":"fake", "provider":provider, "model":"small"
                }))
                .expect("args");
                let child = delegation
                    .resolve_child_metadata(&routed_parent, &request)
                    .expect("resolve")
                    .expect("selection");
                assert_eq!(
                    child.max_tokens, 8192,
                    "an explicit unchanged pair reapplies the budget"
                );
                assert_eq!(child.max_tokens_source, Some(source));
                assert_eq!(child.account_alias, None);
                assert_eq!(child.provider_base_url, None);
                assert_eq!(child.provider_rebind_id, None);
                assert_eq!(child.resolved_route_alias, None);
                assert!(!child.resolved_route_seen);
                assert_eq!(child.provider, provider.trim());
            }
        }
        let request = SpawnSubagent::from_tool_args(serde_json::json!({
            "task":"inherit", "prompt":"fake",
        }))
        .expect("args");
        let inherited = delegation
            .resolve_child_metadata(&metadata, &request)
            .expect("resolve")
            .expect("inheritance");
        assert_eq!(
            inherited, metadata,
            "an absent selector inherits the admitted route and budget"
        );
        for provider in ["", "   "] {
            assert!(
                SpawnSubagent::from_tool_args(serde_json::json!({
                    "task":"invalid", "prompt":"fake", "provider":provider,
                }))
                .is_err(),
                "the public parser rejects an empty provider instead of selecting a route"
            );
        }
        assert!(
            SpawnSubagent::from_tool_args(serde_json::json!({
                "task":"invalid", "prompt":"fake", "provider":"fake",
            }))
            .is_err(),
            "a provider selector must disambiguate an explicit model"
        );
        let request = SpawnSubagent::from_tool_args(
            serde_json::json!({"task":"route", "prompt":"fake", "model":"small"}),
        )
        .expect("args");
        let inherited = delegation
            .resolve_child_metadata(&metadata, &request)
            .expect("resolve")
            .expect("selection");
        assert_eq!(
            inherited.account_alias, metadata.account_alias,
            "same-provider model pick keeps route"
        );
        assert_eq!(inherited.max_tokens, 8192);
    }
    drop(delegation);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[test]
fn test_command_process_presentation_retains_unframed_diagnostics() {
    let raw = (0..80)
        .map(|n| format!("error[E0308]: process_{n}\n --> src/lib.rs:{n}:59\n"))
        .collect::<String>();
    assert!(raw.len() > haider_tools::PROCESS_INLINE_RETENTION_BYTES);
    for command in [
        "cargo check; cargo test --lib",
        "cargo bench",
        "cargo nextest run",
        "cargo test",
        "cargo check",
        "printf diagnostics",
        "",
    ] {
        let input = process_accounting_fixture("test-command", &raw, true);
        let wave_presentation =
            crate::worker::process_result_with_command("", input.clone(), None, Some(raw.clone()));
        let result =
            crate::worker::process_result_with_command(command, input, None, Some(raw.clone()));
        let envelope: serde_json::Value =
            serde_json::from_str(result.payload_text()).expect("process result");
        assert_eq!(
            result, wave_presentation,
            "{command}: command changed the output route"
        );
        assert_eq!(envelope["output_adapter"], "rust_compiler");
        let view = envelope["output"].as_str().expect("output");
        assert!(!view.lines().any(|line| line.starts_with("rust:")));
        for line in raw.lines() {
            assert!(view.contains(line), "lost {line}");
        }
    }
}

/// Establishment commits the delegation before the actor can publish its
/// AgentSpawned outcome. Resolve through that exact storage seam, including a
/// nested parent, while rejecting unknown, ancestor and sibling ownership.
#[tokio::test]
async fn committed_child_resolves_before_spawn_fact_for_root_and_nested_parent() {
    let root = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(root.path()).await.expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let parent = SessionId::new("resolve-parent");
    let run = RunId::new("resolve-parent-run");
    accept_parent_with_interaction_mode(
        &hub,
        &parent,
        &run,
        "resolve-child",
        haider_protocol::session::SessionInteractionModeV1::Autonomous,
    )
    .await;
    let delegation = DelegationHandle::new(hub.clone());
    let mut parent_session = parent.clone();
    let mut parent_run = run;
    let mut parent_agent = None;
    for depth in 1..=2 {
        let metadata = hub
            .session_metadata(&parent_session)
            .await
            .expect("metadata")
            .expect("parent");
        delegation
            .establish(
                SpawnCoordinates {
                    parent_session_id: parent_session.clone(),
                    parent_run_id: parent_run,
                    parent_branch_id: None,
                    parent_agent_id: parent_agent,
                    tool_item_id: haider_protocol::ids::ItemId::new(format!(
                        "resolve-item-{depth}"
                    )),
                    call_id: format!("resolve-call-{depth}"),
                    metadata,
                    agent_type: None,
                    lockdown: false,
                    auto_hermetic: false,
                },
                SpawnSubagent::from_tool_args(serde_json::json!({
                    "task":"resolve child", "prompt":"do not launch", "background":true
                }))
                .expect("request"),
            )
            .await
            .expect("establish without publishing or launching");
        let record = hub
            .delegations_for_parent_session(parent_session.clone())
            .await
            .expect("committed rows")
            .remove(0);
        let events = store
            .read(&parent_session, 0, 4096)
            .await
            .expect("parent journal");
        assert!(!events.iter().any(|event| matches!(
            event.payload.decode_event(),
            Ok(EventPayload::AgentSpawned(_))
        )));
        assert_eq!(
            delegation
                .resolve_child(&parent_session, &record.agent_id)
                .await
                .expect("resolve"),
            Some(record.clone())
        );
        for (wrong_parent, agent) in [
            (parent_session.clone(), AgentId::new("unknown-agent")),
            (record.child_session_id.clone(), record.agent_id.clone()),
            (SessionId::new("other-session"), record.agent_id.clone()),
        ] {
            assert!(
                delegation
                    .resolve_child(&wrong_parent, &agent)
                    .await
                    .expect("negative lookup")
                    .is_none()
            );
        }
        if depth == 2 {
            assert!(
                delegation
                    .resolve_child(&parent, &record.agent_id)
                    .await
                    .expect("grandchild is not direct")
                    .is_none()
            );
        }
        parent_session = record.child_session_id;
        parent_run = record.child_run_id;
        parent_agent = Some(record.agent_id);
    }
    drop(delegation);
    hub.shutdown().await.expect("hub close");
    store.close().await.expect("store close");
}

#[cfg(unix)]
#[derive(Default)]
struct CollectionGateProvider {
    gate_started: Arc<Notify>,
    release_gate: Arc<Notify>,
}

#[cfg(unix)]
#[async_trait]
impl Provider for CollectionGateProvider {
    async fn capabilities(&self) -> CapabilityDoc {
        FakeProvider::new(Vec::new()).capabilities().await
    }

    async fn stream_turn(&self, _request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        let (sender, receiver) = mpsc::channel(4);
        self.gate_started.notify_one();
        let release = Arc::clone(&self.release_gate);
        tokio::spawn(async move {
            release.notified().await;
            let _ = sender
                .send(Ok(haider_protocol::provider::StreamEvent::TextDelta {
                    text: "collection child completed".into(),
                }))
                .await;
            let _ = sender
                .send(Ok(haider_protocol::provider::StreamEvent::Finish {
                    reason: FinishReason::EndTurn,
                }))
                .await;
        });
        Ok(receiver.into())
    }
}

/// An unbounded child wait has no deadline to extend. Its ordinary mirror
/// already reads the child journal; collection must not scan the child tree
/// again merely to fill unused quota-wait flags. A bounded wait retains them.
#[tokio::test]
#[cfg(unix)]
async fn unbounded_child_collection_avoids_unused_progress_reads() {
    for (label, parent_deadline, wait_ms, supervised) in [
        ("unbounded-progress", false, None, false),
        ("parent-deadline-progress", true, None, false),
        ("observation-deadline-progress", false, Some(60_000), false),
        ("supervised-progress", false, None, true),
    ] {
        let bounded = parent_deadline || wait_ms.is_some() || supervised;
        let root = tempfile::tempdir().expect("temp profile");
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let provider = Arc::new(CollectionGateProvider::default());
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let delegation = if supervised {
            DelegationHandle::with_wait_budgets(
                hub.clone(),
                haider_platform::TEST_WAIT_TIMEOUT,
                haider_platform::TEST_WAIT_TIMEOUT,
                Duration::from_secs(1),
            )
        } else {
            DelegationHandle::new(hub.clone())
        };
        let manager = WorkerManager::start(
            hub.clone(),
            WorkerDependencies {
                diagnostics: None,
                provider_factory: Arc::new(FixedProviderFactory {
                    provider: provider.clone(),
                }),
                tool_factory: delegation_tool_factory(),
                delegation: Some(delegation.clone()),
                web_search: None,
            },
            false,
        );
        hub.install_worker_manager(manager.handle())
            .expect("install manager");
        let parent_session = SessionId::new(format!("{label}-parent"));
        let parent_run = RunId::new(format!("{label}-parent-run"));
        accept_parent(&hub, &parent_session, &parent_run, label).await;
        let metadata = hub
            .session_metadata(&parent_session)
            .await
            .expect("parent metadata")
            .expect("parent");
        let established = delegation
            .establish(
                SpawnCoordinates {
                    parent_session_id: parent_session,
                    parent_run_id: parent_run,
                    parent_branch_id: None,
                    parent_agent_id: None,
                    tool_item_id: haider_protocol::ids::ItemId::new(format!("{label}-spawn-item")),
                    call_id: format!("{label}-spawn-call"),
                    metadata,
                    agent_type: None,
                    lockdown: false,
                    auto_hermetic: false,
                },
                SpawnSubagent {
                    background: false,
                    wait_ms,
                    request_budget: None,
                    task: "collection progress".into(),
                    prompt: "complete after the test releases the provider".into(),
                    model: None,
                    provider: None,
                    workflow: None,
                    workflow_trigger: None,
                    parent_slot: None,
                    workflow_author: false,
                    agent_type: None,
                },
            )
            .await
            .expect("establish child");
        delegation.launch(&established).await.expect("launch child");
        timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            provider.gate_started.notified(),
        )
        .await
        .expect("child stream opens");
        let collector = delegation.clone();
        let ticket = established.ticket;
        let deadline = parent_deadline
            .then(|| tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT);
        let wait = tokio::spawn(async move {
            collector
                .collect(&ticket, &CancelToken::new(), deadline)
                .await
        });
        timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while delegation.collection_read_counts().0 < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("collector polls the gated child twice");
        let (polls, reads) = delegation.collection_read_counts();
        assert_eq!(
            reads > 0,
            bounded,
            "bounded={bounded}: {polls} polls made {reads} collection progress reads"
        );
        provider.release_gate.notify_one();
        let completion = timeout(haider_platform::TEST_WAIT_TIMEOUT, wait)
            .await
            .expect("collector finishes")
            .expect("collector task")
            .expect("child report");
        assert_eq!(completion.chip, haider_protocol::agent::ChipState::Done);
        assert!(
            completion
                .report
                .summary
                .contains("collection child completed")
        );
        println!("COLLECTION-READS bounded={bounded} polls={polls} progress={reads}");
        manager.shutdown().await.expect("manager shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("store close");
    }
}

use haider_tools::output_source_test_support as source_counts;

#[test]
fn final_process_cap_declares_total_source_omissions_exactly() {
    let rows = (0..1800)
        .map(|i| format!("row {i:04} ordinary output with useful source context and details\n"))
        .collect::<String>();
    for (raw, hidden_labels) in [
        rows.clone(),
        rows.replace('\n', "\r\n"),
        rows.trim_end_matches('\n').to_owned(),
        "ordinary source value ".repeat(6000) + "\n",
        (0..20)
            .map(|i| format!("row {i:02} {}\n", "\t".repeat(2200)))
            .collect(),
        "ordinary ".to_owned() + &"a ".repeat(32757) + "\n",
    ]
    .into_iter()
    .chain(source_counts::samples().into_iter().map(|(_, raw)| raw))
    .map(|raw| (raw, false))
    .chain(["\n", "\r\n"].map(|ending| {
        (
            source_counts::generated_label_collision_source(ending),
            true,
        )
    })) {
        for exit in [None, Some(7)] {
            let mut input = process_accounting_fixture("source-counts", &raw, exit.is_some());
            input.exit_code = exit;
            input.artifact = Some(haider_protocol::ids::ArtifactRef::new(
                "blake3:source-counts",
            ));
            let (bounded, source) = crate::worker::process_result_with_segments(
                "cat source",
                input,
                None,
                Some(raw.clone()),
            );
            let envelope: serde_json::Value =
                serde_json::from_str(bounded.payload_text()).expect("envelope");
            let view = envelope["output"].as_str().expect("output");
            assert_process_source_savings(&raw, view, &source, &envelope);
            if hidden_labels {
                source_counts::assert_generated_label_rows_omitted(&raw, &source);
            }
            assert_eq!(
                view.contains("task_output"),
                view != raw,
                "only an incomplete display earns paging"
            );
            assert!(
                haider_tools::provider_request_text_projection_bytes(view)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
        }
    }
    let raw = "ordinary source value ".repeat(6000) + "\n";
    let mut input = process_accounting_fixture("long-call", &raw, true);
    input.call_id = "\t\"".repeat(20000);
    input.artifact = Some(haider_protocol::ids::ArtifactRef::new("blake3:long-call"));
    let (bounded, source) =
        crate::worker::process_result_with_segments("cat source", input, None, Some(raw.clone()));
    let envelope: serde_json::Value =
        serde_json::from_str(bounded.payload_text()).expect("envelope");
    let view = envelope["output"].as_str().expect("output");
    assert_process_source_savings(&raw, view, &source, &envelope);
    assert!(view.contains("task_output"));
    assert!(
        haider_tools::provider_request_text_projection_bytes(view)
            <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
    );
    // Envelope metadata can force another source cut, then the minimal
    // envelope fallback. Both must count from the same original capture.
    for (raw, hidden_labels) in std::iter::once((raw, false)).chain(["\n", "\r\n"].map(|ending| {
        (
            source_counts::generated_label_collision_source(ending),
            true,
        )
    })) {
        for metadata_bytes in [8_000, 80_000] {
            let mut input = process_accounting_fixture("metadata-cap", &raw, true);
            input.exit_code = Some(7);
            input.escalation_note = Some("m".repeat(metadata_bytes));
            input.artifact = Some(haider_protocol::ids::ArtifactRef::new(
                "blake3:metadata-cap",
            ));
            let (bounded, source) = crate::worker::process_result_with_segments(
                "cat source",
                input,
                None,
                Some(raw.clone()),
            );
            let envelope: serde_json::Value =
                serde_json::from_str(bounded.payload_text()).expect("envelope");
            let view = envelope["output"].as_str().expect("output");
            assert!(view.contains("process_result_json_byte_cap"));
            assert_eq!(
                envelope.get("escalation_note").is_some(),
                metadata_bytes == 8_000
            );
            assert_process_source_savings(&raw, view, &source, &envelope);
            if hidden_labels {
                source_counts::assert_generated_label_rows_omitted(&raw, &source);
            }
            assert!(view.contains("task_output"));
            assert!(
                haider_tools::provider_request_text_projection_bytes(view)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
        }
    }
}

#[test]
fn final_process_cap_keeps_structural_repetition_counts() {
    for ending in ["\n", "\r\n"] {
        for width in [48, 8000] {
            let row = format!("{}{ending}", "a".repeat(width));
            let first = haider_tools::reduce_command_output(
                "process_exec",
                "",
                &row.repeat(100),
                false,
                65536,
            );
            let label = first.text.lines().next().expect("generated repetition row");
            let raw = format!("{}{label}{ending}", row.repeat(100));
            for exit in [None, Some(7)] {
                let mut input =
                    process_accounting_fixture("source-collision", &raw, exit.is_some());
                input.exit_code = exit;
                input.artifact = Some(haider_protocol::ids::ArtifactRef::new(
                    "blake3:source-collision",
                ));
                let (bounded, source) = crate::worker::process_result_with_segments(
                    "cat source",
                    input,
                    None,
                    Some(raw.clone()),
                );
                let envelope: serde_json::Value =
                    serde_json::from_str(bounded.payload_text()).expect("envelope");
                source_counts::assert_source_segments(
                    &raw,
                    envelope["output"].as_str().expect("output"),
                    &source,
                );
                if exit.is_none() {
                    source_counts::assert_declared_omissions(
                        envelope["output"].as_str().expect("output"),
                        99 * row.len(),
                        99,
                    );
                }
            }
        }
    }
}

/// Independently count the copied byte/line identities at the process boundary.
fn assert_process_source_savings(
    raw: &str,
    view: &str,
    source: &haider_tools::OutputSource,
    envelope: &serde_json::Value,
) {
    let (bytes, lines) = source_counts::assert_source_segments(raw, view, source);
    if let Some(detail) = envelope.get("context_savings_detail") {
        assert_eq!(
            detail["omitted_bytes"], bytes as u64,
            "process metadata source count"
        );
        assert_eq!(detail["omitted_bytes_exact"], true);
        assert_eq!(detail["omitted_items_at_least"], lines as u64);
        let mut savings: haider_protocol::context::OutputSavings =
            serde_json::from_value(detail.clone()).expect("savings");
        // Replay must derive these from ranges, even when envelope counts lie.
        savings.omitted_bytes = u64::MAX;
        savings.omitted_bytes_exact = false;
        haider_tools::OutputSource::refresh_savings(&mut savings);
        assert_eq!(savings.omitted_bytes, bytes as u64);
        assert!(savings.omitted_bytes_exact);
    } else {
        assert_eq!(
            (bytes, lines),
            (0, 0),
            "complete control has no savings detail"
        );
    }
}
