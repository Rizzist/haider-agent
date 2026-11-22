//! Linux cleanup requires an empty live-member scan, with the leader pinned.
#![allow(clippy::expect_used)]

use super::*;
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type CleanupProbe = Arc<dyn Fn(ProcessGroup) -> std::io::Result<bool> + Send + Sync>;

tokio::task_local! {
    static CLEANUP_PROBE: CleanupProbe;
}

pub(super) fn probe_override(group: ProcessGroup) -> Option<std::io::Result<bool>> {
    CLEANUP_PROBE.try_with(|probe| probe(group)).ok()
}

#[derive(Debug)]
struct NoopJournal;

#[async_trait::async_trait]
impl crate::broker::JournalSink for NoopJournal {
    async fn append(&mut self, _payload: haider_protocol::EventPayload) -> ToolResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn linux_background_completion_waits_for_a_positive_cleanup_probe() {
    use crate::tasks::{
        BackgroundExec, shared_task_output, supervise_background, task_kill_channel,
    };

    let workspace = tempfile::tempdir().expect("workspace");
    let mut broker = crate::broker::EffectBroker::new_at(
        Box::new(NoopJournal),
        workspace.path(),
        haider_protocol::ids::SessionId::new("background-uncertain-cleanup"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let mut policy = crate::broker::PermissionPolicy::default();
    policy.allow(haider_protocol::effect::EffectClass::ProcessExec);
    let operation = BackgroundExec::new(
        ProcessExec::new(
            "background-uncertain-cleanup",
            "trap '' TERM; exec 1>/dev/null 2>&1; : > cleanup-ready; exec sleep 30",
        ),
        "background-uncertain-cleanup",
    )
    .expect("operation");
    let spawn = broker
        .process_exec_background(&operation, &policy)
        .await
        .expect("owned process");
    let group =
        haider_platform::process_group(u32::try_from(spawn.pid).ok()).expect("original group");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !workspace.path().join("cleanup-ready").exists() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("leader ignores TERM and closes output before cleanup");

    let allow_confirmation = Arc::new(AtomicBool::new(false));
    let uncertain_probe = Arc::new(tokio::sync::Notify::new());
    let allow = Arc::clone(&allow_confirmation);
    let entered = Arc::clone(&uncertain_probe);
    let probe: CleanupProbe = Arc::new(move |observed_group| {
        assert_eq!(
            observed_group, group,
            "probe retains the original authority"
        );
        if !allow.load(Ordering::SeqCst) {
            entered.notify_one();
            return Err(std::io::Error::other("controlled procfs uncertainty"));
        }
        haider_platform::process_group_has_live_member(observed_group)
    });
    let (kill, signal) = task_kill_channel();
    kill.kill();
    let mut supervision = Box::pin(CLEANUP_PROBE.scope(
        probe,
        supervise_background(
            spawn,
            signal,
            shared_task_output(1024, 64),
            Duration::from_millis(10),
        ),
    ));
    let (waited_for_confirmation, status) =
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            let premature = tokio::select! {
                biased;
                status = &mut supervision => Some(status),
                () = uncertain_probe.notified() => None,
            };
            // Release inspection before asserting, so even a broken mutation
            // finishes and reaps its finite fixture. There is no post-result
            // liveness retry that can change the sampled completion boundary.
            allow_confirmation.store(true, Ordering::SeqCst);
            match premature {
                Some(status) => (false, status),
                None => (true, supervision.await),
            }
        })
        .await
        .expect("background completion stays bounded");
    let closed = broker.close().await.expect("broker closes");
    assert!(
        waited_for_confirmation,
        "background completion must wait for a positive cleanup probe"
    );
    assert!(status.killed && status.fault.is_none(), "{status:?}");
    assert!(closed.leaked_processes.is_empty());
}

#[tokio::test(start_paused = true)]
async fn linux_cleanup_retries_uncertain_probes_and_never_confirms_them() {
    let started = tokio::time::Instant::now();
    let mut probes = 0;
    assert!(
        confirm_group_cleanup(|| {
            probes += 1;
            match probes {
                1 => Err(std::io::Error::other("procfs temporarily unreadable")),
                2 => Ok(true), // Includes conservative/uncertain procfs rows.
                _ => Ok(false),
            }
        })
        .await
    );
    assert_eq!(probes, 3, "only the empty scan confirms cleanup");
    assert_eq!(started.elapsed(), Duration::from_millis(2));

    for uncertain_error in [false, true] {
        let started = tokio::time::Instant::now();
        assert!(
            !confirm_group_cleanup(|| {
                if uncertain_error {
                    Err(std::io::Error::other("procfs unavailable"))
                } else {
                    Ok(true)
                }
            })
            .await,
            "neither live members nor persistent uncertainty confirm cleanup"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }
}

struct PinnedGroup {
    child: Child,
    group: ProcessGroup,
    pid: Pid,
}

impl PinnedGroup {
    fn new(exited_leader: bool) -> Self {
        let mut command = std::process::Command::new("/usr/bin/perl");
        command.args([
            "-e",
            "$|=1; $SIG{TERM}='IGNORE'; \
             for (1..24) { \
               $pid=fork; die $! unless defined $pid; \
               if (!$pid) { print q(r); close STDOUT; close STDERR; \
                 alarm 30; while (<STDIN>) {} exit 0; } \
             } \
             print q(r); close STDOUT; close STDERR; \
             exit 0 if $ARGV[0]; alarm 30; while (<STDIN>) {}",
            if exited_leader { "1" } else { "0" },
        ]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().expect("spawn pinned group");
        let pid = haider_platform::process_id(Some(child.id())).expect("leader pid");
        let group = haider_platform::register_process_group(child.id()).expect("original group");
        let mut ready = [0; 25];
        let mut stdout = child.stdout.take().expect("readiness pipe");
        stdout
            .read_exact(&mut ready)
            .expect("all group members started");
        assert_eq!(ready, [b'r'; 25]);
        let mut trailing = Vec::new();
        stdout
            .read_to_end(&mut trailing)
            .expect("every member closed its output before cleanup");
        assert!(trailing.is_empty());
        Self { child, group, pid }
    }

    async fn wait_for_leader_exit(&self) {
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !haider_platform::process_leader_exited(self.pid).expect("pinned leader") {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("leader exits without reaping descendants");
    }
}

impl Drop for PinnedGroup {
    fn drop(&mut self) {
        let _ = haider_platform::signal_process_group(self.group, Signal::KILL);
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn linux_kill_confirms_multiple_closed_pipe_descendants_with_pinned_authority() {
    let control = PinnedGroup::new(false);
    for exited_leader in [false, true] {
        for _ in 0..16 {
            let fixture = PinnedGroup::new(exited_leader);
            if exited_leader {
                fixture.wait_for_leader_exit().await;
            }
            assert!(
                haider_platform::process_group_has_live_member(fixture.group)
                    .expect("live descendants")
            );
            kill_group_for_sweep(fixture.group, fixture.pid, exited_leader)
                .await
                .expect("KILL confirms cleanup");
            // These are immediate observations. In particular, no leader wait,
            // pipe EOF or post-result retry can satisfy the group assertion.
            assert!(haider_platform::process_leader_exited(fixture.pid).expect("unreaped leader"));
            assert!(
                !haider_platform::process_group_has_live_member(fixture.group)
                    .expect("member scan"),
                "accepted KILL must not report cleanup while any member remains live"
            );
            // WNOWAIT still succeeds: the original Child was not reaped, so
            // its PID/PGID cannot be reused during confirmation. A separate
            // live group also proves cleanup never broadens its authority.
            assert!(haider_platform::process_leader_exited(fixture.pid).expect("identity pinned"));
            assert!(
                haider_platform::process_group_has_live_member(control.group).expect("other group")
            );
            assert!(!haider_platform::process_leader_exited(control.pid).expect("other leader"));
        }
    }
}
