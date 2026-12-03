#![cfg(windows)]
#![allow(clippy::expect_used)]

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use haider_protocol::EventPayload;
use haider_protocol::effect::EffectClass;
use haider_protocol::ids::{ArtifactRef, SessionId};
use haider_protocol::item::ToolStatus;
use haider_tools::{
    BackgroundExec, CasSink, EffectBroker, JournalSink, NoopCommandOutputSink, PermissionPolicy,
    ProcessBounds, ProcessExec, ToolResult, default_task_name, shared_task_output,
    supervise_background, task_kill_channel,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{path::PathBuf, time::Instant};

#[derive(Default)]
struct Journal(Arc<Mutex<Vec<EventPayload>>>);

#[async_trait]
impl JournalSink for Journal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.0.lock().expect("journal lock").push(payload);
        Ok(())
    }
}

/// Background execution passes through the same reduced-environment and Job
/// Object spawn seam as foreground execution.
#[tokio::test]
async fn background_exec_restores_windows_bootstrap_environment() {
    let workspace = tempfile::tempdir().expect("workspace");
    let mut broker = EffectBroker::new_at(
        Box::new(Journal::default()),
        workspace.path(),
        SessionId::new("windows-background-session"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    let command = concat!(
        "if ($env:SystemRoot) {",
        "[IO.File]::WriteAllText('background-bootstrap.txt','ok')",
        "} else {exit 9}"
    );
    let operation = BackgroundExec::new(
        ProcessExec::new("windows-background-bootstrap", command),
        default_task_name(command),
    )
    .expect("background operation");
    let spawn = broker
        .process_exec_background(&operation, &policy)
        .await
        .expect("background spawn");
    let (_kill, receiver) = task_kill_channel();
    let output = shared_task_output(4096, 512);
    let status = supervise_background(spawn, receiver, output, Duration::from_millis(200)).await;
    assert_eq!(status.exit_code, Some(0));
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("background-bootstrap.txt"))
            .expect("bootstrap marker")
            .trim(),
        "ok"
    );
    broker.close().await.expect("broker close");
}

fn system32() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .map(|root| root.join("System32"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32"))
}

/// The background supervisor must own the exact Job token after the leader
/// launches descendants; cancellation cannot be a leader-only process kill.
#[tokio::test]
async fn background_kill_sweeps_windows_descendants() {
    let workspace = tempfile::tempdir().expect("workspace");
    let ready = workspace.path().join("background-child-ready.txt");
    let survived = workspace.path().join("background-child-survived.txt");
    let child = workspace.path().join("background-child.cmd");
    let parent = workspace.path().join("background-parent.cmd");
    let system32 = system32();
    std::fs::write(
        &child,
        format!(
            "@echo off\r\n>\"{}\" <nul set /p \"=ready\"\r\n\"{}\" -n 5 127.0.0.1 >nul\r\n>\"{}\" <nul set /p \"=survived\"\r\n",
            ready.display(),
            system32.join("ping.exe").display(),
            survived.display(),
        ),
    )
    .expect("write background child");
    std::fs::write(
        &parent,
        format!(
            "@echo off\r\nstart \"\" /b \"{}\" /d /s /c \"\"{}\"\"\r\n:wait_forever\r\n\"{}\" -n 2 127.0.0.1 >nul\r\ngoto wait_forever\r\n",
            system32.join("cmd.exe").display(),
            child.display(),
            system32.join("ping.exe").display(),
        ),
    )
    .expect("write background parent");

    let mut broker = EffectBroker::new_at(
        Box::new(Journal::default()),
        workspace.path(),
        SessionId::new("windows-background-kill-session"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    let command = format!("& '{}'", parent.display());
    let operation = BackgroundExec::new(
        ProcessExec::new("windows-background-kill", &command),
        default_task_name(&command),
    )
    .expect("background operation");
    let spawn = broker
        .process_exec_background(&operation, &policy)
        .await
        .expect("background spawn");
    let pid = spawn.pid;
    let (kill, receiver) = task_kill_channel();
    let output = shared_task_output(4096, 512);
    let supervision = tokio::spawn(supervise_background(
        spawn,
        receiver,
        output,
        Duration::from_millis(200),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready.exists(), "fixture descendant never launched");
    kill.kill();
    let status = supervision.await.expect("join supervision");
    assert!(status.killed);
    assert!(
        status.fault.is_none(),
        "supervisor fault: {:?}",
        status.fault
    );
    assert_eq!(
        haider_tools::probe_group_liveness(pid),
        haider_tools::PidLiveness::Dead
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!survived.exists(), "background descendant escaped its Job");
    broker.close().await.expect("broker close");
}

struct HandoffCas;

#[async_trait]
impl CasSink for HandoffCas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new(format!("blake3:{}", blake3::hash(bytes))))
    }

    async fn put_file(&mut self, path: &std::path::Path) -> ToolResult<ArtifactRef> {
        self.put(&std::fs::read(path).expect("read handoff artifact"))
            .await
    }
}

/// Release only this execution's exact Job token if a fixture assertion fails.
struct HandoffJob(haider_platform::ProcessGroup);

impl Drop for HandoffJob {
    fn drop(&mut self) {
        haider_platform::release_process_group(self.0);
    }
}

fn powershell_literal(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

async fn wait_for_handoff_marker(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(path.exists(), "fixture marker never appeared: {path:?}");
}

/// Foreground handoff must retain the same Job Object across broker close,
/// including descendants which a later task cancellation must terminate.
#[tokio::test]
async fn autobackground_handoff_keeps_windows_job_and_cancel_sweeps_descendants() {
    let workspace = tempfile::tempdir().expect("workspace");
    let child_pid_file = workspace.path().join("handoff-child.pid");
    let survived = workspace.path().join("handoff-child-survived.txt");
    let release = workspace.path().join("handoff-release.txt");
    let after = workspace.path().join("handoff-after.txt");
    let starts = workspace.path().join("handoff-starts.txt");
    let child = workspace.path().join("handoff-child.ps1");
    let parent = workspace.path().join("handoff-parent.ps1");
    let powershell = system32().join(r"WindowsPowerShell\v1.0\powershell.exe");
    std::fs::write(
        &child,
        format!(
            "[IO.File]::WriteAllText({}, $PID.ToString())\nStart-Sleep -Seconds 30\n[IO.File]::WriteAllText({}, 'escaped')\n",
            powershell_literal(&child_pid_file),
            powershell_literal(&survived),
        ),
    )
    .expect("write handoff child");
    std::fs::write(
        &parent,
        format!(
            concat!(
                "[IO.File]::AppendAllText({}, \"once`n\")\n",
                "Write-Output 'before-handoff'\n",
                "Start-Process -FilePath {} -ArgumentList @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', '\"{}\"') -NoNewWindow\n",
                "$deadline = [DateTime]::UtcNow.AddSeconds(30)\n",
                "while (!(Test-Path -LiteralPath {}) -and [DateTime]::UtcNow -lt $deadline) {{ Start-Sleep -Milliseconds 20 }}\n",
                "if (!(Test-Path -LiteralPath {})) {{ exit 9 }}\n",
                "Write-Output 'after-handoff'\n",
                "[IO.File]::WriteAllText({}, 'ready')\n",
                "Start-Sleep -Seconds 30\n",
            ),
            powershell_literal(&starts),
            powershell_literal(&powershell),
            child.display().to_string().replace('\'', "''"),
            powershell_literal(&release),
            powershell_literal(&release),
            powershell_literal(&after),
        ),
    )
    .expect("write handoff parent");

    let journal = Arc::new(Mutex::new(Vec::new()));
    let mut broker = EffectBroker::new_at(
        Box::new(Journal(Arc::clone(&journal))),
        workspace.path(),
        SessionId::new("windows-foreground-handoff-session"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    let mut execution = broker
        .process_exec(
            &ProcessExec::new(
                "windows-foreground-handoff",
                format!("& {}", powershell_literal(&parent)),
            ),
            &policy,
            HandoffCas,
            NoopCommandOutputSink,
            ProcessBounds {
                kill_grace: Duration::from_millis(200),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("foreground spawn");
    let pid = u32::try_from(execution.pid()).expect("leader PID");
    let job = haider_platform::process_group(Some(pid)).expect("owned Job");
    let _cleanup = HandoffJob(job);
    let deadline = Instant::now() + Duration::from_secs(30);
    let child_pid = loop {
        if let Ok(contents) = std::fs::read_to_string(&child_pid_file)
            && let Ok(pid) = contents.parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "fixture descendant never launched"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    execution.detach().await.expect("foreground handoff");
    tokio::time::timeout(Duration::from_secs(5), broker.close())
        .await
        .expect("handoff releases broker fence")
        .expect("broker close");
    assert_eq!(
        execution.pid(),
        i32::try_from(pid).expect("same leader PID")
    );
    assert!(haider_platform::process_group_exists(job).expect("Job remains owned"));
    for member in [pid, child_pid] {
        let state = haider_platform::windows_process_state(member)
            .expect("probe handoff member")
            .expect("member exists after broker close");
        assert!(
            state.alive && state.in_any_job,
            "handoff lost Job member {member}: {state:?}"
        );
    }
    std::fs::write(&release, b"continue").expect("release parent");
    wait_for_handoff_marker(&after).await;
    execution.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), execution.wait())
        .await
        .expect("cancellation settles")
        .expect("process result");
    assert_eq!(result.status, ToolStatus::Cancelled);
    assert_eq!(result.limit_reached, None);
    let output: Vec<u8> = result
        .inline_output
        .iter()
        .flat_map(|chunk| BASE64.decode(&chunk.chunk_b64).expect("output base64"))
        .collect();
    let output = String::from_utf8(output).expect("fixture output");
    for marker in ["before-handoff", "after-handoff"] {
        assert_eq!(
            output.matches(marker).count(),
            1,
            "lost or duplicated output: {output:?}"
        );
    }
    for member in [pid, child_pid] {
        assert!(
            haider_platform::windows_process_state(member)
                .expect("probe cancelled member")
                .is_none_or(|state| !state.alive),
            "Job member survived cancellation: {member}"
        );
    }
    assert!(!survived.exists(), "descendant escaped the transferred Job");
    assert_eq!(
        std::fs::read_to_string(&starts).expect("start counter"),
        "once\n"
    );
    let phases = journal.lock().expect("journal");
    assert_eq!(
        phases
            .iter()
            .filter(|event| matches!(
                event,
                EventPayload::Effect(haider_protocol::effect::EffectPhase::Intent(_))
            ))
            .count(),
        1
    );
    assert_eq!(
        phases
            .iter()
            .filter(|event| matches!(
                event,
                EventPayload::Effect(haider_protocol::effect::EffectPhase::Outcome { .. })
            ))
            .count(),
        1
    );
}

async fn windows_background_owners_dead_within(pids: &[u32], duration: Duration) -> bool {
    tokio::time::timeout(duration, async {
        loop {
            if pids.iter().all(|pid| {
                haider_platform::windows_process_state(*pid)
                    .is_ok_and(|state| state.is_none_or(|state| !state.alive))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

async fn verify_abandoned_windows_background_owner(supervised: bool) {
    let workspace = tempfile::tempdir().expect("workspace");
    let child_pid_file = workspace.path().join("background-owner-child.pid");
    let powershell = system32().join("WindowsPowerShell/v1.0/powershell.exe");
    // A self-expiring child and the exact Job token both bound fixture cleanup.
    let child_script = format!(
        "[IO.File]::WriteAllText({}, ([string]$PID + [char]10)); Start-Sleep -Seconds 45",
        powershell_literal(&child_pid_file),
    );
    let child_bytes: Vec<_> = child_script
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let command = format!(
        "$child = Start-Process -FilePath {} -ArgumentList @('-NoProfile', '-NonInteractive', '-EncodedCommand', '{}') -NoNewWindow -PassThru; Write-Output 'owner-ready'; $child.WaitForExit()",
        powershell_literal(&powershell),
        BASE64.encode(child_bytes),
    );
    let mut broker = EffectBroker::new_at(
        Box::new(Journal::default()),
        workspace.path(),
        SessionId::new("windows-background-owner"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    let operation = BackgroundExec::new(
        ProcessExec::new("windows-background-owner", &command),
        default_task_name(&command),
    )
    .expect("background operation");
    let spawn = broker
        .process_exec_background(&operation, &policy)
        .await
        .expect("background spawn");
    let leader = u32::try_from(spawn.pid).expect("leader PID");
    let cleanup = HandoffJob(haider_platform::process_group(Some(leader)).expect("owned Job"));
    let deadline = Instant::now() + Duration::from_secs(30);
    let child = loop {
        if let Ok(contents) = std::fs::read_to_string(&child_pid_file)
            && let Some(pid) = contents
                .strip_suffix('\n')
                .and_then(|pid| pid.parse::<u32>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "fixture descendant never became ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let members = [leader, child];
    let closed = broker.close().await;
    let alive_before_release = members.iter().all(|pid| {
        haider_platform::windows_process_state(*pid)
            .is_ok_and(|state| state.is_some_and(|state| state.alive))
    });
    let (supervision_started, cancelled) = if supervised {
        let (_keep_kill_sender, signal) = task_kill_channel();
        let output = shared_task_output(1024, 128);
        let mut task = tokio::spawn(supervise_background(
            spawn,
            signal,
            Arc::clone(&output),
            Duration::from_millis(200),
        ));
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if haider_tools::lock_task_output(&output).captured_bytes() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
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
        windows_background_owners_dead_within(&members, Duration::from_secs(5)).await;
    // This token cannot refer to a recycled PID or another lane's Job. Capture
    // the regression verdict before closing it, so cleanup cannot hide a leak.
    drop(cleanup);
    let cleanup_done =
        windows_background_owners_dead_within(&members, Duration::from_secs(5)).await;
    assert!(
        cleanup_done,
        "owned Windows fixture must be gone before assertions"
    );
    assert!(closed.expect("broker close").leaked_processes.is_empty());
    assert!(
        alive_before_release,
        "turn close must preserve both Job members"
    );
    assert!(
        supervision_started && cancelled,
        "exercise the owner-release boundary"
    );
    assert!(
        dead_before_cleanup,
        "abandoning background ownership leaked its Windows Job (supervised={supervised})"
    );
}

#[tokio::test]
async fn autobackground_windows_owner_drop_before_supervision_kills_job() {
    verify_abandoned_windows_background_owner(false).await;
}

#[tokio::test]
async fn autobackground_windows_owner_abort_before_reap_kills_job() {
    verify_abandoned_windows_background_owner(true).await;
}
