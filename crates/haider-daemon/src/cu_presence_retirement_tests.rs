#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::*;
use std::future::Future;
use std::sync::atomic::AtomicUsize;
use tokio::sync::watch;

struct RetiringRenderer {
    capturable: bool,
    retirement: Option<Retirement>,
    fail_show: bool,
}

impl PresenceRenderer for RetiringRenderer {
    fn send(&mut self, command: &PresenceCommand) -> bool {
        !(self.fail_show && matches!(command, PresenceCommand::Show { .. }))
    }

    fn capturable(&self) -> bool {
        self.capturable
    }

    fn retirement(&self) -> Option<Retirement> {
        self.retirement.clone()
    }
}

fn fixture(
    surface: PresenceSurface,
    retiring: Vec<Retirement>,
    replacement_capturable: bool,
) -> Arc<CuPresence> {
    let presence = CuPresence::new(Duration::from_secs(30), Duration::from_secs(30));
    let generation = AtomicUsize::new(0);
    presence.register_renderer(
        surface,
        Arc::new(move |_| {
            let retired = retiring
                .get(generation.fetch_add(1, Ordering::SeqCst))
                .cloned();
            Some(Box::new(RetiringRenderer {
                capturable: retired.is_some() || replacement_capturable,
                retirement: retired,
                fail_show: false,
            }) as Box<dyn PresenceRenderer>)
        }),
    );
    presence
}

fn lease(presence: &Arc<CuPresence>, key: &str) -> PresenceLease {
    PresenceLease::new(Arc::clone(presence), key.into(), Arc::new(|| {}))
}

async fn show(presence: &Arc<CuPresence>, key: &str) -> PresenceLease {
    let lease = lease(presence, key);
    drop(
        lease
            .begin_computer(
                &ComputerAction::Screenshot,
                None,
                &haider_tools::ComputerCancelToken::new(),
            )
            .await
            .unwrap(),
    );
    lease
}

async fn pending(capture: std::pin::Pin<&mut impl Future<Output = Result<RevealGuard, String>>>) {
    let mut capture = capture;
    std::future::poll_fn(|context| {
        assert!(
            capture.as_mut().poll(context).is_pending(),
            "retired UI is not yet absent"
        );
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn capture_waits_for_retired_ui_with_capturable_excluded_or_missing_replacement() {
    for replacement in [None, Some(false), Some(true)] {
        let (retired, receipt) = watch::channel(None);
        let presence = fixture(
            PresenceSurface::Screen,
            vec![receipt],
            replacement == Some(true),
        );
        show(&presence, "old").await.end(false);
        let current = if replacement.is_some() {
            Some(show(&presence, "new").await)
        } else {
            None
        };
        let capture_lease = lease(&presence, "capture");
        let capture = capture_lease.conceal_for_capture();
        tokio::pin!(capture);
        pending(capture.as_mut()).await;
        if replacement == Some(true) {
            let seq = lock(&presence.state).captures[&PresenceSurface::Screen]
                .request
                .unwrap()
                .0;
            presence.on_event(PresenceSurface::Screen, PresenceEvent::Ack { seq });
            pending(capture.as_mut()).await;
        }

        // A wait for retired UI must leave Stop and other state readers free.
        let reader_presence = Arc::clone(&presence);
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            sender.send(reader_presence.is_stopped("capture")).unwrap();
        });
        let read = receiver.recv_timeout(Duration::from_secs(2));
        retired.send_replace(Some(Instant::now()));
        let guard = capture.await.expect("confirmed retirement permits capture");
        drop(guard);
        reader.join().unwrap();
        assert_eq!(read, Ok(false));
        assert_eq!(presence.capture_holders(PresenceSurface::Screen), 0);
        drop(current);
    }
}

#[tokio::test]
async fn every_retired_helper_must_complete_before_capture() {
    let (first, first_receipt) = watch::channel(None);
    let (second, second_receipt) = watch::channel(None);
    let presence = fixture(
        PresenceSurface::Screen,
        vec![first_receipt, second_receipt],
        false,
    );
    show(&presence, "first").await.end(false);
    show(&presence, "second").await.end(false);
    let _current = show(&presence, "current").await;
    let capture_lease = lease(&presence, "capture");
    let capture = capture_lease.conceal_for_capture();
    tokio::pin!(capture);
    pending(capture.as_mut()).await;
    first.send_replace(Some(Instant::now()));
    pending(capture.as_mut()).await;
    second.send_replace(Some(Instant::now()));
    drop(capture.await.unwrap());
    assert_eq!(presence.capture_holders(PresenceSurface::Screen), 0);
}

#[tokio::test]
async fn replacement_during_retirement_wait_cannot_skip_the_new_retirement() {
    let (first, first_receipt) = watch::channel(None);
    let (second, second_receipt) = watch::channel(None);
    let presence = fixture(
        PresenceSurface::Screen,
        vec![first_receipt, second_receipt],
        false,
    );
    show(&presence, "first").await.end(false);
    let second_lease = show(&presence, "second").await;
    let capture_lease = lease(&presence, "capture");
    let capture = capture_lease.conceal_for_capture();
    tokio::pin!(capture);
    pending(capture.as_mut()).await;
    second_lease.end(false);
    let _current = show(&presence, "current").await;
    first.send_replace(Some(Instant::now()));
    pending(capture.as_mut()).await;
    second.send_replace(Some(Instant::now()));
    drop(capture.await.unwrap());
}

#[tokio::test]
async fn unconfirmed_retirement_refuses_capture_and_releases_its_hold() {
    for closed in [true, false] {
        let (retired, receipt) = watch::channel(None);
        let presence = fixture(PresenceSurface::Screen, vec![receipt], false);
        show(&presence, "old").await.end(false);
        let retired = if closed {
            drop(retired);
            None
        } else {
            Some(retired)
        };
        let capture_lease = lease(&presence, "capture");
        let result = tokio::time::timeout(
            PRESENCE_STARTUP_TIMEOUT + CONCEAL_ACK_TIMEOUT + Duration::from_secs(10),
            capture_lease.conceal_for_capture(),
        )
        .await
        .expect("retirement cannot make capture unbounded");
        assert!(
            result.is_err(),
            "a missing retirement receipt is not absence proof"
        );
        assert_eq!(presence.capture_holders(PresenceSurface::Screen), 0);
        drop(retired);
    }
}

#[tokio::test]
async fn late_retirement_cannot_admit_an_expired_holder_or_poison_a_newer_one() {
    let (retired, receipt) = watch::channel(None);
    let presence = fixture(PresenceSurface::Screen, vec![receipt], false);
    show(&presence, "old").await.end(false);
    let older_lease = lease(&presence, "older");
    let older = older_lease.conceal_for_capture();
    tokio::pin!(older);
    pending(older.as_mut()).await;
    // Only the waiter is parked. The receipt must keep its own clock even
    // when watch and timeout are both ready when the caller resumes.
    std::thread::sleep(PRESENCE_STARTUP_TIMEOUT + CONCEAL_ACK_TIMEOUT + Duration::from_millis(50));
    let newer_lease = lease(&presence, "newer");
    let newer = newer_lease.conceal_for_capture();
    tokio::pin!(newer);
    pending(newer.as_mut()).await;
    retired.send_replace(Some(Instant::now()));
    assert!(
        older.await.is_err(),
        "late proof cannot authorize the older capture"
    );
    drop(
        newer
            .await
            .expect("the later holder still has its own retirement budget"),
    );
    assert_eq!(presence.capture_holders(PresenceSurface::Screen), 0);
}

#[tokio::test]
async fn cancellation_during_retirement_wait_releases_the_capture_hold() {
    let (retired, receipt) = watch::channel(None);
    let presence = fixture(PresenceSurface::Screen, vec![receipt], false);
    show(&presence, "old").await.end(false);
    let capture_lease = lease(&presence, "capture");
    let mut capture = Box::pin(capture_lease.conceal_for_capture());
    pending(capture.as_mut()).await;
    assert_eq!(presence.capture_holders(PresenceSurface::Screen), 1);
    drop(capture);
    assert_eq!(presence.capture_holders(PresenceSurface::Screen), 0);
    retired.send_replace(Some(Instant::now()));
    drop(capture_lease.conceal_for_capture().await.unwrap());
}

#[tokio::test]
async fn failed_initial_show_still_tracks_the_uninstalled_renderers_retirement() {
    let (retired, receipt) = watch::channel(None);
    let presence = CuPresence::new(Duration::from_secs(30), Duration::from_secs(30));
    presence.register_renderer(
        PresenceSurface::Screen,
        Arc::new(move |_| {
            Some(Box::new(RetiringRenderer {
                capturable: true,
                retirement: Some(receipt.clone()),
                fail_show: true,
            }) as Box<dyn PresenceRenderer>)
        }),
    );
    presence.dispatch(
        &mut lock(&presence.state),
        vec![PresenceCommand::Pointer {
            surface: PresenceSurface::Screen,
            seq: 1,
            mark: PresenceMark::Observe,
            point: None,
        }],
    );
    assert!(
        !lock(&presence.state)
            .renderers
            .contains_key(&PresenceSurface::Screen)
    );
    let capture_lease = lease(&presence, "capture");
    let capture = capture_lease.conceal_for_capture();
    tokio::pin!(capture);
    pending(capture.as_mut()).await;
    retired.send_replace(Some(Instant::now()));
    drop(capture.await.unwrap());
}

#[tokio::test]
async fn completed_and_other_surface_retirements_do_not_block_capture() {
    let (retired, receipt) = watch::channel(Some(Instant::now()));
    drop(retired);
    let presence = fixture(PresenceSurface::Screen, vec![receipt], false);
    show(&presence, "old").await.end(false);
    drop(
        lease(&presence, "capture")
            .conceal_for_capture()
            .await
            .unwrap(),
    );

    for surface in [PresenceSurface::Phone, PresenceSurface::Browser] {
        let (retired, receipt) = watch::channel(None);
        let presence = fixture(surface, vec![receipt], false);
        presence
            .begin(
                "other",
                surface,
                PresenceMark::Observe,
                None,
                Arc::new(|| {}),
                Arc::new(|| {}),
                None,
            )
            .unwrap();
        presence.end("other", PresenceEndReason::RunEnded);
        drop(
            lease(&presence, "capture")
                .conceal_for_capture()
                .await
                .unwrap(),
        );
        assert_eq!(lock(&presence.state).retiring[&surface].pending.len(), 1);
        retired.send_replace(Some(Instant::now()));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn real_helper_exit_produces_the_retirement_receipt_and_close_is_idempotent() {
    for stubborn in [false, true] {
        let script = if stubborn {
            "exec sleep 60"
        } else {
            "while IFS= read -r line; do :; done"
        };
        let mut helper = overlay::spawn_program(
            std::path::Path::new("/bin/sh"),
            &["-c".into(), script.into()],
            Arc::new(|_| {}),
        )
        .unwrap();
        helper.close();
        let mut retired = helper
            .retirement()
            .expect("owned process retirement receipt");
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            retired.wait_for(|done| done.is_some()),
        )
        .await
        .expect("owned helper cleanup is bounded");
        if cfg!(target_os = "linux") && stubborn {
            assert!(
                result.is_err(),
                "killing a notification helper cannot prove popup absence"
            );
        } else {
            assert!(
                result.is_ok(),
                "reaped native windows or successful cleanup are retired"
            );
            drop(result);
            helper.close();
            assert!(
                helper.retirement().unwrap().borrow().is_some(),
                "close must retain confirmed retirement"
            );
        }
    }
}
