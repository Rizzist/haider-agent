#![allow(clippy::expect_used)]

use super::*;
use crate::session_hub::SessionHubConfig;
use haider_core::SqliteStoreHandle;

#[test]
fn capture_cache_stays_small_after_one_hundred_thousand_handles() {
    let registry = TaskRegistry::default();
    let session = SessionId::new("capture-stress");
    let started = std::time::Instant::now();
    for index in 0..100_000 {
        registry.retain_capture(
            &session,
            format!("capture:effect-{index:032x}"),
            haider_protocol::ids::ArtifactRef::new(format!("blake3:{index:064x}")),
        );
    }
    let sessions = registry.lock();
    let captures = &sessions.get(&session).expect("session").captures;
    assert_eq!(captures.len(), 256);
    let heap_bytes = captures.capacity()
        * std::mem::size_of::<(String, haider_protocol::ids::ArtifactRef)>()
        + captures
            .iter()
            .map(|(handle, artifact)| handle.capacity() + artifact.0.capacity())
            .sum::<usize>();
    eprintln!(
        "100k capture cache: {} handles, <= {heap_bytes} estimated heap bytes, elapsed {:?}",
        captures.len(),
        started.elapsed()
    );
    assert!(heap_bytes < 64 * 1024, "capture cache grew: {heap_bytes}");
    drop(sessions);
    assert!(
        registry
            .capture(&session, &format!("capture:effect-{:032x}", 0))
            .is_none()
    );
    assert!(
        registry
            .capture(&session, &format!("capture:effect-{:032x}", 99_999))
            .is_some()
    );
}

#[tokio::test]
async fn session_join_drains_cleanup_registered_by_a_joined_producer() {
    let registry = Arc::new(TaskRegistry::default());
    let session = SessionId::new("cleanup-cohorts");
    let (release_producer, producer_gate) = tokio::sync::oneshot::channel();
    let (release_cleanup, cleanup_gate) = tokio::sync::oneshot::channel();
    let (cleanup_registered, registered) = tokio::sync::oneshot::channel();
    let producer_registry = Arc::clone(&registry);
    let producer_session = session.clone();
    registry.track_pipeline(
        &session,
        tokio::spawn(async move {
            producer_gate.await.expect("release producer");
            producer_registry.track_pipeline(
                &producer_session,
                tokio::spawn(async move {
                    cleanup_gate.await.expect("release actual cleanup");
                }),
            );
            cleanup_registered.send(()).expect("cleanup registered");
        }),
    );
    let join = registry.join_session(&session);
    tokio::pin!(join);
    assert!(futures_util::poll!(&mut join).is_pending());
    assert!(registry.pipeline_lock().sessions.contains_key(&session));
    release_producer
        .send(())
        .expect("produce cleanup during join");
    registered.await.expect("registered next cohort");
    assert!(
        futures_util::poll!(&mut join).is_pending(),
        "the next cohort must also be joined"
    );
    release_cleanup.send(()).expect("finish cleanup");
    join.await.expect("all cohorts joined");
    assert!(!registry.pipeline_lock().sessions.contains_key(&session));
}

#[test]
fn started_command_summary_keeps_identity_tail_and_machine_marker() {
    let command = format!(
        "cargo test --locked {} -- final-diagnostic",
        "very-long-argument ".repeat(200)
    );
    let first = bounded_task_command(&command);
    let second = bounded_task_command(&command);
    assert_eq!(first, second);
    assert!(first.len() <= TASK_COMMAND_SUMMARY_BYTES);
    assert!(first.starts_with("cargo test --locked"));
    assert!(first.ends_with(" -- final-diagnostic"));
    assert!(first.contains("\"haider_elision_v1\""));
    assert!(first.contains("\"scope\":\"background_task_command\""));
}

fn running_entry(task: &TaskId, output: SharedTaskOutput) -> TaskEntry {
    TaskEntry {
        task: task.clone(),
        name: "buffer-test".into(),
        command: String::new(),
        pid: 1,
        started_at_ms: 1,
        state: TaskLiveState::Running,
        run_id: RunId::new("buffer-test-run"),
        branch_id: None,
        agent_id: None,
        output: Some(output),
        kill: None,
        terminal_fact: None,
    }
}

#[tokio::test]
async fn completed_cas_output_is_evicted_and_paged_through_the_facade() {
    let profile = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let facade = TaskFacade::new(hub.clone());
    let registry = hub.task_registry();
    let session = SessionId::new("buffer-test-session");
    let task = TaskId::new("buffer-test-task");
    assert!(registry.begin_adoption(&session));
    let output = shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES);
    lock_task_output(&output).append(b"abcdef");
    let live_buffer = Arc::downgrade(&output);
    registry.insert(&session, running_entry(&task, Arc::clone(&output)));
    drop(output);
    let live_page = facade
        .task_output(&session, task.as_str(), Some(2))
        .await
        .expect("live task output page");
    let live_preview: serde_json::Value =
        serde_json::from_str(&live_page.preview).expect("live task output preview");

    facade
        .complete_task(
            &session,
            &task,
            BackgroundExitStatus {
                exit_code: Some(0),
                signal: None,
                killed: false,
                fault: None,
                workspace_mutation: None,
            },
        )
        .await;

    assert!(live_buffer.upgrade().is_none());
    let entry = registry
        .get(&session, &task)
        .expect("completed task remains projected");
    assert!(entry.output.is_none());
    assert!(matches!(entry.state, TaskLiveState::Terminal(_)));
    assert!(
        entry
            .terminal_fact
            .as_ref()
            .and_then(|fact| fact.artifact.as_ref())
            .is_some()
    );

    let page = facade
        .task_output(&session, task.as_str(), Some(2))
        .await
        .expect("CAS-backed task output page");
    let preview: serde_json::Value =
        serde_json::from_str(&page.preview).expect("task output preview");
    assert_eq!(preview["chunk"], live_preview["chunk"]);
    assert_eq!(preview["next_cursor"], live_preview["next_cursor"]);
    assert_eq!(preview["exhausted"], live_preview["exhausted"]);
    assert_eq!(preview["chunk"], "cdef");
    assert_eq!(preview["next_cursor"], 6);
    assert_eq!(preview["exhausted"], true);
    assert!(page.artifact.is_some());

    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[test]
fn cas_pages_preserve_live_buffer_bytes_and_offsets() {
    let output = shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES);
    lock_task_output(&output).append(b"abcdef");
    for cursor in [0, 2, 5, 6, 20] {
        let (live_bytes, live_next) = lock_task_output(&output).read_from(cursor, 2);
        let (cas_bytes, cas_next, exhausted) = read_task_output_page(b"abcdef", cursor, 2);
        assert_eq!(cas_bytes, live_bytes);
        assert_eq!(cas_next, live_next);
        assert_eq!(exhausted, live_next >= 6);
    }
}

#[test]
fn running_output_is_untouched_before_cas_staging() {
    let registry = TaskRegistry::default();
    let session = SessionId::new("live-buffer-test-session");
    let task = TaskId::new("live-buffer-test-task");
    let output = shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES);
    lock_task_output(&output).append(b"in-flight");
    registry.insert(&session, running_entry(&task, Arc::clone(&output)));

    let entry = registry
        .get(&session, &task)
        .expect("running task remains projected");
    let output = entry.output.as_ref().expect("running output remains live");
    assert_eq!(lock_task_output(output).retained(), b"in-flight");
    assert_eq!(entry.state, TaskLiveState::Running);
    assert!(entry.terminal_fact.is_none());
}

#[test]
fn durable_staging_keeps_running_tasks_killable() {
    let registry = TaskRegistry::default();
    let session = SessionId::new("killable-stage-session");
    let task = TaskId::new("killable-stage-task");
    let output = shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES);
    let (kill, _kill_signal) = task_kill_channel();
    let mut entry = running_entry(&task, output);
    entry.kill = Some(kill);
    registry.insert(&session, entry);
    let fact = TaskCompleted {
        completion_consumer: None,
        task: task.clone(),
        name: "buffer-test".into(),
        state: TaskTerminalState::Completed { exit_code: Some(0) },
        elapsed_ms: 1,
        output_bytes: 6,
        output_sha256: None,
        tail: "abcdef".into(),
        output_digest: None,
        output_digest_complete: false,
        artifact: Some(haider_protocol::ids::ArtifactRef::new("blake3:buffer-test")),
        full_output_unavailable: false,
        truncated: false,
        delivery: TaskCompletionDelivery::DeliveredQueued,
        workspace_mutation: None,
    };

    registry.stage_durable_output(&session, &task, &fact);

    let entry = registry
        .get(&session, &task)
        .expect("staged task remains projected");
    assert_eq!(entry.state, TaskLiveState::Running);
    assert!(entry.output.is_none());
    assert!(entry.kill.is_some());
}

#[tokio::test]
async fn task_ownership_reads_named_starts_while_recovery_is_pending() {
    let profile = tempfile::tempdir().expect("ownership profile");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let facade = TaskFacade::new(hub.clone());
    let registry = hub.task_registry();
    let session = SessionId::new("task-owner");
    let other = SessionId::new("other-task-owner");
    for owner in [&session, &other] {
        hub.create_internal_session(haider_core::SessionCreateCommand {
            resolved_model: None,
            command_id: format!("{owner}-create"),
            request_digest: format!("{owner}-digest"),
            request_json: "{}".into(),
            session_id: owner.clone(),
            cwd: profile.path().to_string_lossy().into_owned(),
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
            event_id: EventId::new(format!("{owner}-created")),
            device_id: hub.device_id(),
        })
        .await
        .expect("durable session");
        assert!(registry.begin_adoption(owner));
    }
    let run = RunId::new("task-owner-run");
    for (owner, name, started, completed) in [
        (&session, "live", true, false),
        (&session, "terminal", true, true),
        (&other, "foreign", true, true),
        (&session, "no-start", false, true),
    ] {
        let task = TaskId::new(name);
        let mut facts = Vec::new();
        if started {
            facts.push(
                TaskStarted {
                    task: task.clone(),
                    name: name.into(),
                    command: "fixture".into(),
                    pid: i32::MAX,
                    started_at_ms: 1,
                }
                .to_payload_value()
                .expect("start payload"),
            );
        }
        if completed {
            facts.push(
                TaskCompleted {
                    completion_consumer: None,
                    task,
                    name: name.into(),
                    state: TaskTerminalState::Completed { exit_code: Some(0) },
                    elapsed_ms: 1,
                    output_bytes: 0,
                    output_sha256: None,
                    tail: String::new(),
                    output_digest: None,
                    output_digest_complete: false,
                    artifact: None,
                    full_output_unavailable: false,
                    truncated: false,
                    delivery: TaskCompletionDelivery::DeliveredQueued,
                    workspace_mutation: None,
                }
                .to_payload_value()
                .expect("completion payload"),
            );
        }
        let mut envelopes = facts
            .into_iter()
            .enumerate()
            .map(|(index, payload)| {
                facade.task_fact_envelope(
                    owner,
                    &run,
                    None,
                    None,
                    &format!("ownership-{name}-{index}"),
                    payload,
                    PromptRender::Omit,
                )
            })
            .collect::<Vec<_>>();
        hub.append(&mut envelopes)
            .await
            .expect("durable task facts");
    }
    for (name, expected) in [
        ("live", true),
        ("terminal", true),
        ("foreign", false),
        ("no-start", false),
        ("missing", false),
    ] {
        let task = TaskId::new(name);
        assert!(registry.get(&session, &task).is_none());
        assert_eq!(
            facade.owns_task(&session, &task).await.expect("ownership"),
            expected,
            "named task {name} while recovery is pending"
        );
        assert!(registry.get(&session, &task).is_none());
    }
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

#[tokio::test]
async fn toolshape_task_output_original_hash_survives_completion_eviction_and_adoption() {
    let profile = tempfile::tempdir().expect("profile");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let facade = TaskFacade::new(hub.clone());
    let registry = hub.task_registry();
    let session = SessionId::new("toolshape-task-session");
    hub.create_internal_session(haider_core::SessionCreateCommand {
        resolved_model: None,
        command_id: "toolshape-create-session".into(),
        request_digest: "toolshape-create-session-digest".into(),
        request_json: "{}".into(),
        session_id: session.clone(),
        cwd: profile.path().to_string_lossy().into_owned(),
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
        event_id: EventId::new("toolshape-session-created"),
        device_id: hub.device_id(),
    })
    .await
    .expect("durable session");
    let task = TaskId::new("toolshape-task");
    let output = shared_task_output(8, 4);
    let original = b"original\0\xff-stream-beyond-retention-tail";
    lock_task_output(&output).append(original);
    let live_buffer = Arc::downgrade(&output);
    assert!(registry.begin_adoption(&session));
    let entry = running_entry(&task, Arc::clone(&output));
    let mut started = [facade.task_fact_envelope(
        &session,
        &entry.run_id,
        None,
        None,
        "toolshape-task-started",
        TaskStarted {
            task: task.clone(),
            name: entry.name.clone(),
            command: "fixture".into(),
            pid: entry.pid,
            started_at_ms: entry.started_at_ms,
        }
        .to_payload_value()
        .expect("start payload"),
        PromptRender::Omit,
    )];
    hub.append(&mut started).await.expect("durable start");
    registry.insert(&session, entry);
    drop(output);
    let mut live = Vec::new();
    for cursor in [None, Some(0), Some(8)] {
        let result = facade
            .task_output(&session, task.as_str(), cursor)
            .await
            .expect("live output");
        let marker = result.truncation.as_ref().expect("live provenance");
        assert_eq!(marker.original_bytes, original.len() as u64);
        assert_eq!(
            marker.sha256,
            "01a8c9fc3f120663a00ea7d97b30d8a701ad198800bf3e4b0bfca2794bb0a5a4"
        );
        assert_eq!(marker.payload_bytes, result.payload_text().len() as u64);
        assert!(result.preview.ends_with(&marker.marker()));
        live.push(result);
    }
    facade
        .complete_task(
            &session,
            &task,
            BackgroundExitStatus {
                exit_code: Some(0),
                signal: None,
                killed: false,
                fault: None,
                workspace_mutation: None,
            },
        )
        .await;
    assert!(live_buffer.upgrade().is_none());
    let completed = facade
        .hub
        .task_terminal_facts(&session, &task)
        .await
        .expect("durable completed facts")
        .into_iter()
        .find_map(
            |envelope| match TaskEventPayload::from_payload_value(&envelope.payload) {
                Some(TaskEventPayload::TaskCompleted(completed)) => Some(completed),
                _ => None,
            },
        )
        .expect("completion journaled");
    assert_eq!(
        completed.output_sha256.as_deref(),
        Some("01a8c9fc3f120663a00ea7d97b30d8a701ad198800bf3e4b0bfca2794bb0a5a4")
    );
    assert_eq!(completed.output_bytes, original.len() as u64);
    assert!(completed.truncated);
    let mut terminal = Vec::new();
    for (cursor, live) in [None, Some(0), Some(8)].into_iter().zip(live) {
        let result = facade
            .task_output(&session, task.as_str(), cursor)
            .await
            .expect("terminal output");
        assert_eq!(
            result
                .truncation
                .as_ref()
                .expect("terminal provenance")
                .sha256,
            live.truncation.as_ref().expect("live provenance").sha256
        );
        let mut before: serde_json::Value =
            serde_json::from_str(live.payload_text()).expect("live JSON");
        let mut after: serde_json::Value =
            serde_json::from_str(result.payload_text()).expect("terminal JSON");
        before.as_object_mut().expect("live object").remove("state");
        after
            .as_object_mut()
            .expect("terminal object")
            .remove("state");
        // 972-ax-digest: completion also DELIVERS the digest on the
        // no-cursor status read (null while running, the reduced view once
        // terminal); cursor pages carry no digest in either state.
        let live_digest = before
            .as_object_mut()
            .expect("live object")
            .remove("digest");
        let terminal_digest = after
            .as_object_mut()
            .expect("terminal object")
            .remove("digest");
        match (&live_digest, &terminal_digest) {
            (Some(serde_json::Value::Null), Some(serde_json::Value::String(_))) | (None, None) => {}
            transition => panic!("the digest arrives exactly at completion: {transition:?}"),
        }
        assert_eq!(
            before, after,
            "only lifecycle state and the arriving digest change at completion"
        );
        terminal.push(result);
    }
    registry.remove_session(&session);
    // Hold the exact recovery state between claiming adoption and restoring
    // this completed entry. A concurrent monitor request must still accept
    // the owned durable handle, rather than mistake an empty cache for denial.
    assert!(registry.begin_adoption(&session));
    assert!(registry.get(&session, &task).is_none());
    hub.inner_monitor().activate(hub.downgrade());
    let receipt = hub
        .inner_monitor()
        .client_register(
            &hub,
            crate::monitor::MonitorClientRegistrationRequest {
                command_id: haider_rpc::CommandId::new("completed-task-monitor"),
                session_id: session.clone(),
                worker_generation: hub.worker_generation(),
                source: haider_rpc::MonitorSourceWire::Task {
                    task_id: task.to_string(),
                },
                filter: Some(haider_rpc::MonitorFilterWire {
                    field: haider_rpc::MonitorFilterFieldWire::Payload,
                    operator: haider_rpc::MonitorFilterOperatorWire::Contains,
                    value: "NEVER_MATCH_RECOVERY_TEST".into(),
                    case_sensitive: true,
                }),
                action: haider_rpc::MonitorActionWire {
                    report: true,
                    follow_up: None,
                },
                occurrence: haider_rpc::MonitorOccurrenceWire::Once,
                lifetime: haider_rpc::MonitorLifetimeWire::Session,
            },
        )
        .await;
    assert!(
        matches!(
            receipt.outcome,
            haider_rpc::MonitorRegisterOutcomeWire::Registered { .. }
        ),
        "completed owned task during adoption: {receipt:?}"
    );
    registry.remove_session(&session);
    for (cursor, expected) in [None, Some(0), Some(8)].into_iter().zip(terminal) {
        assert_eq!(
            facade
                .task_output(&session, task.as_str(), cursor)
                .await
                .expect("readopted output"),
            expected
        );
    }
    let mut legacy_json = completed.to_payload_value().expect("completed JSON");
    legacy_json
        .as_object_mut()
        .expect("completed object")
        .remove("output_sha256");
    let legacy = TaskEventPayload::from_payload_value(&legacy_json).expect("legacy task decode");
    let TaskEventPayload::TaskCompleted(legacy) = legacy else {
        panic!("completion variant")
    };
    assert!(legacy.output_sha256.is_none());
    registry.set_terminal(&session, &task, legacy.state.clone(), legacy);
    let legacy_output = facade
        .task_output(&session, task.as_str(), None)
        .await
        .expect("legacy output");
    assert!(legacy_output.truncated);
    assert!(
        legacy_output.truncation.is_none(),
        "unknown original hash must not be fabricated"
    );
    assert!(serde_json::from_str::<serde_json::Value>(&legacy_output.preview).is_ok());
    hub.shutdown().await.expect("hub shutdown");
    store.close().await.expect("store close");
}

/// Stop generations survive coalesced notifications without poisoning later
/// admissions. A full hub close remains a permanent admission fence.
#[test]
fn autobackground_stop_generation_fences_coalesced_and_sealed_admission() {
    let registry = TaskRegistry::default();
    let session = SessionId::new("stop-generation-admission");
    let _ = registry
        .lock()
        .insert(session.clone(), SessionTasks::default());
    let before_stop = registry.shutdown.borrow().generation;
    // Neither pending registration needs to have polled an earlier stop.
    let _ = registry.stop_current_generation();
    let _ = registry.stop_current_generation();
    let after_stop = registry.shutdown.borrow().generation;
    let output = shared_task_output(16, 16);
    let assert_admission = |label: &str, generation, cancelled| {
        for foreground in [false, true] {
            let task = TaskId::new(format!("{label}-{foreground}"));
            let (kill, signal) = task_kill_channel();
            let mut entry = running_entry(&task, Arc::clone(&output));
            entry.kill = Some(kill);
            if foreground {
                assert!(registry.insert_foreground(&session, entry, generation));
            } else {
                registry.insert_at_generation(&session, entry, generation);
            }
            assert_eq!(
                *signal.borrow(),
                cancelled,
                "{label}: foreground={foreground} must respect its admission cohort"
            );
        }
    };
    assert_admission("late", before_stop, true);
    assert_admission("fresh", after_stop, false);
    registry.close_admission();
    // A subsequent cohort stop must never reopen a fully closed hub.
    let _ = registry.stop_current_generation();
    let after_close = registry.shutdown.borrow().generation;
    assert_admission("sealed", after_close, true);
}

#[tokio::test]
async fn autobackground_full_shutdown_expired_budget_cannot_report_graceful() {
    let registry = TaskRegistry::default();
    let force_stop = AtomicBool::new(false);
    let expired = tokio::time::Instant::now() - Duration::from_millis(1);
    let outcome = registry
        .close_pipelines(&force_stop, expired)
        .await
        .expect("close");
    assert_eq!(outcome, TaskPipelineDrain::Forced);
    assert!(
        force_stop.load(Ordering::Acquire),
        "expired grace raises the store fence"
    );
}

/// Eviction during an active serialized recovery cannot erase a named start.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_start_evicted_during_recovery_keeps_durable_ownership() {
    let fixture =
        crate::tasks_adoption_tests::RecoveryFixture::new("evicted-during-recovery").await;
    let task = TaskId::new("evicted-named-start");
    let registry = fixture.hub.task_registry();
    let entry = running_entry(&task, shared_task_output(0, 0));
    let mut facts = [fixture.facade.task_fact_envelope(
        &fixture.session,
        &entry.run_id,
        None,
        None,
        "evicted-named-start-fact",
        TaskStarted {
            task: task.clone(),
            name: entry.name.clone(),
            command: "fixture".into(),
            pid: 999_999_991,
            started_at_ms: 1,
        }
        .to_payload_value()
        .expect("started payload"),
        PromptRender::Omit,
    )];
    fixture
        .hub
        .append(&mut facts)
        .await
        .expect("named durable start");
    registry.insert(&fixture.session, entry);
    assert!(registry.get(&fixture.session, &task).is_some());
    registry
        .lock()
        .get_mut(&fixture.session)
        .expect("projection")
        .tasks
        .remove(&task);
    assert!(registry.get(&fixture.session, &task).is_none());
    let owned = tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        fixture.facade.owns_task(&fixture.session, &task),
    )
    .await;
    let missing = fixture
        .facade
        .owns_task(&fixture.session, &TaskId::new("missing-start"))
        .await;
    fixture.finish().await;
    assert!(
        owned
            .expect("ownership stays responsive during recovery")
            .expect("ownership")
    );
    assert!(!missing.expect("missing start remains unowned"));
}
