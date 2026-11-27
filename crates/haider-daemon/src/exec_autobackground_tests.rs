//! Class: an omitted wall never ends a productive local command.
#![allow(clippy::expect_used)]

use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::tasks::{TEST_OBSERVATION, TaskFacade};
use crate::tasks_runtime_tests::{
    create_task_session, dispatch, pgid_dead, prepare_tool_run, read_all, started_fact,
    task_dispatcher, task_dispatcher_with_grant, task_dispatcher_with_grant_and_deadline,
    task_facts, wait_for_completed, wait_for_pgid_death, workspace,
};
use haider_core::{CancelToken, SqliteStoreHandle, ToolDispatchResult, ToolDispatcher};
use haider_protocol::envelope::PromptRender;
use haider_protocol::ids::{ItemId, RunId, SessionId, TaskId};
use haider_protocol::state::RunState;
use haider_protocol::task::{TaskCompletionDelivery, TaskEventPayload, TaskTerminalState};
use haider_protocol::{DeliveryMode, EventPayload};
use sha2::Digest;
use std::sync::Arc;
use tokio::time::{Duration, timeout};

async fn fixture(
    label: &str,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    SqliteStoreHandle,
    SessionHub,
    SessionId,
    RunId,
    Arc<dyn ToolDispatcher>,
) {
    let profile = tempfile::tempdir().expect("profile");
    let (workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, label, &cwd).await;
    let run = RunId::new(format!("{label}-run"));
    prepare_tool_run(&hub, &session, &run, label).await;
    let dispatcher = task_dispatcher(&hub, &session, &cwd, label, &run).await;
    (profile, workspace, store, hub, session, run, dispatcher)
}

#[tokio::test]
async fn autobackground_same_process_preserves_output_and_nonzero_exit_after_turn_close() {
    let (_profile, workspace, store, hub, session, run, dispatcher) = fixture("auto-output").await;
    let receipt = TEST_OBSERVATION.scope(Duration::from_millis(100), dispatch(&dispatcher, &run,
        "auto-output-call", "process_exec", serde_json::json!({"command":
            "printf 'once\n' >> launches; printf 'before\n'; while [ ! -f finish ]; do sleep 0.01; done; printf 'after\n'; exit 7"}))).await;
    assert_eq!(receipt["status"], "still_running");
    assert!(
        receipt["output_bytes"]
            .as_u64()
            .expect("captured-byte count")
            <= 7,
        "the receipt cannot count output beyond the unreleased before\n prefix"
    );
    let task = TaskId::new(receipt["task_id"].as_str().expect("task id"));
    let (_, started) = started_fact(&read_all(&store, &session).await, &task).expect("started");
    assert!(!pgid_dead(started.pid));
    dispatcher
        .close()
        .await
        .expect("turn close must release its task");
    assert!(
        !pgid_dead(started.pid),
        "handoff/turn-close cannot kill the leader"
    );
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("launches")).expect("launch count"),
        "once\n"
    );
    assert_eq!(
        completed.state,
        TaskTerminalState::Failed {
            reason: "process exited with code 7".into()
        }
    );
    let output = TaskFacade::new(hub.clone())
        .task_output(&session, task.as_str(), Some(0))
        .await
        .expect("page");
    let page: serde_json::Value = serde_json::from_str(&output.preview).expect("page JSON");
    assert_eq!(page["chunk"], "before\nafter\n");
    assert_eq!(completed.output_bytes, 13);
    assert_eq!(
        completed.output_sha256,
        Some(format!("{:x}", sha2::Sha256::digest(b"before\nafter\n")))
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn autobackground_reused_call_id_keeps_each_original_execution_reachable() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-call-alias").await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let command = r#"printf '%s\n' "$$" >> launches; printf '%s-before\n' "$$"; while [ ! -f "finish-$$" ]; do sleep 0.01; done; printf '%s-after\n' "$$""#;
        let receipt = TEST_OBSERVATION
            .scope(
                Duration::from_millis(25),
                dispatch(
                    &dispatcher,
                    &run,
                    "reused-provider-call",
                    "process_exec",
                    serde_json::json!({"command":command}),
                ),
            )
            .await;
        assert_eq!(receipt["status"], "still_running");
        tasks.push(TaskId::new(receipt["task_id"].as_str().expect("task")));
    }
    assert_ne!(
        tasks[0], tasks[1],
        "each execution needs its own task identity"
    );
    assert_eq!(hub.task_registry().running_count(&session), 2);
    let facts = read_all(&store, &session).await;
    let first = started_fact(&facts, &tasks[0]).expect("first started").1;
    let second = started_fact(&facts, &tasks[1]).expect("second started").1;
    assert_ne!(first.pid, second.pid);
    assert!(!pgid_dead(first.pid) && !pgid_dead(second.pid));
    dispatcher.close().await.expect("turn close");
    for task in &tasks {
        let pid = started_fact(&facts, task).expect("original leader").1.pid;
        std::fs::write(workspace.path().join(format!("finish-{pid}")), b"done")
            .expect("release original command");
        let (_, completed) = wait_for_completed(&hub, &store, &session, task).await;
        assert_eq!(
            completed.state,
            TaskTerminalState::Completed { exit_code: Some(0) }
        );
        let page = TaskFacade::new(hub.clone())
            .task_output(&session, task.as_str(), Some(0))
            .await
            .expect("each task remains readable");
        let page: serde_json::Value = serde_json::from_str(&page.preview).expect("page");
        assert_eq!(page["chunk"], format!("{pid}-before\n{pid}-after\n"));
    }
    let launches = std::fs::read_to_string(workspace.path().join("launches")).expect("launches");
    let mut pids = launches
        .lines()
        .map(|line| line.parse::<i32>().expect("pid"))
        .collect::<Vec<_>>();
    pids.sort_unstable();
    let mut expected = vec![first.pid, second.pid];
    expected.sort_unstable();
    assert_eq!(pids, expected, "one launch for each requested execution");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn autobackground_post_transfer_output_uses_bounded_task_retention_without_kill() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-output-cap").await;
    // Keep lines below the redactor's per-line bound while exceeding both
    // foreground and task-retention bounds with exactly 2 MiB of safe data.
    let command = r#"printf 'before\n'; while [ ! -f finish ]; do sleep 0.01; done; awk 'BEGIN { for(i=0;i<2048;i++) { for(j=0;j<1023;j++) printf "x"; printf "\n" } }'; printf '\nafter\n'"#;
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(25),
            dispatch(
                &dispatcher,
                &run,
                "auto-output-cap-call",
                "process_exec",
                serde_json::json!({"command": command}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    dispatcher.close().await.expect("turn closed");
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    assert_eq!(completed.output_bytes, 2 * 1024 * 1024 + 14);
    assert!(completed.truncated);
    assert!(completed.tail.ends_with("\nafter\n"));
    assert!(!completed.output_digest_complete);
    let page = TaskFacade::new(hub.clone())
        .task_output(&session, task.as_str(), Some(0))
        .await
        .expect("bounded page");
    assert!(page.truncated);
    let truncation = page
        .truncation
        .as_ref()
        .expect("typed truncation provenance");
    assert_eq!(truncation.original_bytes, completed.output_bytes);
    assert_eq!(Some(&truncation.sha256), completed.output_sha256.as_ref());
    assert!(page.preview.ends_with(&truncation.marker()));
    let page: serde_json::Value = serde_json::from_str(page.payload_text()).expect("page JSON");
    let chunk = page["chunk"].as_str().expect("chunk");
    assert!(chunk.starts_with("before\n"));
    assert!(chunk.len() <= 8 * 1024);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_task_cancel_retains_final_term_handler_output() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-cancel-output").await;
    let receipt = TEST_OBSERVATION.scope(Duration::from_millis(25), dispatch(&dispatcher, &run,
        "auto-cancel-output-call", "process_exec", serde_json::json!({"command":
            r#"exec 3>&2; trap 'printf final-cancel; printf "stderr-final\n" >&3; exit 0' TERM; printf before; printf 'stderr-ready\n' >&2; exec 2>/dev/null; touch ready; while :; do sleep 1; done"#}))).await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    timeout(Duration::from_secs(5), async {
        while !workspace.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TERM handler installed");
    dispatch(
        &dispatcher,
        &run,
        "auto-cancel-output-kill",
        "task_kill",
        serde_json::json!({"task_id":task}),
    )
    .await;
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(completed.state, TaskTerminalState::Killed);
    let signal = read_all(&store, &session)
        .await
        .into_iter()
        .find_map(|envelope| match envelope.payload.decode_event() {
            Ok(EventPayload::ProcessSignalRecorded(signal))
                if signal.call_id == "auto-cancel-output-call" =>
            {
                Some(signal)
            }
            _ => None,
        })
        .expect("original canceled process signal");
    assert_eq!(
        signal.exit_code,
        Some(0),
        "the handler's real zero exit is preserved alongside the killed task state"
    );
    // Both pipes have known bytes before and after cancel. Preserve stderr
    // on fd 3 while suppressing incidental, shell-specific job diagnostics.
    // Complete stderr lines may precede unfinished stdout in the capture.
    let expected_stdout = "beforefinal-cancel";
    let stderr_before = "stderr-ready\n";
    let stderr_after = "stderr-final\n";
    let expected_bytes =
        u64::try_from(expected_stdout.len() + stderr_before.len() + stderr_after.len())
            .expect("short output");
    assert_eq!(
        completed.output_bytes, expected_bytes,
        "complete output byte count; tail={:?}",
        completed.tail
    );
    let facade = TaskFacade::new(hub.clone());
    let mut cursor = 0;
    let mut full = String::new();
    loop {
        let output = facade
            .task_output(&session, task.as_str(), Some(cursor))
            .await
            .expect("page");
        assert!(
            !output.truncated,
            "this short output must be retained in full"
        );
        let page: serde_json::Value = serde_json::from_str(&output.preview).expect("page JSON");
        let chunk = page["chunk"].as_str().expect("chunk");
        let next = page["next_cursor"].as_u64().expect("next cursor");
        assert_eq!(next, cursor + chunk.len() as u64, "contiguous output pages");
        assert!(next <= expected_bytes, "pages cannot exceed produced bytes");
        full.push_str(chunk);
        if page["exhausted"].as_bool().expect("exhausted") {
            break;
        }
        assert!(next > cursor, "an unfinished page must advance");
        cursor = next;
    }
    for line in [stderr_before, stderr_after] {
        assert_eq!(
            full.matches(line).count(),
            1,
            "stderr is complete and appears once: {full:?}"
        );
    }
    assert!(
        full.find(stderr_before).expect("stderr before cancel")
            < full.find(stderr_after).expect("stderr after cancel"),
        "stderr stays ordered across cancel: {full:?}"
    );
    let stdout = full
        .replacen(stderr_before, "", 1)
        .replacen(stderr_after, "", 1);
    assert_eq!(
        stdout, expected_stdout,
        "stdout is complete, ordered, and appears once: {full:?}"
    );
    assert!(!completed.truncated);
    assert_eq!(completed.output_bytes, full.len() as u64);
    assert_eq!(completed.tail, full);
    assert_eq!(
        completed.output_sha256,
        Some(format!("{:x}", sha2::Sha256::digest(full.as_bytes())))
    );
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_explicit_run_wall_keeps_foreground_cancellation_ownership() {
    let (_profile, workspace, store, hub, session, run, initial) = fixture("auto-run-wall").await;
    initial.close().await.expect("close unused dispatcher");
    drop(initial);
    let cwd = hub
        .session_metadata(&session)
        .await
        .expect("metadata")
        .expect("session")
        .cwd;
    let dispatcher = task_dispatcher_with_grant_and_deadline(
        &hub,
        &session,
        &cwd,
        "auto-run-wall",
        &run,
        None,
        Some(tokio::time::Instant::now() + Duration::from_secs(30)),
    )
    .await;
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    let started = workspace.path().join("run-wall-started");
    let spawn_marker = started.clone();
    let owner = tokio::spawn(async move {
        // The caller owns the explicit deadline. Signal its cancellation
        // after spawn and several observation windows, rather than expiring
        // during unrelated permission/store setup on a loaded host.
        let spawned = timeout(haider_platform::TEST_WAIT_TIMEOUT, async move {
            while !spawn_marker.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;
        stop.cancel();
        spawned.is_ok()
    });
    let response = TEST_OBSERVATION
        .scope(
            Duration::from_millis(25),
            dispatcher.execute(
                &run,
                &ItemId::new("auto-run-wall-item"),
                "auto-run-wall-call",
                "process_exec",
                serde_json::json!({"command":"printf started > run-wall-started; sleep 30; printf late > late"}),
                &cancel,
            ),
        )
        .await
        .expect("dispatch");
    let spawned = owner.await.expect("owner deadline cancellation");
    let ToolDispatchResult::Completed(response) = response else {
        panic!("process result")
    };
    assert!(
        spawned && started.is_file(),
        "the cancellation probe must exercise a spawned command: {}",
        response.preview
    );
    assert_eq!(
        response.status,
        haider_protocol::tool::ToolResultStatus::Cancelled,
        "foreground cancellation response: {}",
        response.preview
    );
    assert!(!workspace.path().join("late").exists());
    assert!(task_facts(&read_all(&store, &session).await).is_empty());
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_timeout_ms_remains_typed_hard_wall() {
    let (_profile, _workspace, store, hub, session, run, dispatcher) =
        fixture("auto-timeout").await;
    let result = TEST_OBSERVATION
        .scope(
            Duration::from_millis(10),
            dispatch(
                &dispatcher,
                &run,
                "auto-timeout-call",
                "process_exec",
                serde_json::json!({"command":"sleep 30", "timeout_ms":100}),
            ),
        )
        .await;
    assert_eq!(result["status"], "failed");
    assert_eq!(result["limit_reached"], "wall_timeout");
    assert!(result.get("task_id").is_none());
    assert!(task_facts(&read_all(&store, &session).await).is_empty());
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_script_process_obeys_explicit_owner_wall() {
    let (_profile, workspace, store, hub, session, run, dispatcher) = fixture("auto-script").await;
    let response = TEST_OBSERVATION.scope(
        Duration::from_millis(10),
        crate::tasks::SCRIPT_PROCESS.scope(
            (),
            dispatch(
                &dispatcher,
                &run,
                "auto-script-call",
                "process_exec",
                serde_json::json!({"command":"sleep 0.2; printf governed"}),
            ),
        ),
    );
    let result = response.await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["exit_code"], 0);
    assert!(task_facts(&read_all(&store, &session).await).is_empty());
    assert!(workspace.path().exists());
    assert_eq!(
        haider_protocol::orchestration::OrchestrationLimitsV1::default().script_wall_ms,
        None
    );
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_task_kill_sweeps_children_and_session_delete_fences_task() {
    let (_profile, workspace, store, hub, session, run, dispatcher) = fixture("auto-kill").await;
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(150),
            dispatch(
                &dispatcher,
                &run,
                "auto-kill-call",
                "process_exec",
                serde_json::json!({"command":
            "sleep 30 & echo $! > child.pid; wait"}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    let (_, started) = started_fact(&read_all(&store, &session).await, &task).expect("started");
    let child: i32 = std::fs::read_to_string(workspace.path().join("child.pid"))
        .expect("child")
        .trim()
        .parse()
        .expect("pid");
    let killed = dispatch(
        &dispatcher,
        &run,
        "auto-kill-stop",
        "task_kill",
        serde_json::json!({"task_id":task}),
    )
    .await;
    assert_eq!(killed["status"], "killed");
    wait_for_pgid_death(started.pid).await;
    assert!(
        !std::process::Command::new("/bin/kill")
            .args(["-0", &child.to_string()])
            .status()
            .expect("probe child")
            .success(),
        "child must die with its group"
    );
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(50),
            dispatch(
                &dispatcher,
                &run,
                "auto-delete-call",
                "process_exec",
                serde_json::json!({"command":"sleep 30"}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    let (_, started) = started_fact(&read_all(&store, &session).await, &task).expect("started");
    hub.fence_background_tasks(&session).await;
    hub.task_registry()
        .join_session(&session)
        .await
        .expect("drain");
    wait_for_pgid_death(started.pid).await;
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_twenty_conversions_are_tracked_and_shutdown_fenced() {
    let (_profile, _workspace, store, hub, session, run, dispatcher) = fixture("auto-twenty").await;
    let mut tasks = Vec::new();
    for n in 0..20 {
        let receipt = TEST_OBSERVATION
            .scope(
                Duration::from_millis(5),
                dispatch(
                    &dispatcher,
                    &run,
                    &format!("auto-twenty-{n}"),
                    "process_exec",
                    serde_json::json!({"command":"sleep 300"}),
                ),
            )
            .await;
        assert_eq!(receipt["status"], "still_running");
        tasks.push(TaskId::new(receipt["task_id"].as_str().expect("task")));
    }
    assert_eq!(hub.task_registry().running_count(&session), 20);
    assert_eq!(hub.task_registry().observe_tasks(&session).len(), 20);
    dispatcher.close().await.expect("close");
    assert_eq!(hub.task_registry().running_count(&session), 20);
    hub.begin_draining();
    hub.shutdown_background_tasks().await;
    for task in tasks {
        let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
        assert_eq!(completed.state, TaskTerminalState::Killed);
    }
    let signals = read_all(&store, &session)
        .await
        .into_iter()
        .filter(|envelope| {
            matches!(envelope.payload.decode_event(),
            Ok(EventPayload::ProcessSignalRecorded(signal))
                if signal.call_id.starts_with("auto-twenty-"))
        })
        .count();
    assert_eq!(signals, 20, "drain preserves every original process signal");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_test_run_uses_same_task_lifecycle_without_default_kill() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-test-run").await;
    let receipt = TEST_OBSERVATION.scope(Duration::from_millis(50), dispatch(&dispatcher, &run,
        "auto-test-call", "test_run", serde_json::json!({"command":
            "while [ ! -f finish ]; do sleep 0.01; done; printf 'test result: ok. 2 passed; 0 failed; 0 ignored\n'"}))).await;
    assert_eq!(receipt["status"], "still_running");
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_reservations_are_atomic_and_backpressure_keeps_foreground() {
    let (_profile, _workspace, store, hub, session, _run, dispatcher) =
        fixture("auto-capacity").await;
    let facade = TaskFacade::new(hub.clone());
    let mut reservations = Vec::new();
    for _ in 0..64 {
        reservations.push(
            facade
                .reserve_foreground(&session)
                .await
                .expect("reserve")
                .expect("capacity"),
        );
    }
    assert!(
        facade
            .reserve_foreground(&session)
            .await
            .expect("cap")
            .is_none()
    );
    reservations.pop();
    assert!(
        facade
            .reserve_foreground(&session)
            .await
            .expect("released")
            .is_some()
    );
    drop(reservations);
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_wait_observes_completion_and_expiry_never_kills() {
    let (_profile, workspace, store, hub, session, run, dispatcher) = fixture("auto-observe").await;
    let receipt = TEST_OBSERVATION.scope(Duration::from_millis(25), dispatch(&dispatcher, &run,
        "auto-observe-call", "process_exec", serde_json::json!({"command":"while [ ! -f finish ]; do sleep 0.01; done; printf observed"}))).await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    let output = dispatch(
        &dispatcher,
        &run,
        "auto-observe-first",
        "task_output",
        serde_json::json!({"task_id":task,"wait_ms":25}),
    )
    .await;
    assert_eq!(output["state"], "running");
    let (_, started) = started_fact(&read_all(&store, &session).await, &task).expect("started");
    assert!(!pgid_dead(started.pid), "expiry never kills");
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let output = dispatch(
        &dispatcher,
        &run,
        "auto-observe-final",
        "task_output",
        serde_json::json!({"task_id":task,"cursor":0,"wait_ms":5000}),
    )
    .await;
    assert_eq!(output["state"]["state"], "completed", "{output}");
    assert_eq!(output["chunk"], "observed");
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_main_stop_and_wait_cancellation_leave_transferred_task_alive() {
    let (_profile, workspace, store, hub, session, run, dispatcher) = fixture("auto-stop").await;
    let receipt = TEST_OBSERVATION.scope(Duration::from_millis(25), dispatch(&dispatcher, &run,
        "auto-stop-call", "process_exec", serde_json::json!({"command":"while [ ! -f finish ]; do sleep 0.01; done; printf survived"}))).await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    let (_, started) = started_fact(&read_all(&store, &session).await, &task).expect("started");
    let cancel = CancelToken::new();
    let observe_item = ItemId::new("auto-stop-observe");
    let observe = dispatcher.execute(
        &run,
        &observe_item,
        "auto-stop-observe",
        "task_output",
        serde_json::json!({"task_id":task, "wait_ms":5000}),
        &cancel,
    );
    let cancel_wait = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel.cancel();
    };
    let (response, _) = tokio::join!(observe, cancel_wait);
    let ToolDispatchResult::Completed(response) = response.expect("cancel observation") else {
        panic!("unexpected dispatch")
    };
    assert_eq!(
        response.status,
        haider_protocol::tool::ToolResultStatus::Cancelled
    );
    dispatcher.cancel().await.expect("main stop");
    assert!(
        !pgid_dead(started.pid),
        "a transferred task is independently owned"
    );
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_foreground_stop_cancels_before_transfer() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-foreground-stop").await;
    let cancel = CancelToken::new();
    let item = ItemId::new("auto-foreground-stop-item");
    let response = dispatcher.execute(
        &run,
        &item,
        "auto-foreground-stop-call",
        "process_exec",
        serde_json::json!({"command":"echo $$ > leader.pid; sleep 30; printf leaked > leaked"}),
        &cancel,
    );
    let stop = async {
        for _ in 0..100 {
            if workspace.path().join("leader.pid").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let (response, _) = tokio::join!(response, stop);
    let ToolDispatchResult::Completed(response) = response.expect("cancel result") else {
        panic!("unexpected dispatch")
    };
    assert_eq!(
        response.status,
        haider_protocol::tool::ToolResultStatus::Cancelled
    );
    assert!(!workspace.path().join("leaked").exists());
    assert!(task_facts(&read_all(&store, &session).await).is_empty());
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

/// Dropping a tool future at the durable registration boundary cannot abandon
/// its task. The registration cohort is independently owned and close-joined.
#[tokio::test]
async fn autobackground_caller_drop_during_registration_preserves_owned_completion() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-registration").await;
    let pause = crate::tasks::TransferPause {
        point: crate::tasks::TransferPausePoint::AfterStartedFact,
        process_id: Arc::new(std::sync::atomic::AtomicI32::new(0)),
        registered: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    };
    let worker_pause = pause.clone();
    let worker_dispatcher = Arc::clone(&dispatcher);
    let worker_run = run.clone();
    let caller = tokio::spawn(async move {
        crate::tasks::TEST_TRANSFER_PAUSE.scope(worker_pause,
            TEST_OBSERVATION.scope(Duration::from_millis(25), dispatch(&worker_dispatcher, &worker_run,
                "auto-registration-call", "process_exec", serde_json::json!({"command":
                    "printf 'once\n' >> starts; while [ ! -f finish ]; do sleep 0.01; done; printf done"})))).await
    });
    timeout(Duration::from_secs(5), pause.registered.notified())
        .await
        .expect("durable registration reached");
    let facts = task_facts(&read_all(&store, &session).await);
    let TaskEventPayload::TaskStarted(started) = &facts[0].1 else {
        panic!("started fact")
    };
    let task = started.task.clone();
    let pid = started.pid;
    caller.abort();
    assert!(caller.await.expect_err("caller dropped").is_cancelled());
    assert!(
        !pgid_dead(pid),
        "receipt waiter drop cannot kill the owned process"
    );
    pause.resume.notify_one();
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("starts")).expect("launch count"),
        "once\n"
    );
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

/// The deletion fence's durable scan covers the gap between TaskStarted and
/// live registry insertion; joining also drains the registration's child cohort.
#[tokio::test]
async fn autobackground_session_fence_during_registration_reaps_the_original_group() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-registration-fence").await;
    let pause = crate::tasks::TransferPause {
        point: crate::tasks::TransferPausePoint::AfterStartedFact,
        process_id: Arc::new(std::sync::atomic::AtomicI32::new(0)),
        registered: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    };
    let worker_pause = pause.clone();
    let worker_dispatcher = Arc::clone(&dispatcher);
    let caller = tokio::spawn(async move {
        crate::tasks::TEST_TRANSFER_PAUSE
            .scope(
                worker_pause,
                TEST_OBSERVATION.scope(
                    Duration::from_millis(25),
                    worker_dispatcher.execute(
                        &run,
                        &ItemId::new("auto-registration-fence-item"),
                        "auto-registration-fence-call",
                        "process_exec",
                        serde_json::json!({"command":
                    "printf 'once\n' >> starts; sleep 300; printf leaked > leaked"}),
                        &CancelToken::new(),
                    ),
                ),
            )
            .await
    });
    timeout(Duration::from_secs(5), pause.registered.notified())
        .await
        .expect("durable registration reached");
    let facts = task_facts(&read_all(&store, &session).await);
    let TaskEventPayload::TaskStarted(started) = &facts[0].1 else {
        panic!("started fact")
    };
    let pid = started.pid;
    assert!(!pgid_dead(pid));
    hub.fence_background_tasks(&session).await;
    pause.resume.notify_one();
    assert!(
        caller.await.expect("registration caller joins").is_err(),
        "removed session cannot accept a transfer receipt"
    );
    timeout(
        Duration::from_secs(10),
        hub.task_registry().join_session(&session),
    )
    .await
    .expect("registration and process cohorts settle")
    .expect("join");
    wait_for_pgid_death(pid).await;
    assert!(!workspace.path().join("leaked").exists());
    assert!(
        !hub.task_registry().has_session_projection(&session),
        "late registration cannot resurrect the deleted projection"
    );
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_shutdown_cancels_registration_before_live_entry() {
    let (_profile, _workspace, store, hub, session, run, dispatcher) =
        fixture("auto-registration-shutdown").await;
    let pause = crate::tasks::TransferPause {
        point: crate::tasks::TransferPausePoint::AfterStartedFact,
        process_id: Arc::new(std::sync::atomic::AtomicI32::new(0)),
        registered: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    };
    let worker_pause = pause.clone();
    let worker_dispatcher = Arc::clone(&dispatcher);
    let caller = tokio::spawn(async move {
        crate::tasks::TEST_TRANSFER_PAUSE
            .scope(
                worker_pause,
                TEST_OBSERVATION.scope(
                    Duration::from_millis(25),
                    dispatch(
                        &worker_dispatcher,
                        &run,
                        "auto-registration-shutdown-call",
                        "process_exec",
                        serde_json::json!({"command":
                    "sleep 300"}),
                    ),
                ),
            )
            .await
    });
    timeout(Duration::from_secs(5), pause.registered.notified())
        .await
        .expect("durable registration reached");
    let facts = task_facts(&read_all(&store, &session).await);
    let TaskEventPayload::TaskStarted(started) = &facts[0].1 else {
        panic!("started fact")
    };
    let pid = started.pid;
    let task = started.task.clone();
    assert_eq!(hub.task_registry().running_count(&session), 0);
    hub.shutdown_background_tasks().await;
    // Shutdown cancels the original supervisor even while registration is
    // paused before live insertion; no receipt waiter owns this stop path.
    wait_for_pgid_death(pid).await;
    pause.resume.notify_one();
    caller.await.expect("registration caller joins");
    timeout(
        Duration::from_secs(10),
        hub.task_registry().join_session(&session),
    )
    .await
    .expect("registration and process cohorts settle")
    .expect("join");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(completed.state, TaskTerminalState::Killed);
    dispatcher.close().await.expect("close");
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_full_shutdown_settles_inflight_registration_before_store_drain() {
    for point in [
        crate::tasks::TransferPausePoint::BeforeStartedFact,
        crate::tasks::TransferPausePoint::AfterStartedFact,
    ] {
        let (_profile, workspace, store, hub, session, run, dispatcher) =
            fixture("auto-full-shutdown").await;
        let pause = crate::tasks::TransferPause {
            point,
            process_id: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            registered: Arc::new(tokio::sync::Notify::new()),
            resume: Arc::new(tokio::sync::Notify::new()),
        };
        let worker_pause = pause.clone();
        let worker_dispatcher = Arc::clone(&dispatcher);
        let caller = tokio::spawn(async move {
            crate::tasks::TEST_TRANSFER_PAUSE
                .scope(
                    worker_pause,
                    TEST_OBSERVATION.scope(
                        Duration::from_millis(25),
                        worker_dispatcher.execute(
                            &run,
                            &ItemId::new("auto-full-shutdown-item"),
                            "auto-full-shutdown-call",
                            "process_exec",
                            serde_json::json!({"command":
                                "trap 'printf stopping > stopping; trap \"\" TERM' TERM; printf ready > ready; while :; do sleep 0.01; done"}),
                            &CancelToken::new(),
                        ),
                    ),
                )
                .await
        });
        timeout(Duration::from_secs(10), pause.registered.notified())
            .await
            .expect("registration pause reached");
        timeout(Duration::from_secs(10), async {
            while !workspace.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("TERM handler installed");
        let pid = pause.process_id.load(std::sync::atomic::Ordering::Acquire);
        assert!(pid > 0 && !pgid_dead(pid));
        assert_eq!(hub.task_registry().running_count(&session), 0);
        let shutdown_hub = hub.clone();
        let shutdown = tokio::spawn(async move {
            let outcome = shutdown_hub.shutdown().await;
            (outcome, pgid_dead(pid))
        });
        let term_ack = timeout(Duration::from_secs(10), async {
            while !workspace.path().join("stopping").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        // Always release registration and reap the owned group before any
        // outcome assertion, including on the broken early-drain path.
        pause.resume.notify_one();
        let _receipt = caller.await.expect("registration caller joins");
        let (outcome, dead_at_shutdown_return) = timeout(Duration::from_secs(15), shutdown)
            .await
            .expect("bounded hub shutdown")
            .expect("shutdown caller joins");
        hub.task_registry()
            .join_session(&session)
            .await
            .expect("registration and process pipelines join");
        wait_for_pgid_death(pid).await;
        dispatcher.close().await.expect("close");
        let facts = task_facts(&read_all(&store, &session).await);
        store.close().await.expect("store");
        term_ack.expect("supervisor delivered TERM");
        assert_eq!(
            outcome.expect("shutdown"),
            crate::session_hub::SessionHubShutdownOutcome::Graceful
        );
        assert!(
            dead_at_shutdown_return,
            "graceful full shutdown returned while a reserved command group was alive"
        );
        assert!(
            facts
                .iter()
                .any(|(_, fact)| matches!(fact, TaskEventPayload::TaskStarted(_)))
        );
        assert!(facts.iter().any(|(_, fact)| matches!(fact,
            TaskEventPayload::TaskCompleted(completed) if completed.state == TaskTerminalState::Killed
        )), "completion must journal before actor/store drain");
    }
}

#[tokio::test]
async fn autobackground_foreground_handoff_after_cohort_stop_is_admitted_once() {
    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-cohort-reopen").await;
    // Stopping one cohort must not permanently close an otherwise live hub.
    hub.shutdown_background_tasks().await;
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(25),
            dispatch(
                &dispatcher,
                &run,
                "auto-cohort-reopen-call",
                "process_exec",
                serde_json::json!({"command":
                    "printf once > starts; printf before; while [ ! -f finish ]; do sleep 0.01; done; printf after"}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("transferred task"));
    dispatcher.close().await.expect("foreground turn closes");
    std::fs::write(workspace.path().join("finish"), b"done").expect("release command");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    assert_eq!(receipt["status"], "still_running");
    assert_eq!(
        completed.state,
        TaskTerminalState::Completed { exit_code: Some(0) }
    );
    assert_eq!(completed.output_bytes, 11);
    assert_eq!(completed.tail, "beforeafter");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("starts")).expect("one launch"),
        "once"
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

#[tokio::test]
async fn autobackground_completion_preserves_terminal_workflow_evidence_and_full_digest() {
    let (profile, _workspace, store, hub, session, run, dispatcher) =
        fixture("auto-terminal-evidence").await;
    // Release outside the workspace so this read-only command tests exactly
    // the normal process-signal provenance and freshness path.
    let gate = profile.path().join("release-process");
    let command = format!(
        "printf 'before\\n'; while [ ! -f '{}' ]; do sleep 0.01; done; printf 'after\\n'; exit 7",
        gate.display()
    );
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(100),
            dispatch(
                &dispatcher,
                &run,
                "auto-terminal-evidence-call",
                "process_exec",
                serde_json::json!({"command":command}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    assert!(
        !read_all(&store, &session).await.iter().any(|envelope| {
            matches!(
                envelope.payload.decode_event(),
                Ok(EventPayload::ProcessSignalRecorded(_))
            )
        }),
        "a running task must not publish terminal workflow evidence"
    );
    dispatcher.close().await.expect("foreground close");
    std::fs::write(gate, b"release").expect("release original process");
    wait_for_completed(&hub, &store, &session, &task).await;
    let signals: Vec<_> = read_all(&store, &session)
        .await
        .into_iter()
        .filter_map(|envelope| match envelope.payload.decode_event() {
            Ok(EventPayload::ProcessSignalRecorded(signal))
                if signal.call_id == "auto-terminal-evidence-call" =>
            {
                Some(signal)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        signals.len(),
        1,
        "one terminal fact for the original effect"
    );
    assert_eq!(signals[0].exit_code, Some(7));
    assert_eq!(signals[0].run_id, run);
    assert_eq!(
        signals[0].transcript_digest,
        format!("blake3:{}", blake3::hash(b"before\nafter\n"))
    );
    let mut evidence = haider_tools::GraphEvidence::from_tool_args(serde_json::json!({
        "node":"VERIFY", "verdict":"red", "detail":"the actual nonzero completion",
        "evidence_from":"latest_process"
    }))
    .expect("evidence request");
    crate::worker::resolve_test_evidence(&store, &session, &run, &mut evidence)
        .await
        .expect("converted completion is reachable as workflow evidence");
    let selected = evidence.signal.expect("process reference");
    assert_eq!(selected.call_id, signals[0].call_id);
    assert_eq!(selected.effect_id, signals[0].effect_id);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn autobackground_mutating_completion_preserves_actual_workspace_revision() {
    let (profile, _workspace, store, hub, session, run, dispatcher) =
        fixture("auto-mutating-evidence").await;
    let gate = profile.path().join("release-process");
    let command = format!(
        "printf 'before\\n'; while [ ! -f '{}' ]; do sleep 0.01; done; printf changed > created-by-command; printf 'after\\n'",
        gate.display()
    );
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(100),
            dispatch(
                &dispatcher,
                &run,
                "auto-mutating-evidence-call",
                "process_exec",
                serde_json::json!({"command":command}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
    dispatcher.close().await.expect("foreground close");
    std::fs::write(gate, b"release").expect("release original process");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    let mutation = completed
        .workspace_mutation
        .expect("actual command mutation");
    assert!(
        mutation.workspace_revision.is_some(),
        "durable task mutation is stamped"
    );
    let signals: Vec<_> = read_all(&store, &session)
        .await
        .into_iter()
        .filter_map(|envelope| match envelope.payload.decode_event() {
            Ok(EventPayload::ProcessSignalRecorded(signal))
                if signal.call_id == "auto-mutating-evidence-call" =>
            {
                Some(signal)
            }
            _ => None,
        })
        .collect();
    assert_eq!(signals.len(), 1, "one original terminal process signal");
    assert_eq!(signals[0].effect_id, mutation.effect_id);
    assert_eq!(signals[0].exit_code, Some(0));
    assert_eq!(
        signals[0].workspace_revision, mutation.workspace_revision,
        "converted process evidence must use the actual completion revision"
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
}

#[tokio::test]
async fn autobackground_followup_grants_preserve_reachability_and_foreground_fallback() {
    let cases = [
        (vec!["process_exec"], false),
        (vec!["process_exec", "task_output"], false),
        (vec!["process_exec", "task_kill"], false),
        (vec!["process_exec", "task_output", "task_kill"], true),
    ];
    for (index, (tools, expected_handoff)) in cases.into_iter().enumerate() {
        let label = format!("auto-followup-grant-{index}");
        let (profile, _workspace, store, hub, session, run, default_dispatcher) =
            fixture(&label).await;
        default_dispatcher
            .close()
            .await
            .expect("unused default dispatcher close");
        drop(default_dispatcher);
        let cwd = hub
            .session_metadata(&session)
            .await
            .expect("metadata")
            .expect("session")
            .cwd;
        let dispatcher = task_dispatcher_with_grant(
            &hub,
            &session,
            &cwd,
            &label,
            &run,
            Some(haider_protocol::agent::Grant {
                tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
                effect_ceiling: vec![haider_protocol::effect::EffectClass::ProcessExec],
            }),
        )
        .await;
        let gate = profile.path().join("release-command");
        let command = format!(
            "while [ ! -f '{}' ]; do sleep 0.01; done; printf survived",
            gate.display()
        );
        let probe = TEST_OBSERVATION.scope(
            Duration::from_millis(20),
            dispatch(
                &dispatcher,
                &run,
                "auto-grant-call",
                "process_exec",
                serde_json::json!({"command":command}),
            ),
        );
        tokio::pin!(probe);
        let observation = if expected_handoff {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(120)
        };
        let early = tokio::time::timeout(observation, &mut probe).await;
        let handed_off = early.is_ok();
        std::fs::write(gate, b"release").expect("release the one original command");
        let result = match early {
            Ok(result) => result,
            Err(_) => probe.await,
        };
        let mut controls = None;
        if let Some(task) = result.get("task_id").and_then(serde_json::Value::as_str) {
            wait_for_completed(&hub, &store, &session, &TaskId::new(task)).await;
            if expected_handoff {
                let output = dispatch(
                    &dispatcher,
                    &run,
                    "auto-grant-read",
                    "task_output",
                    serde_json::json!({"task_id":task,"cursor":0,"wait_ms":1000}),
                )
                .await;
                let stop = dispatch(
                    &dispatcher,
                    &run,
                    "auto-grant-stop",
                    "task_kill",
                    serde_json::json!({"task_id":task}),
                )
                .await;
                controls = Some((output, stop));
            }
        }
        let task_facts = read_all(&store, &session)
            .await
            .into_iter()
            .filter(|envelope| {
                envelope
                    .payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    == Some("task_started")
            })
            .count();
        dispatcher.close().await.expect("dispatcher close");
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
        assert_eq!(
            handed_off, expected_handoff,
            "grant {tools:?}: automatic transfer requires reachable read and stop controls"
        );
        if expected_handoff {
            assert_eq!(task_facts, 1);
            assert!(result.get("task_id").is_some());
            let (output, stop) = controls.expect("both follow-up routes reached the original task");
            assert_eq!(output["chunk"], "survived");
            assert_eq!(stop["status"], "already_terminal");
        } else {
            assert_eq!(task_facts, 0, "restricted command stays foreground-owned");
            assert!(result.get("task_id").is_none());
            assert_eq!(result["exit_code"], 0, "observation expiry does not kill");
        }
    }
}

#[test]
fn autobackground_task_identity_preserves_legacy_encoding_and_field_boundaries() {
    let cases = [
        ["session", "run", "call", "effect"],
        ["a", "bc", "d", "effect"],
        ["ab", "c", "d", "effect"],
        ["session:|", "run:|", "call:|", "effect:|"],
        ["session-é", "run-در", "call-😀", "effect-字"],
        [" session ", " run ", " call ", " effect "],
    ];
    let mut identities = std::collections::HashSet::new();
    for parts in cases {
        let actual = haider_protocol::task::foreground_task_id(
            &SessionId::new(parts[0]),
            &RunId::new(parts[1]),
            parts[2],
            &haider_protocol::ids::EffectId::new(parts[3]),
        );
        let legacy = TaskId::new(format!(
            "task-{}",
            &crate::delegation::stable_digest(&parts)[..16]
        ));
        assert_eq!(
            actual, legacy,
            "existing task identity encoding must remain byte-identical"
        );
        assert!(
            identities.insert(actual),
            "field boundaries and UTF-8 retain distinct identities"
        );
    }
    let base = ["session", "run", "call", "effect"];
    let original = haider_protocol::task::foreground_task_id(
        &SessionId::new(base[0]),
        &RunId::new(base[1]),
        base[2],
        &haider_protocol::ids::EffectId::new(base[3]),
    );
    for index in 0..4 {
        let mut parts = base;
        parts[index] = "different";
        assert_ne!(
            original,
            haider_protocol::task::foreground_task_id(
                &SessionId::new(parts[0]),
                &RunId::new(parts[1]),
                parts[2],
                &haider_protocol::ids::EffectId::new(parts[3]),
            ),
            "every ownership field participates in identity"
        );
    }
}

/// A provider may continue as soon as the durable steer is accepted. Its
/// original process evidence must already exist in that journal prefix.
#[tokio::test]
async fn autobackground_completion_evidence_precedes_durable_notice() {
    let (profile, _workspace, store, hub, session, run, dispatcher) =
        fixture("auto-notice-order").await;
    let mut streaming = [crate::tasks::test_task_fact_envelope(
        &hub,
        &session,
        &run,
        "auto-notice-streaming",
        serde_json::to_value(EventPayload::RunState(RunState::Streaming)).expect("streaming state"),
    )];
    streaming[0].render.prompt = PromptRender::Omit;
    hub.append(&mut streaming)
        .await
        .expect("active consuming run");
    let gate = profile.path().join("release-notice-command");
    let command = format!(
        "while [ ! -f '{}' ]; do sleep 0.01; done; printf completed",
        gate.display()
    );
    let receipt = TEST_OBSERVATION
        .scope(
            Duration::from_millis(25),
            dispatch(
                &dispatcher,
                &run,
                "auto-notice-command",
                "process_exec",
                serde_json::json!({"command":command}),
            ),
        )
        .await;
    let task = TaskId::new(receipt["task_id"].as_str().expect("transferred task"));
    dispatcher.close().await.expect("foreground close");
    std::fs::write(gate, b"release").expect("finish original command");
    let (completion, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    let facts = read_all(&store, &session).await;
    let signal = facts.iter().find(|envelope| matches!(
        envelope.payload.decode_event(),
        Ok(EventPayload::ProcessSignalRecorded(signal)) if signal.call_id == "auto-notice-command"
    )).expect("original process evidence");
    let notice = facts
        .iter()
        .find(|envelope| {
            matches!(
                envelope.payload.decode_event(),
                Ok(EventPayload::UserMessage {text, mode: DeliveryMode::Steer, ..})
                    if text.contains("[background task finished]") && text.contains(task.as_str())
            )
        })
        .expect("one durable completion notice");
    let sequences = (completion.seq, signal.seq, notice.seq);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    assert_eq!(completed.delivery, TaskCompletionDelivery::DeliveredSteer);
    assert!(
        sequences.0 < sequences.2 && sequences.1 < sequences.2,
        "completion and original process evidence precede the durable notice: {sequences:?}"
    );
}

/// Abandonment before TaskStarted is durable must retain the original supervisor.
#[tokio::test]
async fn autobackground_pre_registration_broker_abandonment_keeps_owned_process() {
    use std::sync::atomic::{AtomicI32, Ordering};

    struct Cleanup {
        pid: Arc<AtomicI32>,
        resume: Arc<tokio::sync::Notify>,
        finish: std::path::PathBuf,
        caller: tokio::task::AbortHandle,
        armed: bool,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.armed {
                self.caller.abort();
                self.resume.notify_one();
                let _ = std::fs::write(&self.finish, b"finish");
                if let Some(pid) =
                    haider_platform::ProcessId::from_raw(self.pid.load(Ordering::Acquire))
                {
                    let _ = haider_platform::signal_process_group_id(
                        pid,
                        haider_platform::ProcessSignal::Kill,
                    );
                }
            }
        }
    }

    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-pre-registration").await;
    let pause = crate::tasks::TransferPause {
        point: crate::tasks::TransferPausePoint::BeforeStartedFact,
        process_id: Arc::new(AtomicI32::new(0)),
        registered: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    };
    let worker_pause = pause.clone();
    let worker_dispatcher = Arc::clone(&dispatcher);
    let worker_run = run.clone();
    let caller = tokio::spawn(async move {
        crate::tasks::TEST_TRANSFER_PAUSE
            .scope(
                worker_pause,
                TEST_OBSERVATION.scope(
                    Duration::from_millis(25),
                    dispatch(
                        &worker_dispatcher,
                        &worker_run,
                        "auto-pre-registration-call",
                        "process_exec",
                        serde_json::json!({"command":
                            "printf 'once\\n' >> starts; echo $$ > leader.pid; printf 'before\\n'; while [ ! -f finish ]; do sleep 0.01; done; printf 'after\\n'; exit 7"
                        }),
                    ),
                ),
            )
            .await
    });
    let mut cleanup = Cleanup {
        pid: Arc::clone(&pause.process_id),
        resume: Arc::clone(&pause.resume),
        finish: workspace.path().join("finish"),
        caller: caller.abort_handle(),
        armed: true,
    };
    timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        pause.registered.notified(),
    )
    .await
    .expect("pre-journal registration barrier");
    let facts_before_registration = task_facts(&read_all(&store, &session).await);
    let pid = pause.process_id.load(Ordering::Acquire);
    caller.abort();
    assert!(caller.await.expect_err("caller dropped").is_cancelled());
    let dispatcher_owners = Arc::strong_count(&dispatcher);
    drop(dispatcher);
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    pause.resume.notify_one();
    std::fs::write(&cleanup.finish, b"finish").expect("release original command");
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !pgid_dead(pid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owned process group exits");
    cleanup.armed = false;
    let task = timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if let Some(task) = task_facts(&read_all(&store, &session).await)
                .into_iter()
                .find_map(|(_, fact)| match fact {
                    TaskEventPayload::TaskStarted(started) => Some(started.task),
                    TaskEventPayload::TaskCompleted(_) => None,
                })
            {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("durable task registration");
    let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
    let output = TaskFacade::new(hub.clone())
        .task_output(&session, task.as_str(), Some(0))
        .await
        .expect("task output");
    let page: serde_json::Value = serde_json::from_str(&output.preview).expect("page");
    assert!(
        facts_before_registration.is_empty(),
        "the broker is abandoned before TaskStarted"
    );
    assert_eq!(
        dispatcher_owners, 1,
        "the fixture abandons the last broker owner"
    );
    assert_eq!(
        completed.state,
        TaskTerminalState::Failed {
            reason: "process exited with code 7".into()
        },
    );
    assert_eq!(page["chunk"], "before\nafter\n");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("starts")).expect("starts"),
        "once\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("leader.pid"))
            .expect("leader")
            .trim()
            .parse::<i32>()
            .expect("numeric leader"),
        pid,
    );
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("store");
}

/// A failed pre-journal transfer must finish cancellation before returning its error.
#[tokio::test]
async fn autobackground_failed_registration_waits_for_group_cleanup() {
    use std::sync::atomic::{AtomicI32, Ordering};

    struct Cleanup {
        pid: Arc<AtomicI32>,
        resume: Arc<tokio::sync::Notify>,
        finish: std::path::PathBuf,
        caller: tokio::task::AbortHandle,
        armed: bool,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.armed {
                self.caller.abort();
                self.resume.notify_one();
                let _ = std::fs::write(&self.finish, b"finish");
                if let Some(pid) =
                    haider_platform::ProcessId::from_raw(self.pid.load(Ordering::Acquire))
                {
                    let _ = haider_platform::signal_process_group_id(
                        pid,
                        haider_platform::ProcessSignal::Kill,
                    );
                }
            }
        }
    }

    let (_profile, workspace, store, hub, session, run, dispatcher) =
        fixture("auto-registration-error").await;
    let pause = crate::tasks::TransferPause {
        point: crate::tasks::TransferPausePoint::BeforeStartedFact,
        process_id: Arc::new(AtomicI32::new(0)),
        registered: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    };
    let worker_pause = pause.clone();
    let worker_dispatcher = Arc::clone(&dispatcher);
    let caller = tokio::spawn(async move {
        crate::tasks::TEST_TRANSFER_PAUSE
            .scope(
                worker_pause,
                TEST_OBSERVATION.scope(
                    Duration::from_millis(25),
                    worker_dispatcher.execute(
                        &run,
                        &ItemId::new("auto-registration-error-item"),
                        "auto-registration-error-call",
                        "process_exec",
                        serde_json::json!({"command":
                            "trap '' TERM; echo $$ > ready.pid; while [ ! -f finish ]; do sleep 0.01; done"
                        }),
                        &CancelToken::new(),
                    ),
                ),
            )
            .await
    });
    let mut cleanup = Cleanup {
        pid: Arc::clone(&pause.process_id),
        resume: Arc::clone(&pause.resume),
        finish: workspace.path().join("finish"),
        caller: caller.abort_handle(),
        armed: true,
    };
    timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        pause.registered.notified(),
    )
    .await
    .expect("pre-journal barrier");
    let pid = pause.process_id.load(Ordering::Acquire);
    timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        loop {
            if std::fs::read_to_string(workspace.path().join("ready.pid"))
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
                == Some(pid)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the original group is ready and ignores TERM");
    let facts_before_registration = task_facts(&read_all(&store, &session).await);
    // Close only this fixture's backing store. No task/session stop can make
    // the cleanup assertion pass independently of the registration error.
    store.clone().close().await.expect("inject closed store");
    pause.resume.notify_one();
    let result = timeout(haider_platform::TEST_WAIT_TIMEOUT, caller)
        .await
        .expect("registration error settles")
        .expect("caller joins");
    let group_dead_at_error = pgid_dead(pid);
    wait_for_pgid_death(pid).await;
    cleanup.armed = false;
    // The deliberately closed journal may also report an error during drain.
    let _ = dispatcher.close().await;
    let _ = hub.shutdown().await;
    store.close().await.expect("closed fixture store");

    assert!(facts_before_registration.is_empty());
    assert!(
        result.is_err(),
        "closed-store registration cannot return a task receipt"
    );
    assert!(
        group_dead_at_error,
        "a failed transfer must await the original group's cleanup before reporting its error"
    );
}

/// Completion bookkeeping remains hub-owned after the process is terminal.
#[tokio::test]
async fn autobackground_full_shutdown_joins_owned_completion_cohort() {
    let (_profile, _workspace, store, hub, session, _run, dispatcher) =
        fixture("auto-shutdown-cohort").await;
    dispatcher.close().await.expect("unused dispatcher close");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cohort = tokio::spawn({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let completed = Arc::clone(&completed);
        let owned_store = store.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            completed.store(true, std::sync::atomic::Ordering::Release);
            drop(owned_store);
        }
    });
    let cohort_state = cohort.abort_handle();
    hub.task_registry().track_pipeline(&session, cohort);
    timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("owned cohort entered");
    assert_eq!(hub.task_registry().running_count(&session), 0);
    // No process entry or reservation exists. The registry may correctly
    // account for this tracked bookkeeping cohort as owned work.
    let mut shutdown = tokio::spawn({
        let hub = hub.clone();
        let completed = Arc::clone(&completed);
        async move {
            let outcome = hub.shutdown().await;
            (
                outcome,
                completed.load(std::sync::atomic::Ordering::Acquire),
                cohort_state.is_finished(),
            )
        }
    });
    // This deadline releases a healthy join; the assertion is the actual
    // ownership snapshot at shutdown return, not elapsed shutdown latency.
    let early = timeout(Duration::from_secs(1), &mut shutdown).await;
    release.notify_one();
    let (outcome, completed_at_return, settled_at_return) = match early {
        Ok(joined) => joined.expect("shutdown task"),
        Err(_) => timeout(Duration::from_secs(10), shutdown)
            .await
            .expect("shutdown after cohort release")
            .expect("shutdown task"),
    };
    // Clean up the admitted cohort before any assertion on the broken path.
    hub.task_registry()
        .join_session(&session)
        .await
        .expect("cohort cleanup");
    store.close().await.expect("store close");
    let outcome = outcome.expect("shutdown outcome");
    assert_eq!(
        outcome,
        crate::session_hub::SessionHubShutdownOutcome::Graceful,
        "a releasable completion cohort must drain gracefully"
    );
    assert!(
        completed_at_return,
        "graceful full shutdown returned before its owned completion cohort finished"
    );
    assert!(
        settled_at_return,
        "full shutdown left an owned completion cohort alive"
    );
}

/// Keep the actual reservation and store inside a hub-tracked task until
/// either its gate is released or a forced shutdown aborts that owner.
async fn reserved_shutdown_cohort(
    label: &str,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    SqliteStoreHandle,
    SessionHub,
    SessionId,
    Arc<tokio::sync::Notify>,
    tokio::task::AbortHandle,
) {
    let (profile, workspace, store, hub, session, _run, dispatcher) = fixture(label).await;
    dispatcher.close().await.expect("unused dispatcher close");
    let reservation = TaskFacade::new(hub.clone())
        .reserve_foreground(&session)
        .await
        .expect("reservation")
        .expect("capacity");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let cohort = tokio::spawn({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let owned_store = store.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            drop(reservation);
            drop(owned_store);
        }
    });
    let state = cohort.abort_handle();
    hub.task_registry().track_pipeline(&session, cohort);
    timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("reserved cohort entered");
    assert_eq!(hub.task_registry().running_count(&session), 0);
    assert!(hub.task_registry().has_owned_work());
    (profile, workspace, store, hub, session, release, state)
}

#[tokio::test]
async fn autobackground_full_shutdown_deadline_releases_reserved_cohort() {
    let (_profile, _workspace, store, hub, session, release, state) =
        reserved_shutdown_cohort("auto-shutdown-deadline").await;
    // The held cohort cannot finish gracefully. Its own bounded drain must
    // force and settle it before the enclosing barrier cancels shutdown.
    let outcome = timeout(Duration::from_secs(7), hub.shutdown()).await;
    let settled = timeout(Duration::from_secs(1), async {
        while hub.task_registry().has_owned_work() || !state.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let forced_before_barrier = matches!(
        outcome,
        Ok(Ok(crate::session_hub::SessionHubShutdownOutcome::Forced))
    );
    // Release and join the fixture before asserting the old early-return path.
    release.notify_one();
    let _ = hub.task_registry().join_session(&session).await;
    let _ = hub.shutdown().await;
    store.close().await.expect("store close");
    assert!(
        forced_before_barrier,
        "an unresponsive cohort must force shutdown within its bounded grace"
    );
    assert!(
        settled,
        "full shutdown deadline left a reserved cohort owning the store"
    );
}

#[tokio::test]
async fn autobackground_full_shutdown_cancellation_aborts_owned_cohort() {
    let (_profile, _workspace, store, hub, session, release, state) =
        reserved_shutdown_cohort("auto-shutdown-cancel").await;
    let mut shutdown = tokio::spawn({
        let hub = hub.clone();
        async move { hub.shutdown().await }
    });
    let facade = TaskFacade::new(hub.clone());
    let admission_closed = timeout(Duration::from_secs(10), async {
        loop {
            match facade.reserve_foreground(&session).await {
                Ok(reservation) => drop(reservation),
                Err(_) => break,
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let was_pending = !shutdown.is_finished();
    shutdown.abort();
    let cancelled = matches!((&mut shutdown).await, Err(error) if error.is_cancelled());
    let aborted_before_release = timeout(Duration::from_secs(5), async {
        while !state.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Intentional aborts may yield cancelled joins; teardown must also settle
    // the original broken path, where no guard cancelled the tracked task.
    release.notify_one();
    let _ = hub.task_registry().join_session(&session).await;
    let _ = hub.shutdown().await;
    store.close().await.expect("store close");
    assert!(
        admission_closed && was_pending && cancelled,
        "cancel a pending full drain"
    );
    assert!(
        aborted_before_release,
        "dropping full shutdown left its owned completion cohort alive"
    );
}

#[tokio::test]
async fn autobackground_full_shutdown_retains_cohort_after_join_reader_cancel() {
    let (_profile, _workspace, store, hub, session, _run, dispatcher) =
        fixture("auto-shutdown-join-reader").await;
    dispatcher.close().await.expect("unused dispatcher close");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cohort = tokio::spawn({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let completed = Arc::clone(&completed);
        let owned_store = store.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            drop(owned_store);
            completed.store(true, std::sync::atomic::Ordering::Release);
        }
    });
    let cohort_state = cohort.abort_handle();
    hub.task_registry().track_pipeline(&session, cohort);
    timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("owned cohort entered");
    let reader_entered = Arc::new(tokio::sync::Notify::new());
    let mut reader = tokio::spawn({
        let entered = Arc::clone(&reader_entered);
        let hub = hub.clone();
        let session = session.clone();
        async move {
            entered.notify_one();
            hub.task_registry().join_session(&session).await
        }
    });
    timeout(Duration::from_secs(10), reader_entered.notified())
        .await
        .expect("join reader entered");
    // The current-thread reader has polled its join before yielding here.
    tokio::task::yield_now().await;
    reader.abort();
    let reader_cancelled = matches!((&mut reader).await, Err(error) if error.is_cancelled());
    let alive_after_reader_cancel = !cohort_state.is_finished();
    let mut shutdown = tokio::spawn({
        let hub = hub.clone();
        let completed = Arc::clone(&completed);
        async move {
            let outcome = hub.shutdown().await;
            (
                outcome,
                completed.load(std::sync::atomic::Ordering::Acquire),
            )
        }
    });
    let early = timeout(Duration::from_secs(1), &mut shutdown).await;
    release.notify_one();
    let joined = match early {
        Ok(joined) => joined,
        Err(_) => timeout(Duration::from_secs(10), shutdown)
            .await
            .expect("full shutdown after cohort release"),
    };
    let _ = hub.task_registry().join_session(&session).await;
    let cleanup_settled = timeout(Duration::from_secs(5), async {
        while !cohort_state.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let _ = hub.shutdown().await;
    store.close().await.expect("store close");
    let (outcome, completed_at_return) = joined.expect("shutdown task");
    assert!(
        reader_cancelled && alive_after_reader_cancel,
        "cancelling a join reader must not cancel its owned work"
    );
    assert_eq!(
        outcome.expect("shutdown outcome"),
        crate::session_hub::SessionHubShutdownOutcome::Graceful
    );
    assert!(
        completed_at_return,
        "a cancelled join reader must not hide its cohort from full shutdown"
    );
    assert!(cleanup_settled, "cohort fixture cleanup must settle");
}

#[tokio::test]
async fn autobackground_full_shutdown_joins_completion_child_spawned_during_drain() {
    let (_profile, _workspace, store, hub, session, _run, dispatcher) =
        fixture("auto-shutdown-child-cohort").await;
    dispatcher.close().await.expect("unused dispatcher close");
    let parent_entered = Arc::new(tokio::sync::Notify::new());
    let parent_release = Arc::new(tokio::sync::Notify::new());
    let child_entered = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let child_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_state = Arc::new(std::sync::Mutex::new(None::<tokio::task::AbortHandle>));
    let parent = tokio::spawn({
        let entered = Arc::clone(&parent_entered);
        let release = Arc::clone(&parent_release);
        let child_entered = Arc::clone(&child_entered);
        let child_release = Arc::clone(&child_release);
        let child_completed = Arc::clone(&child_completed);
        let child_state = Arc::clone(&child_state);
        let hub = hub.clone();
        let session = session.clone();
        let owned_store = store.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            let child = tokio::spawn(async move {
                child_entered.notify_one();
                child_release.notified().await;
                drop(owned_store);
                child_completed.store(true, std::sync::atomic::Ordering::Release);
            });
            *child_state.lock().expect("child state") = Some(child.abort_handle());
            hub.task_registry().track_pipeline(&session, child);
        }
    });
    let parent_state = parent.abort_handle();
    hub.task_registry().track_pipeline(&session, parent);
    timeout(Duration::from_secs(10), parent_entered.notified())
        .await
        .expect("parent cohort entered");
    let mut shutdown = tokio::spawn({
        let hub = hub.clone();
        let completed = Arc::clone(&child_completed);
        async move {
            let outcome = hub.shutdown().await;
            (
                outcome,
                completed.load(std::sync::atomic::Ordering::Acquire),
            )
        }
    });
    let facade = TaskFacade::new(hub.clone());
    let admission_closed = timeout(Duration::from_secs(10), async {
        loop {
            match facade.reserve_foreground(&session).await {
                Ok(reservation) => drop(reservation),
                Err(_) => break,
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    parent_release.notify_one();
    let child_started = timeout(Duration::from_secs(5), child_entered.notified())
        .await
        .is_ok();
    let early = timeout(Duration::from_secs(1), &mut shutdown).await;
    child_release.notify_one();
    let joined = match early {
        Ok(joined) => joined,
        Err(_) => timeout(Duration::from_secs(10), shutdown)
            .await
            .expect("shutdown after child release"),
    };
    let _ = hub.task_registry().join_session(&session).await;
    let cleanup_settled = timeout(Duration::from_secs(5), async {
        loop {
            let child_finished = child_state
                .lock()
                .expect("child state")
                .as_ref()
                .is_none_or(|child| child.is_finished());
            if parent_state.is_finished() && child_finished {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let _ = hub.shutdown().await;
    store.close().await.expect("store close");
    let (outcome, child_completed_at_return) = joined.expect("shutdown task");
    assert!(
        admission_closed && child_started,
        "admitted parent registers its child during full drain"
    );
    assert_eq!(
        outcome.expect("shutdown outcome"),
        crate::session_hub::SessionHubShutdownOutcome::Graceful
    );
    assert!(
        child_completed_at_return,
        "full shutdown must join cohorts registered by an admitted producer during its drain"
    );
    assert!(
        cleanup_settled,
        "parent and child fixture cleanup must settle"
    );
}

#[tokio::test]
async fn autobackground_preserves_command_class_for_completion() {
    use std::os::unix::fs::PermissionsExt as _;

    for (label, subcommand, class, compiler_summary) in [
        (
            "auto-class-test",
            "test",
            haider_tools::CommandClass::Test,
            false,
        ),
        (
            "auto-class-compiler",
            "check",
            haider_tools::CommandClass::Compiler,
            true,
        ),
        (
            "auto-class-unknown",
            "test",
            haider_tools::CommandClass::Unknown,
            false,
        ),
    ] {
        let (_profile, workspace, store, hub, session, run, dispatcher) = fixture(label).await;
        let program = workspace.path().join("cargo");
        std::fs::write(&program, "#!/bin/sh\nprintf 'before\\n'\nwhile [ ! -f finish ]; do sleep 0.01; done\ni=1; while [ $i -le 80 ]; do printf 'error[E0308]: auto_%s\\n --> src/lib.rs:%s:59\\n' $i $i; i=$((i+1)); done\n").expect("controlled Cargo program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("executable Cargo program");
        let mut command = format!("'{}' {subcommand}", program.display());
        if class == haider_tools::CommandClass::Unknown {
            command.push_str(" # unclassified shell grammar");
        }
        assert_eq!(haider_tools::classify_command(&command), class);
        let receipt = TEST_OBSERVATION
            .scope(
                Duration::from_millis(25),
                dispatch(
                    &dispatcher,
                    &run,
                    label,
                    "process_exec",
                    serde_json::json!({"command":command}),
                ),
            )
            .await;
        assert_eq!(receipt["status"], "still_running");
        let task = TaskId::new(receipt["task_id"].as_str().expect("task"));
        let recorded_command = hub
            .task_registry()
            .get(&session, &task)
            .expect("transferred task")
            .command;
        dispatcher.close().await.expect("foreground close");
        std::fs::write(workspace.path().join("finish"), b"release").expect("release process");
        let (_, completed) = wait_for_completed(&hub, &store, &session, &task).await;
        let output = TaskFacade::new(hub.clone())
            .task_output(&session, task.as_str(), Some(0))
            .await
            .expect("output");
        let page: serde_json::Value = serde_json::from_str(&output.preview).expect("page");
        let raw = page["chunk"]
            .as_str()
            .expect("complete fixture output")
            .to_owned();
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close store");

        assert_eq!(
            recorded_command, command,
            "preserve the complete command at transfer"
        );
        assert_eq!(
            completed.state,
            TaskTerminalState::Completed { exit_code: Some(0) }
        );
        assert_eq!(completed.output_bytes, raw.len() as u64);
        let digest = completed.output_digest.expect("completion digest");
        assert_eq!(
            digest,
            haider_tools::task_completion_digest_for_command(&command, raw.as_bytes(), false)
                .expect("expected digest")
                .0
        );
        assert_eq!(
            digest.lines().any(|line| line.starts_with("rust:")),
            compiler_summary,
            "{label}: {digest}"
        );
        if compiler_summary {
            assert!(digest.starts_with("rust: 80 errors"), "{digest}");
        }
    }
}
