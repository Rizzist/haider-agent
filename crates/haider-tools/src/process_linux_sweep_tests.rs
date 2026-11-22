//! Linux cleanup requires an empty live-member scan, with the leader pinned.
#![allow(clippy::expect_used)]

use super::*;
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Stdio};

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
