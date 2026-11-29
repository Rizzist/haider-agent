#![cfg(unix)]
//! W-A background task laws at the tools seam: immediate spawn return, the
//! detached-from-broker lifetime, bounded output, the pgid kill ladder, and
//! orphan reaping through the injected liveness seam.
#![allow(clippy::expect_used)]

use async_trait::async_trait;
use haider_protocol::EventPayload;
use haider_protocol::effect::{EffectClass, EffectOutcome, EffectPhase};
use haider_protocol::ids::SessionId;
use haider_tools::{
    BackgroundExec, EffectBroker, JournalSink, OrphanReap, PermissionPolicy, PidLiveness,
    ProcessExec, ToolError, ToolResult, default_task_name, probe_group_liveness, reap_orphan_group,
    shared_task_output, supervise_background, task_kill_channel,
};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct SharedJournal {
    payloads: Arc<Mutex<Vec<EventPayload>>>,
}

impl SharedJournal {
    fn observer(&self) -> Arc<Mutex<Vec<EventPayload>>> {
        Arc::clone(&self.payloads)
    }
}

#[async_trait]
impl JournalSink for SharedJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.payloads
            .lock()
            .map_err(|_| ToolError::journal("recording journal lock poisoned"))?
            .push(payload);
        Ok(())
    }
}

fn broker(root: &std::path::Path) -> (EffectBroker, Arc<Mutex<Vec<EventPayload>>>) {
    let journal = SharedJournal::default();
    let observer = journal.observer();
    let broker = EffectBroker::new_at(
        Box::new(journal),
        root,
        SessionId::new("background-task-session"),
        3,
        1_700_000_000_000,
    )
    .expect("create broker");
    (broker, observer)
}

fn exec_policy() -> PermissionPolicy {
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    policy
}

fn phases(observer: &Arc<Mutex<Vec<EventPayload>>>) -> Vec<EffectPhase> {
    observer
        .lock()
        .expect("journal observer")
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::Effect(phase) => Some(phase.clone()),
            _ => None,
        })
        .collect()
}

fn background(call_id: &str, command: &str) -> BackgroundExec {
    BackgroundExec::new(
        ProcessExec::new(call_id, command),
        default_task_name(command),
    )
    .expect("valid background exec")
}

async fn wait_for_group_exit(pid: i32) {
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while probe_group_liveness(pid) != PidLiveness::Dead {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("killed group members finish exiting and reaping");
}

/// MUTATION CHECK (LT1 seam): make the background spawn wait for the child,
/// or route it through the foreground registry so broker close cancels it.
/// Expected RUNTIME failure: the spawn call no longer returns while a
/// 30-second child runs, the effect outcome is not `Ok` at the spawn
/// boundary, or the child group is dead after broker close.
#[tokio::test]
async fn background_spawn_returns_immediately_and_survives_broker_close() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, observer) = broker(workspace.path());
    let started = Instant::now();
    let spawn = broker
        .process_exec_background(&background("bg-immediate", "sleep 30"), &exec_policy())
        .await
        .expect("background spawn");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "background spawn must return immediately, not wait for the child"
    );
    let recorded = phases(&observer);
    assert_eq!(recorded.len(), 4, "four effect phases journal at spawn");
    assert!(
        matches!(
            recorded.last(),
            Some(EffectPhase::Outcome {
                outcome: EffectOutcome::Ok,
                ..
            })
        ),
        "the background effect terminalizes Ok at the spawn boundary: {recorded:?}"
    );
    let pid = spawn.pid;
    assert_eq!(probe_group_liveness(pid), PidLiveness::Alive);

    // Broker close is the turn-end/esc seam: it must not touch the child.
    let report = broker.close().await.expect("broker close");
    assert!(report.reconciled_effects.is_empty());
    assert!(report.leaked_processes.is_empty());
    assert_eq!(
        probe_group_liveness(pid),
        PidLiveness::Alive,
        "turn end must never kill a background task — outliving the turn is the feature"
    );

    // Reap through the supervised kill ladder so the test leaves no orphan.
    let (kill, kill_signal) = task_kill_channel();
    let output = shared_task_output(1024, 128);
    let supervision = tokio::spawn(supervise_background(
        spawn,
        kill_signal,
        Arc::clone(&output),
        Duration::from_millis(200),
    ));
    kill.kill();
    let status = supervision.await.expect("supervision joins");
    assert!(status.killed, "kill ladder must report killed: {status:?}");
    assert!(
        status
            .workspace_mutation
            .as_ref()
            .is_some_and(|mutation| mutation
                .mutation_digest
                .contains("reason=concurrent_or_interleaved_mutation")),
        "turn close makes the detached lifetime conservatively unknown"
    );
    wait_for_group_exit(pid).await;
    assert_eq!(probe_group_liveness(pid), PidLiveness::Dead);
}

/// MUTATION CHECK (LT2 seam): drop the retained-head cap, stop counting
/// total bytes, or let the tail grow unbounded. Expected RUNTIME failure:
/// retained/total/tail assertions below change while the task still exits 0.
#[tokio::test]
async fn background_output_is_bounded_with_honest_truncation() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _observer) = broker(workspace.path());
    // 200 lines x 41 bytes = 8_200 bytes, well past the 1 KiB retained cap.
    let spawn = broker
        .process_exec_background(
            &background(
                "bg-bounded",
                "i=0; while [ $i -lt 200 ]; do printf '%040d\\n' $i; i=$((i+1)); done",
            ),
            &exec_policy(),
        )
        .await
        .expect("background spawn");
    let (_kill, kill_signal) = task_kill_channel();
    let output = shared_task_output(1024, 64);
    let status = supervise_background(
        spawn,
        kill_signal,
        Arc::clone(&output),
        Duration::from_millis(200),
    )
    .await;
    assert_eq!(status.exit_code, Some(0), "fixture exits clean: {status:?}");
    assert!(!status.killed);
    let buffer = haider_tools::lock_task_output(&output);
    assert_eq!(buffer.total_bytes(), 8_200);
    assert_eq!(buffer.retained().len(), 1024, "head retained to the cap");
    assert!(buffer.truncated(), "dropped bytes are marked honestly");
    let tail = buffer.tail_lossy();
    assert_eq!(tail.len(), 64, "tail preview is the rolling last bytes");
    assert!(
        tail.ends_with("0000199\n"),
        "tail must end with the LAST line's bytes: {tail:?}"
    );
    let (chunk, next) = buffer.read_from(0, 40);
    assert_eq!(chunk.len(), 40);
    assert_eq!(next, 40);
    let (past_end, cursor) = buffer.read_from(9_999, 40);
    assert!(
        past_end.is_empty(),
        "cursor past retention yields empty, never rewinds"
    );
    assert_eq!(cursor, 1024);
}

/// Workspace revision producer guard: detached `process_exec` reports the
/// same mutation provenance shape as a foreground execution when it changes
/// the workspace, while the spawn-boundary effect remains immediately `Ok`.
#[tokio::test]
async fn background_process_reports_post_completion_workspace_mutation() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _observer) = broker(workspace.path());
    let spawn = broker
        .process_exec_background(
            &background(
                "bg-workspace-mutation",
                "printf 'changed by background task' > changed.txt",
            ),
            &exec_policy(),
        )
        .await
        .expect("background spawn");
    let effect = spawn.effect.clone();
    let (_kill, kill_signal) = task_kill_channel();
    let status = supervise_background(
        spawn,
        kill_signal,
        shared_task_output(1024, 64),
        Duration::from_millis(200),
    )
    .await;
    assert_eq!(status.exit_code, Some(0));
    let mutation = status
        .workspace_mutation
        .expect("background write reports mutation");
    assert_eq!(mutation.effect_id, effect);
    assert!(mutation.mutation_digest.starts_with("blake3:"));
    assert!(mutation.workspace_revision.is_none());
    assert!(mutation.subject_digest.is_none());
}

/// MUTATION CHECK (kill-fence seam): signal only the leader pid instead of
/// the group, or skip the KILL escalation. Expected RUNTIME failure: the
/// TERM-immune group member survives the ladder and the group probe stays
/// `Alive`.
#[tokio::test]
async fn task_kill_ladder_kills_the_whole_process_group() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _observer) = broker(workspace.path());
    // The leader waits on a TERM-trapping member: only a group KILL ends both.
    let spawn = broker
        .process_exec_background(
            &background(
                "bg-group",
                "trap '' TERM; (: > group-member-ready; exec sleep 30) & wait",
            ),
            &exec_policy(),
        )
        .await
        .expect("background spawn");
    let pid = spawn.pid;
    let (kill, kill_signal) = task_kill_channel();
    let output = shared_task_output(1024, 64);
    let supervision = tokio::spawn(supervise_background(
        spawn,
        kill_signal,
        output,
        Duration::from_millis(200),
    ));
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !workspace.path().join("group-member-ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TERM-immune group member starts before kill");
    kill.kill();
    let status = supervision.await.expect("supervision joins");
    assert!(
        status.killed,
        "ladder reports the deliberate kill: {status:?}"
    );
    wait_for_group_exit(pid).await;
    assert_eq!(
        probe_group_liveness(pid),
        PidLiveness::Dead,
        "the WHOLE group must die (pgid kill), not just the leader"
    );
}

/// Lane 967-P1 owner decision: normal completion ends ownership in background
/// mode too. `task_kill` still sweeps while the task leader is live, but a
/// naturally completed leader leaves its descendants alone.
#[tokio::test]
async fn natural_exit_leaves_lingering_group_members_alone() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _observer) = broker(workspace.path());
    let spawn = broker
        .process_exec_background(
            &background(
                "bg-linger",
                concat!(
                    "/usr/bin/perl -e '$pid = fork; ",
                    "if ($pid) { while (!-e q(started)) { select undef, undef, undef, 0.01 } ",
                    "print q(leader); exit 0 } ",
                    "open $started, q(>), q(started); print $started q(started); close $started; ",
                    "close STDIN; close STDOUT; close STDERR; alarm 60; ",
                    "while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(survived.tmp) or die $!; ",
                    "print $survived q(survived) or die $!; close $survived or die $!; ",
                    "rename q(survived.tmp), q(survived) or die $!; ",
                    "while (!-e q(cleanup)) { ",
                    "select undef, undef, undef, 0.01 }'",
                ),
            ),
            &exec_policy(),
        )
        .await
        .expect("background spawn");
    let pid = spawn.pid;
    let (_kill, kill_signal) = task_kill_channel();
    let output = shared_task_output(1024, 64);
    let output_observer = Arc::clone(&output);
    let status = supervise_background(spawn, kill_signal, output, Duration::from_millis(200)).await;
    assert_eq!(status.exit_code, Some(0));
    assert!(!status.killed, "a natural exit is not a kill: {status:?}");
    assert_eq!(
        output_observer
            .lock()
            .expect("background output observer")
            .retained(),
        b"leader"
    );
    fs::write(workspace.path().join("release-descendant"), b"released")
        .expect("release descendant");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !workspace.path().join("survived").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("naturally detached descendant remains alive");
    assert_eq!(
        probe_group_liveness(pid),
        PidLiveness::Alive,
        "lingering same-group members become unmanaged when the task completes"
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("survived"))
            .expect("unmanaged background descendant survives"),
        "survived"
    );
    fs::write(workspace.path().join("cleanup"), b"stop").expect("release descendant fixture");
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if probe_group_liveness(pid) == PidLiveness::Dead {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("unmanaged background descendant did not exit after fixture cleanup");
}

/// MUTATION CHECK (LT6 seam): ignore the injected liveness probe, or skip
/// the pgid kill for a live orphan. Expected RUNTIME failure: the fake-Dead
/// probe still signals (observed via the probe call ledger + surviving
/// child), or the real orphan group survives the reap.
#[tokio::test]
async fn orphan_reap_honors_the_liveness_seam_and_kills_stale_groups() {
    use std::os::unix::process::CommandExt as _;
    // A fake-Dead probe must short-circuit: the live child stays untouched.
    let mut untouched = std::process::Command::new("/bin/sh");
    untouched.arg("-c").arg("sleep 30");
    untouched.process_group(0);
    let mut untouched = untouched.spawn().expect("spawn orphan fixture");
    let untouched_pid = i32::try_from(untouched.id()).expect("pid fits");
    let probed = Arc::new(Mutex::new(0_u32));
    let ledger = Arc::clone(&probed);
    let reap = reap_orphan_group(untouched_pid, Duration::from_millis(50), move |_| {
        *ledger.lock().expect("probe ledger") += 1;
        PidLiveness::Dead
    })
    .await;
    assert_eq!(reap, OrphanReap::AlreadyDead);
    assert_eq!(
        *probed.lock().expect("probe ledger"),
        1,
        "the seam was consulted"
    );
    assert_eq!(
        probe_group_liveness(untouched_pid),
        PidLiveness::Alive,
        "a Dead verdict must short-circuit before any signal"
    );

    // The same group through the REAL probe is killed by the ladder.
    let reap = reap_orphan_group(
        untouched_pid,
        Duration::from_millis(200),
        probe_group_liveness,
    )
    .await;
    assert_eq!(reap, OrphanReap::Killed, "a live stale group is reaped");
    let status = untouched.wait().expect("reap fixture zombie");
    assert!(!status.success());
    wait_for_group_exit(untouched_pid).await;
    assert_eq!(probe_group_liveness(untouched_pid), PidLiveness::Dead);
}

/// MUTATION CHECK: default the task name to something other than the
/// command's first-token basename, or accept an empty/oversized name.
/// Expected RUNTIME failure: the literals below change or the typed
/// refusals disappear.
#[tokio::test]
async fn task_names_default_from_the_command_and_validate() {
    assert_eq!(default_task_name("cargo watch -x test"), "cargo");
    assert_eq!(
        default_task_name("/usr/bin/python3 -m http.server"),
        "python3"
    );
    assert_eq!(default_task_name("   "), "task");
    assert!(BackgroundExec::new(ProcessExec::new("c", "sleep 1"), "  ").is_err());
    assert!(BackgroundExec::new(ProcessExec::new("c", "sleep 1"), "x".repeat(81)).is_err());
    let named =
        BackgroundExec::new(ProcessExec::new("c", "sleep 1"), "dev server").expect("valid name");
    assert_eq!(named.name(), "dev server");
}

/// MUTATION CHECK: exempt the background shape from permission policy.
/// Expected RUNTIME failure: an Ask policy no longer yields the typed
/// authorization-required error before any spawn.
#[tokio::test]
async fn background_spawn_respects_ask_policy() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, observer) = broker(workspace.path());
    let error = broker
        .process_exec_background(
            &background("bg-ask", "sleep 30"),
            &PermissionPolicy::default(),
        )
        .await
        .expect_err("ask policy blocks the spawn");
    assert!(
        matches!(error, ToolError::AuthorizationRequired { .. }),
        "typed ask surface: {error:?}"
    );
    let recorded = phases(&observer);
    assert!(
        !recorded
            .iter()
            .any(|phase| matches!(phase, EffectPhase::Dispatched { .. })),
        "nothing dispatches before authorization: {recorded:?}"
    );
}

async fn background_owner_group_exits_within(pid: i32, duration: Duration) -> bool {
    tokio::time::timeout(duration, async {
        while probe_group_liveness(pid) != PidLiveness::Dead {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

async fn verify_abandoned_background_owner(supervised: bool) {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _) = broker(workspace.path());
    // The fixture also expires itself. Cleanup never re-signals a numeric
    // PGID after dropping its Child could have relinquished that identity.
    let spawn = broker.process_exec_background(
        &background("background-owner", "trap '' TERM; printf 'owner-ready\\n'; (: > background-owner-ready; exec sleep 10) & wait"),
        &exec_policy(),
    ).await.expect("background spawn");
    let pid = spawn.pid;
    let ready = tokio::time::timeout(Duration::from_secs(3), async {
        while !workspace.path().join("background-owner-ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let closed = broker.close().await;
    let alive_before_release = probe_group_liveness(pid) == PidLiveness::Alive;
    let (supervision_started, cancelled) = if supervised {
        let (_keep_kill_sender, signal) = task_kill_channel();
        let output = shared_task_output(1024, 128);
        let mut task = tokio::spawn(supervise_background(
            spawn,
            signal,
            Arc::clone(&output),
            Duration::from_millis(200),
        ));
        let observed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let bytes = haider_tools::lock_task_output(&output).captured_bytes();
                if bytes > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        let was_pending = !task.is_finished();
        task.abort();
        let cancelled = (&mut task).await.is_err_and(|error| error.is_cancelled());
        (observed && was_pending, cancelled)
    } else {
        drop(spawn);
        (true, true)
    };
    let dead_before_cleanup =
        background_owner_group_exits_within(pid, Duration::from_secs(3)).await;
    let cleanup_done = background_owner_group_exits_within(pid, Duration::from_secs(20)).await;
    assert!(
        cleanup_done,
        "self-expiring owned group must be gone before assertions"
    );
    let report = closed.expect("broker close");
    assert!(report.leaked_processes.is_empty());
    assert!(
        ready && alive_before_release,
        "turn close must preserve the live background owner"
    );
    assert!(
        supervision_started && cancelled,
        "exercise the selected owner-release boundary"
    );
    assert!(
        dead_before_cleanup,
        "abandoning background ownership leaked its original group (supervised={supervised})"
    );
}

#[tokio::test]
async fn autobackground_background_owner_drop_before_supervision_kills_group() {
    verify_abandoned_background_owner(false).await;
}

#[tokio::test]
async fn autobackground_background_owner_abort_before_reap_kills_group() {
    verify_abandoned_background_owner(true).await;
}

/// Terminal background observations require the same completed group cleanup
/// as foreground handoff failures, including successful SIGKILL delivery.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn autobackground_background_kill_completion_waits_for_group_cleanup() {
    for _ in 0..16 {
        let workspace = tempfile::tempdir().expect("workspace");
        let (mut broker, _) = broker(workspace.path());
        // The finite fixture also expires if a mutation abandons supervision.
        let spawn = broker
            .process_exec_background(
                &background(
                    "background-kill-cleanup",
                    "trap '' TERM; (: > cleanup-ready; exec sleep 10) & wait",
                ),
                &exec_policy(),
            )
            .await
            .expect("background spawn");
        let pid = spawn.pid;
        let (kill, signal) = task_kill_channel();
        let mut supervision = tokio::spawn(supervise_background(
            spawn,
            signal,
            shared_task_output(1024, 128),
            Duration::from_millis(20),
        ));
        let ready = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !workspace.path().join("cleanup-ready").exists() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .is_ok();
        kill.kill();
        let result =
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, &mut supervision).await;
        let dead_at_completion = probe_group_liveness(pid) == PidLiveness::Dead;
        if result.is_err() {
            supervision.abort();
            let _ = supervision.await;
        }
        // Record the boundary first, then finish fixture cleanup before asserting.
        let cleanup_done = background_owner_group_exits_within(pid, Duration::from_secs(20)).await;
        let closed = broker.close().await;
        assert!(cleanup_done, "the finite owned group must finish cleanup");
        let status = result
            .expect("supervision completes")
            .expect("supervisor joins");
        assert!(ready, "the original group was running before cancellation");
        assert!(status.killed && status.fault.is_none(), "{status:?}");
        assert!(closed.expect("broker closes").leaked_processes.is_empty());
        assert!(
            dead_at_completion,
            "background completion must await the original group's cleanup"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_background_kill_confirms_multiple_closed_pipe_descendants() {
    for _ in 0..16 {
        let workspace = tempfile::tempdir().expect("workspace");
        let (mut broker, _) = broker(workspace.path());
        let spawn = broker
            .process_exec_background(
                &background(
                    "linux-background-cleanup",
                    "trap '' TERM; i=0; while [ $i -lt 24 ]; do \
                     sleep 10 </dev/null >/dev/null 2>&1 & i=$((i+1)); done; \
                     exec 1>/dev/null 2>&1; : > cleanup-ready; wait",
                ),
                &exec_policy(),
            )
            .await
            .expect("background spawn");
        let pid = spawn.pid;
        let group =
            haider_platform::process_group(u32::try_from(pid).ok()).expect("original group");
        let (kill, signal) = task_kill_channel();
        let supervision = tokio::spawn(supervise_background(
            spawn,
            signal,
            shared_task_output(1024, 128),
            Duration::from_millis(20),
        ));
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !workspace.path().join("cleanup-ready").exists() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("all descendants launched with independent closed output");
        kill.kill();
        let status = supervision.await.expect("supervisor joins");
        let dead_at_completion = !haider_platform::process_group_has_live_member(group)
            .expect("direct group-member enumeration after completion");
        // The assertion samples completion first; this only reclaims a broken
        // mutation's finite fixture before reporting its failure.
        let cleanup_done = background_owner_group_exits_within(pid, Duration::from_secs(20)).await;
        assert!(cleanup_done, "finite fixture cleanup");
        assert!(status.killed && status.fault.is_none(), "{status:?}");
        assert!(
            dead_at_completion,
            "background KILL must confirm every descendant before reporting completion"
        );
        assert!(
            broker
                .close()
                .await
                .expect("broker closes")
                .leaked_processes
                .is_empty()
        );
    }
}
