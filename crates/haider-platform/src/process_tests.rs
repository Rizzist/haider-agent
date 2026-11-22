#![allow(clippy::expect_used)]

#[test]
fn linux_android_group_probe_resolves_removed_rows_and_retains_visible_uncertainty() {
    for outcome in [
        "empty",
        "malformed",
        "permission",
        "io",
        "missing-file",
        "missing-process",
    ] {
        for presence in ["visible", "removed", "reused"] {
            let root = tempfile::tempdir().expect("synthetic procfs");
            let process_path = root.path().join("42");
            std::fs::create_dir(&process_path).expect("visible process");
            let mut reads = 0;
            let live = super::linux_process_group_has_live_member_with(42, root.path(), |path| {
                reads += 1;
                assert_eq!(path, process_path.join("stat"));
                if presence != "visible" {
                    std::fs::remove_dir(&process_path).expect("task reaped during stat read");
                    if presence == "reused" {
                        std::fs::create_dir(&process_path).expect("new task reused the PID");
                    }
                }
                match outcome {
                    "empty" => Ok(Vec::new()),
                    "malformed" => Ok(b"incomplete stat".to_vec()),
                    "permission" => Err(std::io::ErrorKind::PermissionDenied.into()),
                    "io" => Err(std::io::Error::other("unavailable procfs read")),
                    "missing-file" => Err(std::io::ErrorKind::NotFound.into()),
                    // Linux/Android may return ESRCH after an opened procfs
                    // task is reaped. It is positive disappearance evidence.
                    "missing-process" => Err(std::io::Error::from_raw_os_error(3)),
                    _ => unreachable!("enumerated outcome"),
                }
            })
            .expect("scan remains a conservative observation");
            let missing_read = matches!(outcome, "missing-file" | "missing-process");
            assert_eq!(reads, 1, "the observation adds no read retry");
            assert_eq!(
                live,
                presence != "removed" && !missing_read,
                "outcome={outcome}, presence={presence}: only positive disappearance can resolve uncertainty"
            );
        }
    }
}

#[test]
fn linux_android_group_probe_excludes_pinned_zombie_and_retains_uncertainty() {
    let root = tempfile::tempdir().expect("synthetic procfs");
    let write_stat = |pid: u32, state: char, group: u32| {
        let directory = root.path().join(pid.to_string());
        std::fs::create_dir_all(&directory).expect("process directory");
        std::fs::write(
            directory.join("stat"),
            format!(
                "{pid} (name with ) paren) {state} 1 {group} {}1",
                "0 ".repeat(14)
            ),
        )
        .expect("stat");
    };
    write_stat(42, 'Z', 42);
    write_stat(43, 'S', 43);
    assert!(
        !super::linux_process_group_has_live_member_at(42, root.path()).expect("pinned leader"),
        "an unreaped leader alone must not prevent cleanup from reaching wait"
    );
    write_stat(44, 'S', 42);
    assert!(super::linux_process_group_has_live_member_at(42, root.path()).expect("descendant"));
    write_stat(44, 'Z', 42);
    assert!(!super::linux_process_group_has_live_member_at(42, root.path()).expect("zombie"));
    std::fs::write(root.path().join("44/stat"), b"invalid").expect("uncertain stat");
    assert!(super::linux_process_group_has_live_member_at(42, root.path()).expect("uncertain"));
    write_stat(44, 'X', 42);
    assert!(!super::linux_process_group_has_live_member_at(42, root.path()).expect("dead member"));
    std::fs::remove_file(root.path().join("44/stat")).expect("member reaped during scan");
    assert!(
        !super::linux_process_group_has_live_member_at(42, root.path()).expect("reaped member")
    );
    std::fs::create_dir(root.path().join("44/stat")).expect("unreadable stat fixture");
    assert!(super::linux_process_group_has_live_member_at(42, root.path()).expect("read failure"));
    std::fs::remove_dir(root.path().join("44/stat")).expect("uncertainty resolves");
    write_stat(44, 'S', 99);
    assert!(
        !super::linux_process_group_has_live_member_at(42, root.path()).expect("other live group"),
        "other groups must not prevent confirmed cleanup"
    );
}

#[test]
fn linux_android_group_probe_keeps_zombie_leaders_with_live_workers() {
    let root = tempfile::tempdir().expect("synthetic procfs");
    let process_path = root.path().join("42");
    std::fs::create_dir(&process_path).expect("process directory");
    for state in ['Z', 'X'] {
        for (threads, expected_live) in [
            ("0", false),
            ("1", false),
            ("2", true),
            ("24", true),
            ("unknown", true),
        ] {
            std::fs::write(
                process_path.join("stat"),
                format!("42 (exited main) {state} 1 42 {}{threads}", "0 ".repeat(14)),
            )
            .expect("thread-count fixture");
            assert_eq!(
                super::linux_process_group_has_live_member_at(42, root.path()).expect("group scan"),
                expected_live,
                "state={state}, threads={threads}: a main-thread state alone cannot confirm cleanup"
            );
        }
        std::fs::write(
            process_path.join("stat"),
            format!("42 (partial) {state} 1 42"),
        )
        .expect("missing thread count");
        assert!(
            super::linux_process_group_has_live_member_at(42, root.path())
                .expect("uncertain count"),
            "a missing thread count stays uncertain while the process directory exists"
        );
        let partial = std::fs::read(process_path.join("stat")).expect("partial row");
        assert!(
            !super::linux_process_group_has_live_member_with(42, root.path(), |path| {
                std::fs::remove_file(path).expect("row removed during read");
                std::fs::remove_dir(&process_path).expect("process reaped during read");
                Ok(partial.clone())
            })
            .expect("positive process disappearance"),
            "an incomplete thread count is resolved only after positive disappearance"
        );
        std::fs::create_dir(&process_path).expect("next process fixture");
    }
}

#[cfg(windows)]
#[test]
fn process_exists_reports_current_process_and_rejects_zero() {
    assert!(super::process_exists(std::process::id()));
    assert!(!super::process_exists(0));
}

#[cfg(windows)]
#[test]
fn process_exists_rejects_exited_child_with_retained_handle() {
    let mut child = std::process::Command::new(super::windows_command_interpreter())
        .args(["/d", "/c", "exit /b 0"])
        .spawn()
        .expect("spawn immediate-exit child");
    let pid = child.id();
    assert!(child.wait().expect("reap child").success());
    // `Child` still owns its Windows process handle: existence of the kernel
    // object must not be confused with a process that remains running.
    assert!(!super::process_exists(pid));
    drop(child);
}

#[cfg(windows)]
#[test]
fn process_exists_mapping_rejects_missing_and_retains_query_errors() {
    assert!(!super::windows_process_result_may_be_alive(Ok(None)));
    assert!(!super::windows_process_result_may_be_alive(Ok(Some(
        super::WindowsProcessState {
            alive: false,
            exit_code: Some(0),
            in_any_job: false,
        },
    ))));
    assert!(super::windows_process_result_may_be_alive(Ok(Some(
        super::WindowsProcessState {
            alive: true,
            exit_code: None,
            in_any_job: false,
        },
    ))));
    assert!(!super::windows_process_result_may_be_alive(Err(
        std::io::Error::from_raw_os_error(1168),
    )));
    assert!(super::windows_process_result_may_be_alive(Err(
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    )));
}

#[cfg(all(unix, not(target_os = "espidf")))]
#[allow(unsafe_code)]
fn assert_spawn_closes_inherited_descriptors(test_name: &str, descriptor_count: usize) {
    use std::os::fd::{AsRawFd as _, BorrowedFd};

    const CHILD_DESCRIPTORS: &str = "HAIDER_FD_SWEEP_CHILD_DESCRIPTORS";
    if let Some(descriptors) = std::env::var_os(CHILD_DESCRIPTORS) {
        for descriptor in descriptors.to_string_lossy().split(',') {
            let raw = descriptor
                .parse::<std::os::raw::c_int>()
                .expect("child descriptor");
            // SAFETY: the child only borrows each inherited integer for an
            // EBADF probe and never constructs an owner which could close it.
            let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
            let error = rustix::io::fcntl_getfd(borrowed)
                .expect_err("background-process pre-exec must close inherited descriptor");
            assert_eq!(error, rustix::io::Errno::BADF);
        }
        return;
    }

    let source = std::fs::File::open("/dev/null").expect("open descriptor source");
    let mut planted = Vec::with_capacity(descriptor_count);
    for offset in 0..descriptor_count {
        let minimum = std::os::raw::c_int::try_from(32 + offset).expect("fixture descriptor range");
        let descriptor =
            rustix::io::fcntl_dupfd_cloexec(&source, minimum).expect("plant inherited descriptor");
        rustix::io::fcntl_setfd(&descriptor, rustix::io::FdFlags::empty())
            .expect("clear close-on-exec for inheritance fixture");
        planted.push(descriptor);
    }
    let descriptor_list = planted
        .iter()
        .map(|descriptor| descriptor.as_raw_fd().to_string())
        .collect::<Vec<_>>()
        .join(",");
    let executable = std::env::current_exe().expect("locate platform test binary");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build descriptor fixture runtime");
    let output = runtime.block_on(async {
        let mut command = tokio::process::Command::new(executable);
        command
            .arg(test_name)
            .arg("--nocapture")
            .env(CHILD_DESCRIPTORS, descriptor_list);
        super::configure_background_process(&mut command);
        command
            .output()
            .await
            .expect("spawn descriptor-sweep child")
    });
    assert!(
        output.status.success(),
        "descriptor-sweep child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(all(unix, not(target_os = "espidf")))]
#[test]
fn spawned_child_closes_a_known_inherited_descriptor_above_stdio() {
    assert_spawn_closes_inherited_descriptors(
        "spawned_child_closes_a_known_inherited_descriptor_above_stdio",
        1,
    );
}

#[cfg(all(unix, not(target_os = "espidf")))]
#[test]
fn spawned_child_leaks_none_of_twenty_parent_descriptors() {
    assert_spawn_closes_inherited_descriptors(
        "spawned_child_leaks_none_of_twenty_parent_descriptors",
        20,
    );
}

/// MUTATION CHECK: close inherited descriptors in pre-exec instead of marking
/// them CLOEXEC. That consumes std::process's private exec-error pipe, so this
/// nonexistent executable incorrectly returns `Ok(Child)` instead of ENOENT.
#[cfg(all(unix, not(target_os = "espidf")))]
#[test]
fn background_descriptor_sweep_preserves_synchronous_exec_errors() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build exec-error fixture runtime");
    let error = runtime.block_on(async {
        let mut command =
            tokio::process::Command::new("/haider-fixture-this-executable-must-not-exist-wave-964");
        super::configure_background_process(&mut command);
        command
            .spawn()
            .expect_err("missing executable must fail spawn")
    });
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[cfg(all(unix, not(target_os = "espidf")))]
#[test]
#[allow(unsafe_code)]
fn spawned_daemon_startup_descriptors_survive_the_bounded_sweep() {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    const CHILD_MARKER: &str = "HAIDER_READINESS_SWEEP_CHILD";
    if std::env::var_os(CHILD_MARKER).is_some() {
        for (fd, name) in [(3, "readiness"), (4, "liveness")] {
            // SAFETY: each fixed descriptor is only borrowed for an
            // open-descriptor probe in the spawned child.
            let descriptor = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            rustix::io::fcntl_getfd(descriptor).unwrap_or_else(|_| {
                panic!("{name} descriptor must survive the inherited-fd sweep")
            });
        }
        return;
    }

    let readiness = std::fs::File::open("/dev/null").expect("open readiness source");
    let liveness = std::fs::File::open("/dev/null").expect("open liveness source");
    let readiness_fd = readiness.as_raw_fd();
    let liveness_fd = liveness.as_raw_fd();
    let upper_bound = super::inherited_descriptor_upper_bound();
    let executable = std::env::current_exe().expect("locate platform test binary");
    // SAFETY: std marks pre_exec unsafe because post-fork closures must avoid
    // runtime state; this fixture calls only the audited descriptor installer.
    let output = unsafe {
        std::process::Command::new(executable)
            .arg("spawned_daemon_startup_descriptors_survive_the_bounded_sweep")
            .arg("--nocapture")
            .env(CHILD_MARKER, "1")
            .pre_exec(move || {
                super::install_daemon_spawn_descriptors(
                    Some(readiness_fd),
                    Some(liveness_fd),
                    upper_bound,
                )
            })
            .output()
    }
    .expect("spawn readiness-sweep child");
    assert!(
        output.status.success(),
        "readiness-sweep child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn timed_out_child_wait_does_not_pin_runtime_shutdown() {
    let cat = if cfg!(target_os = "android") {
        "/system/bin/cat"
    } else {
        "/bin/cat"
    };
    let mut child = std::process::Command::new(cat)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn wait fixture");
    let gate = child.stdin.take().expect("child exit gate");
    let monitor = super::ProcessExitMonitor::capture(
        super::ProcessId::from_raw(child.id() as i32).expect("child PID"),
    )
    .expect("pin fixture child");
    let (completed, completion) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build fixture runtime");
        let timed_out = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                super::wait_for_child_exit(child),
            )
            .await
            .is_err()
        });
        drop(runtime);
        let _ = completed.send(timed_out);
    });
    // Runtime shutdown must finish while this exact child is still gated.
    // Always release before asserting, including a blocking-wait mutation.
    let result = completion.recv_timeout(crate::TEST_WAIT_TIMEOUT);
    drop(gate);
    worker.join().expect("runtime fixture thread joins");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("cleanup runtime");
    runtime.block_on(async {
        tokio::time::timeout(crate::TEST_WAIT_TIMEOUT, monitor.wait())
            .await
            .expect("owned fixture child exits")
            .expect("monitor child exit");
    });
    assert!(result.expect("runtime shutdown must not wait for the gated child"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn procfs_exit_monitor_retains_identity_when_pidfd_is_unavailable() {
    let mut child = tokio::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn gated child");
    let gate = child.stdin.take().expect("child exit gate");
    let pid =
        rustix::process::Pid::from_raw(child.id().expect("child PID") as i32).expect("nonzero PID");
    let linux = super::LinuxExitMonitor::capture_proc(pid).expect("retain procfs identity");
    let monitor = super::ProcessExitMonitor { linux };
    let wait = monitor.wait();
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut wait)
            .await
            .is_err()
    );
    drop(gate);
    child.wait().await.expect("reap only owned child");
    tokio::time::timeout(std::time::Duration::from_secs(5), wait)
        .await
        .expect("exit notification deadline")
        .expect("observe retained exit");
}

#[cfg(target_os = "linux")]
#[test]
fn procfs_exit_monitor_observes_zombie_before_reaping() {
    let mut child = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn gated child");
    let pid = rustix::process::Pid::from_raw(child.id() as i32).expect("child PID");
    let super::LinuxExitMonitor::Proc(directory) =
        super::LinuxExitMonitor::capture_proc(pid).expect("retain procfs identity")
    else {
        unreachable!("procfs monitor")
    };
    assert!(!super::proc_directory_exited(&directory).expect("live child"));
    drop(child.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !super::proc_directory_exited(&directory).expect("probe zombie") {
        assert!(std::time::Instant::now() < deadline, "child did not exit");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // A zombie still pins its identity at capture time, matching a pidfd
    // armed on a zombie: the monitor is retained and resolves immediately.
    let super::LinuxExitMonitor::Proc(zombie) =
        super::LinuxExitMonitor::capture_proc(pid).expect("zombie still pins identity")
    else {
        unreachable!("procfs monitor")
    };
    assert!(super::proc_directory_exited(&zombie).expect("zombie reports exited"));
    child.wait().expect("reap child after observing zombie");
    assert!(super::proc_directory_exited(&directory).expect("retained descriptor after reap"));
}

/// MUTATION CHECK: replace either armed kqueue wait with a 50 ms Tokio
/// polling backoff. The observer must deliver the exit without advancing the
/// paused clock, so that mutation cannot reach even its first poll.
#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn armed_kqueue_observes_a_short_command_without_coarse_backoff() {
    use std::future::{Future as _, poll_fn};
    use std::task::Poll;

    // EOF releases a single short-lived child only after both observers are
    // armed. Unlike `sleep 0.005`, this cannot exit during fixture setup on a
    // loaded runner, or let an already-exited probe bypass the kqueue path.
    let mut child = tokio::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn short kqueue fixture");
    let gate = child.stdin.take().expect("retain child exit gate");
    let pid = super::process_id(child.id()).expect("short fixture pid");
    let retained = super::ProcessExitMonitor::capture(pid)
        .expect("arm retained process identity while child is live");

    // Registry #94: watchdog = 30s notification-repair interval / 2 = 15s.
    // It bounds OS scheduling and event delivery strictly before the first
    // kernel repair poll; it is not a command-latency claim. Start it before
    // polling either future, so a late waiter thread cannot earn extra time.
    let watchdog = super::NOTIFICATION_REPAIR_INTERVAL / 2;
    let wall_started = std::time::Instant::now();
    let virtual_started = tokio::time::Instant::now();
    let mut observer = std::pin::pin!(super::observe_process_leader_exit(pid));
    let mut retained = std::pin::pin!(retained.wait());
    poll_fn(|cx| {
        assert!(observer.as_mut().poll(cx).is_pending(), "leader is gated");
        assert!(retained.as_mut().poll(cx).is_pending(), "peer is gated");
        Poll::Ready(())
    })
    .await;
    drop(gate);

    let mut observed = None;
    let mut retained_observed = None;
    let delivered = poll_fn(|cx| {
        if wall_started.elapsed() >= watchdog {
            return Poll::Ready(false);
        }
        if observed.is_none()
            && let Poll::Ready(result) = observer.as_mut().poll(cx)
        {
            observed = Some(result);
        }
        if retained_observed.is_none()
            && let Poll::Ready(result) = retained.as_mut().poll(cx)
        {
            retained_observed = Some(result);
        }
        if observed.is_some() && retained_observed.is_some() {
            return Poll::Ready(true);
        }
        // A runnable task prevents Tokio's paused clock from auto-advancing.
        // Real kernel notifications still wake the two oneshot receivers;
        // any timer-based fallback remains pending, including the 50ms mutant.
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
    let virtual_elapsed = virtual_started.elapsed();
    let wall_elapsed = wall_started.elapsed();
    // A deschedule inside the poll closure must not let a later kernel repair
    // satisfy the event-delivery proof after the watchdog was last checked.
    let delivered = delivered && wall_elapsed < watchdog;
    if !delivered {
        child.start_kill().expect("kill stalled kqueue fixture");
    }
    let status = child.wait().await.expect("reap short kqueue fixture");
    assert!(
        delivered,
        "kqueue delivery before repair: leader={observed:?}, retained={retained_observed:?}, \
         child={status}, wall={wall_elapsed:?}, virtual={virtual_elapsed:?}, watchdog={watchdog:?}"
    );
    assert!(status.success(), "EOF child must exit successfully");
    observed
        .expect("leader delivery")
        .expect("leader exit event");
    retained_observed
        .expect("retained delivery")
        .expect("retained exit event");
    assert_eq!(virtual_elapsed, std::time::Duration::ZERO);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_group_probe_keeps_live_workers_after_main_thread_exit() {
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let script = r#"
import ctypes, os, signal, sys, threading, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
signal.alarm(30)
start = threading.Event()
def worker():
    start.wait()
    deadline = time.monotonic() + 10
    while True:
        data = open('/proc/self/stat', 'rb').read()
        fields = data[data.rfind(b')')+2:].split()
        if fields and fields[0] == b'Z':
            break
        if time.monotonic() > deadline:
            os._exit(72)
        time.sleep(0.001)
    print('worker-ready', flush=True)
    os.close(1)
    os.close(2)
    os.read(0, 1)
threading.Thread(target=worker, daemon=True).start()
start.set()
ctypes.CDLL(None).pthread_exit(None)
"#;
    let mut child = std::process::Command::new("python3")
        .args(["-u", "-c", script])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("owned threaded fixture");
    let pid = child.id();
    let group = super::register_process_group(pid).expect("original group");
    let mut ready = String::new();
    let readiness =
        BufReader::new(child.stdout.take().expect("readiness pipe")).read_line(&mut ready);
    let stat = std::fs::read(format!("/proc/{pid}/stat"));
    let alive = super::process_group_has_live_member(group);
    // Preserve the sampled boundary, then finish the finite owned fixture.
    let _ = super::signal_process_group(group, super::ProcessSignal::KILL);
    child.stdin.take();
    let _ = child.wait();
    readiness.expect("worker readiness");
    assert_eq!(ready.trim(), "worker-ready");
    let stat = stat.expect("pinned main-thread row");
    let fields = stat[stat.iter().rposition(|b| *b == b')').expect("comm") + 2..]
        .split(|b| *b == b' ')
        .collect::<Vec<_>>();
    let threads = std::str::from_utf8(fields[17])
        .expect("thread count")
        .parse::<u32>()
        .expect("numeric thread count");
    eprintln!(
        "THREAD_FIXTURE pid={pid} threads={threads} alive={alive:?} stat={}",
        String::from_utf8_lossy(&stat)
    );
    assert_eq!(fields[0], b"Z", "main thread has exited");
    assert!(
        threads > 1,
        "the worker remains live alongside the main-thread row"
    );
    assert!(
        alive.expect("group observation"),
        "a zombie main thread must not hide a live worker"
    );
}
