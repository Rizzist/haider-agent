#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::*;
use std::io::{BufRead, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use zbus::object_server::SignalEmitter;

struct ChildGuard(Child);

impl std::ops::Deref for ChildGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[derive(Default)]
struct FakeNotifications {
    next: AtomicU32,
    posted: Arc<Mutex<Vec<(u32, String, String)>>>,
    stop_on_close: Arc<AtomicBool>,
    delay_close: Arc<AtomicBool>,
    reject_close: Arc<AtomicBool>,
    reject_notify: Arc<AtomicBool>,
    zero_notification_id: Arc<AtomicBool>,
    closed: Arc<Mutex<Vec<u32>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["actions", "body"]
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        assert!(actions.iter().any(|action| action == "stop"));
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.posted
            .lock()
            .unwrap()
            .push((id, summary.into(), body.into()));
        // Deliberately record the post before the bad reply: a failed RPC
        // outcome does not prove the server left the screen unchanged.
        if self.reject_notify.load(Ordering::SeqCst) {
            Err(zbus::fdo::Error::Failed(
                "synthetic Notify reply failure".into(),
            ))
        } else {
            Ok(if self.zero_notification_id.load(Ordering::SeqCst) {
                0
            } else {
                id
            })
        }
    }

    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        if self.reject_close.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("synthetic close refusal".into()));
        }
        if self.delay_close.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        if self.stop_on_close.load(Ordering::SeqCst) {
            // The signal is on the bus before the method reply, which is the
            // exact queued-click interleaving the helper must preserve.
            Self::action_invoked(&emitter, id, "stop").await.unwrap();
        }
        self.closed.lock().unwrap().push(id);
        Ok(())
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;
}

fn command(child: &mut Child, value: &PresenceCommand) {
    writeln!(
        child.stdin.as_mut().unwrap(),
        "{}",
        serde_json::to_string(value).unwrap()
    )
    .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
}

async fn until<F: Fn() -> bool>(condition: F) {
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for fake notification server/helper");
}

async fn ack_time(
    helper: &mut Child,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    value: &PresenceCommand,
    seq: u64,
) -> Duration {
    let start = Instant::now();
    command(helper, value);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.expect("helper stdout closed before Ack");
            if serde_json::from_str::<PresenceEvent>(&line).ok() == Some(PresenceEvent::Ack { seq })
            {
                return start.elapsed();
            }
        }
    })
    .await
    .expect("production helper Ack")
}

async fn notification_bus(server: FakeNotifications) -> (ChildGuard, zbus::Connection, String) {
    let mut bus = ChildGuard(
        Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon"),
    );
    let mut address = String::new();
    std::io::BufReader::new(bus.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim().to_owned();
    assert!(!address.is_empty());
    let connection = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name(DESTINATION)
        .unwrap()
        .serve_at(PATH, server)
        .unwrap()
        .build()
        .await
        .unwrap();
    (bus, connection, address)
}

async fn spawn_helper(address: &str) -> (ChildGuard, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let exe = std::env::current_exe().unwrap();
    let mut helper = ChildGuard(
        Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "presence::overlay_linux::dbus_tests::linux_helper_child_entry",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("HAIDER_LINUX_HELPER_TEST_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let stdout = helper.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // The helper must have connected and subscribed to ActionInvoked before
    // commands are sent. `ready` is its real wire event.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if rx.recv().await.unwrap().contains("\"event\":\"ready\"") {
                break;
            }
        }
    })
    .await
    .expect("helper ready");
    (helper, rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dbus-daemon; run explicitly in the Linux validation container"]
async fn linux_helper_eof_confirms_cleanup_and_refuses_a_failed_notification_close() {
    for (reject_close, bad_notify) in [(false, 0), (true, 0), (false, 1), (false, 2)] {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(Mutex::new(Vec::new()));
        let server = FakeNotifications {
            posted: Arc::clone(&posted),
            closed: Arc::clone(&closed),
            reject_close: Arc::new(AtomicBool::new(reject_close)),
            reject_notify: Arc::new(AtomicBool::new(bad_notify == 1)),
            zero_notification_id: Arc::new(AtomicBool::new(bad_notify == 2)),
            ..Default::default()
        };
        let (_bus, _connection, address) = notification_bus(server).await;
        let (mut helper, mut rx) = spawn_helper(&address).await;
        command(
            &mut helper,
            &PresenceCommand::Show {
                surface: super::super::PresenceSurface::Screen,
                label: "private cleanup fixture".into(),
            },
        );
        until(|| posted.lock().unwrap().len() == 1).await;
        if bad_notify != 0 {
            command(
                &mut helper,
                &PresenceCommand::Conceal {
                    surface: super::super::PresenceSurface::Screen,
                    seq: 9876,
                },
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let line = rx
                        .recv()
                        .await
                        .expect("unknown notification must refuse Conceal");
                    let event = serde_json::from_str::<PresenceEvent>(&line).ok();
                    assert_ne!(
                        event,
                        Some(PresenceEvent::Ack { seq: 9876 }),
                        "an untrackable notification must never authorize capture"
                    );
                    if matches!(event, Some(PresenceEvent::ConcealFailed { seq: 9876, .. })) {
                        break;
                    }
                }
            })
            .await
            .expect("untrackable notification refusal");
        }
        let started = Instant::now();
        drop(helper.stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = helper.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("helper must finish bounded EOF cleanup");
        let cleanup_failed = reject_close || bad_notify != 0;
        assert_eq!(
            status.code(),
            Some(if cleanup_failed { 70 } else { 0 }),
            "successful process exit must certify notification cleanup"
        );
        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            while let Some(line) = rx.recv().await {
                if let Ok(event) = serde_json::from_str::<PresenceEvent>(&line) {
                    events.push(event);
                }
            }
            events
        })
        .await
        .unwrap();
        if cleanup_failed {
            assert!(closed.lock().unwrap().is_empty());
            let expected = if reject_close {
                "synthetic close refusal"
            } else {
                "notification outcome could not be verified"
            };
            assert!(events.iter().any(|event| matches!(event,
                PresenceEvent::Error { message } if message.contains(expected))));
        } else {
            assert_eq!(*closed.lock().unwrap(), vec![posted.lock().unwrap()[0].0]);
            assert!(
                started.elapsed() >= Duration::from_millis(180),
                "shutdown of a real popup owes the compositor settle"
            );
        }
    }
}

/// Runs only in the child process spawned by the real-loop test.
#[test]
#[ignore = "launched by linux_real_helper_queues_stop_before_close_reply"]
fn linux_helper_child_entry() {
    if std::env::var_os("HAIDER_LINUX_HELPER_TEST_CHILD").is_some() {
        std::process::exit(run());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dbus-daemon; run explicitly in the Linux validation container"]
async fn linux_real_helper_queues_stop_before_close_reply() {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let stop_on_close = Arc::new(AtomicBool::new(false));
    let delay_close = Arc::new(AtomicBool::new(false));
    let server = FakeNotifications {
        next: AtomicU32::new(0),
        posted: Arc::clone(&posted),
        stop_on_close: Arc::clone(&stop_on_close),
        delay_close: Arc::clone(&delay_close),
        ..Default::default()
    };
    let (_bus, connection, address) = notification_bus(server).await;
    let (mut helper, mut rx) = spawn_helper(&address).await;
    let screen = super::super::PresenceSurface::Screen;
    let show = |label: &str| PresenceCommand::Show {
        surface: screen,
        label: label.into(),
    };
    command(&mut helper, &show("generation one"));
    until(|| posted.lock().unwrap().len() == 1).await;
    let stale_id = posted.lock().unwrap()[0].0;
    // Exercise the actual D-Bus loop, not only its posting state. Observe-only
    // capture bursts announce once; the first close is the only settle owed.
    let mut conceal_times = Vec::new();
    let mut pointer_times = Vec::new();
    let mut paired_overheads = Vec::new();
    for seq in 800..810 {
        // Pointer/Observe has the same stdin/stdout scheduling cost but owes
        // no settle. Alternate the order to avoid attributing load drift to
        // Conceal. This reaches production's notifier.id -> had_popup seam.
        let pointer = PresenceCommand::Pointer {
            surface: screen,
            seq: seq + 100,
            mark: PresenceMark::Observe,
            point: None,
        };
        let before = if seq % 2 == 1 {
            Some(ack_time(&mut helper, &mut rx, &pointer, seq + 100).await)
        } else {
            None
        };
        let elapsed = ack_time(
            &mut helper,
            &mut rx,
            &PresenceCommand::Conceal {
                surface: screen,
                seq,
            },
            seq,
        )
        .await;
        command(&mut helper, &PresenceCommand::Reveal { surface: screen });
        let baseline = match before {
            Some(elapsed) => elapsed,
            None => ack_time(&mut helper, &mut rx, &pointer, seq + 100).await,
        };
        if seq == 800 {
            assert!(
                elapsed >= Duration::from_millis(180),
                "a real popup owes settle"
            );
        } else {
            conceal_times.push(elapsed.as_secs_f64() * 1000.0);
            pointer_times.push(baseline.as_secs_f64() * 1000.0);
            paired_overheads.push((elapsed.as_secs_f64() - baseline.as_secs_f64()) * 1000.0);
        }
    }
    paired_overheads.sort_by(f64::total_cmp);
    let median = paired_overheads[paired_overheads.len() / 2];
    eprintln!(
        "LINUX_SETTLE_PAIRS: conceal_ms={conceal_times:?} pointer_ms={pointer_times:?} \
         median_overhead_ms={median:.3} spread_ms={:.3} load={}",
        paired_overheads.last().unwrap() - paired_overheads.first().unwrap(),
        std::fs::read_to_string("/proc/loadavg")
            .expect("load average")
            .trim(),
    );
    assert!(
        median < 100.0,
        "capture-only Conceal must not owe a 200 ms settle: {median:.3} ms"
    );
    // A following ack establishes that the final Reveal was processed.
    command(
        &mut helper,
        &PresenceCommand::Pointer {
            surface: screen,
            seq: 810,
            mark: PresenceMark::Observe,
            point: None,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if rx
                .recv()
                .await
                .unwrap()
                .contains("\"event\":\"ack\",\"seq\":810")
            {
                break;
            }
        }
    })
    .await
    .expect("capture-burst barrier");
    assert_eq!(
        posted.lock().unwrap().len(),
        1,
        "ten captures never re-post"
    );
    eprintln!("LINUX_CAPTURE_BURST: 10 captures, 1 announcement");

    command(
        &mut helper,
        &PresenceCommand::Hide {
            surface: screen,
            reason: super::super::PresenceEndReason::RunEnded,
        },
    );
    command(&mut helper, &show("generation two"));
    until(|| posted.lock().unwrap().len() == 2).await;
    let emitter = SignalEmitter::new(&connection, PATH).unwrap();
    FakeNotifications::action_invoked(&emitter, stale_id, "stop")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    command(
        &mut helper,
        &PresenceCommand::Conceal {
            surface: screen,
            seq: 700,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.unwrap();
            assert!(
                !line.contains("\"event\":\"stop\""),
                "stale id stopped a later generation"
            );
            if line.contains("\"event\":\"ack\",\"seq\":700") {
                break;
            }
        }
    })
    .await
    .expect("conceal ack");
    command(&mut helper, &show("updated label"));
    command(
        &mut helper,
        &PresenceCommand::Pointer {
            surface: screen,
            seq: 701,
            mark: PresenceMark::Type,
            point: None,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.unwrap();
            if line.contains("\"event\":\"ack\",\"seq\":701") {
                break;
            }
        }
    })
    .await
    .expect("pointer ack while concealed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(posted.lock().unwrap().len(), 2, "no Notify while concealed");
    command(&mut helper, &PresenceCommand::Reveal { surface: screen });
    until(|| posted.lock().unwrap().len() == 3).await;
    let latest = posted.lock().unwrap()[2].clone();
    assert_eq!(latest.1, "updated label");
    assert!(latest.2.contains("Last action: Haider · typing"));
    stop_on_close.store(true, Ordering::SeqCst);
    command(
        &mut helper,
        &PresenceCommand::Conceal {
            surface: screen,
            seq: 702,
        },
    );
    let mut stops = 0;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.unwrap();
            if line.contains("\"event\":\"stop\"") {
                stops += 1;
            }
            if line.contains("\"event\":\"ack\",\"seq\":702") {
                break;
            }
        }
    })
    .await
    .expect("queued Stop and ack");
    if stops == 0 {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rx.recv().await.unwrap().contains("\"event\":\"stop\"") {
                    stops += 1;
                    break;
                }
            }
        })
        .await
        .expect("Stop queued before CloseNotification reply");
    }
    FakeNotifications::action_invoked(&emitter, latest.0, "stop")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(line) = rx.try_recv() {
        if line.contains("\"event\":\"stop\"") {
            stops += 1;
        }
    }
    assert_eq!(stops, 1, "one Stop despite duplicate ActionInvoked");
    assert_eq!(
        posted.lock().unwrap().len(),
        3,
        "concealed Stop cannot re-post"
    );
    stop_on_close.store(false, Ordering::SeqCst);
    command(
        &mut helper,
        &PresenceCommand::Hide {
            surface: screen,
            reason: super::super::PresenceEndReason::RunEnded,
        },
    );
    command(&mut helper, &show("slow close"));
    until(|| posted.lock().unwrap().len() == 4).await;
    delay_close.store(true, Ordering::SeqCst);
    command(
        &mut helper,
        &PresenceCommand::Conceal {
            surface: screen,
            seq: 703,
        },
    );
    let failed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.unwrap();
            assert!(
                !line.contains("\"event\":\"ack\",\"seq\":703"),
                "late close acknowledged"
            );
            if line.contains("\"event\":\"conceal_failed\",\"seq\":703") {
                return line;
            }
        }
    })
    .await
    .expect("slow close must fail closed");
    assert!(failed.contains("timed out"), "{failed}");
    drop(helper.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = helper.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("slow-close helper must finish bounded EOF cleanup");
    // The server stays slow through EOF, so cleanup cannot certify retirement.
    assert_eq!(
        status.code(),
        Some(70),
        "slow-close EOF must refuse to certify cleanup"
    );
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        while let Some(line) = rx.recv().await {
            if let Ok(event) = serde_json::from_str::<PresenceEvent>(&line) {
                events.push(event);
            }
        }
        events
    })
    .await
    .expect("slow-close helper must finish its event stream");
    assert!(
        events.iter().any(|event| matches!(event,
            PresenceEvent::Error { message } if message.contains("close timed out"))),
        "EOF cleanup must report the unverified notification close"
    );
    drop(connection);
}
