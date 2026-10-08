use super::*;

#[test]
fn clearing_one_surfaces_pointer_acks_preserves_every_other_surface() {
    for cleared in [
        PresenceSurface::Screen,
        PresenceSurface::Phone,
        PresenceSurface::Browser,
    ] {
        for other in [
            PresenceSurface::Screen,
            PresenceSurface::Phone,
            PresenceSurface::Browser,
        ] {
            if cleared == other {
                continue;
            }
            let (presence, _) = presence_with(cleared, true);
            let factory = lock(&presence.factories).get(&cleared).unwrap().clone();
            presence.register_renderer(other, factory);
            let (stop, _) = counting_hook();
            let mut first = presence
                .begin(
                    "first",
                    cleared,
                    PresenceMark::Click,
                    None,
                    stop.clone(),
                    stop.clone(),
                )
                .unwrap()
                .unwrap();
            let mut second = presence
                .begin(
                    "second",
                    other,
                    PresenceMark::Click,
                    None,
                    stop.clone(),
                    stop,
                )
                .unwrap()
                .unwrap();
            let second_seq = lock(&presence.state)
                .acks
                .iter()
                .find(|(_, (owner, _))| *owner == other)
                .map(|(seq, _)| *seq)
                .unwrap();
            presence.end("first", PresenceEndReason::RunEnded);
            assert_eq!(first.try_recv(), Err(oneshot::error::TryRecvError::Closed));
            assert_eq!(second.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            presence.on_event(cleared, PresenceEvent::Ack { seq: second_seq });
            assert_eq!(
                second.try_recv(),
                Err(oneshot::error::TryRecvError::Empty),
                "wrong surface cannot ack another surface"
            );
            presence.on_event(other, PresenceEvent::Ack { seq: second_seq });
            assert_eq!(second.try_recv(), Ok(()));
        }
    }
}

#[test]
fn blocked_stdin_writer_does_not_hold_the_presence_state_lock() {
    struct BlockingWriter {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl std::io::Write for BlockingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let _ = self.entered.send(());
            self.release
                .recv()
                .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let presence = CuPresence::new(Duration::from_secs(30), Duration::from_secs(1));
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let writer = overlay::spawn_writer(
        BlockingWriter {
            entered: entered_tx,
            release: release_rx,
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    presence.register_renderer(
        PresenceSurface::Screen,
        Arc::new(move |_| {
            Some(Box::new(overlay::OverlayProcess::with_sender(
                writer.clone(),
            )))
        }),
    );
    let (stop, _) = counting_hook();
    let ack = presence
        .begin(
            "write",
            PresenceSurface::Screen,
            PresenceMark::Observe,
            None,
            stop.clone(),
            stop,
        )
        .unwrap();
    assert!(ack.is_none());
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let (read_tx, read) = std::sync::mpsc::channel();
    let reader_presence = presence.clone();
    let reader = std::thread::spawn(move || {
        read_tx
            .send(reader_presence.is_shown(PresenceSurface::Screen))
            .unwrap();
    });
    let outcome = read.recv_timeout(Duration::from_secs(2));
    // Always release the writer before asserting so a failed test cannot strand it.
    drop(release);
    assert_eq!(outcome, Ok(true));
    reader.join().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn helper_startup_has_its_own_bound_and_conceal_wait_starts_at_ready() {
    // 850 ms cold startup exceeds the old 600 ms capture deadline. The
    // separate ack delay also proves it is a fresh deadline after Ready.
    for (startup, ack_delay, emits_ready, expect_ok, block_waiter) in [
        (0.85, 0.30, true, true, false),
        (0.0, 0.0, true, true, false),
        (0.0, 0.85, true, false, false),
        (0.0, 0.0, false, false, false),
        (0.0, 0.20, true, true, true),
        (0.0, 0.85, true, false, true),
    ] {
        let script = format!(
            "sleep {startup}; {}; while IFS= read -r line; do case \"$line\" in *'\"op\":\"conceal\"'*) sleep {ack_delay}; seq=$(printf '%s' \"$line\" | sed -E 's/.*\"seq\":([0-9]+).*/\\1/'); printf '{{\"event\":\"ack\",\"seq\":%s}}\\n' \"$seq\";; esac; done",
            if emits_ready {
                "printf '%s\\n' '{\"event\":\"ready\",\"platform\":\"fake\",\"capture_excluded\":false}'"
            } else {
                ":"
            }
        );
        let presence = CuPresence::new(Duration::from_secs(30), Duration::from_secs(1));
        presence.register_renderer(
            PresenceSurface::Screen,
            Arc::new(move |sink| {
                overlay::spawn_program(
                    std::path::Path::new("/bin/sh"),
                    &["-c".into(), script.clone()],
                    sink,
                )
                .map(|renderer| Box::new(renderer) as Box<dyn PresenceRenderer>)
            }),
        );
        let (stop, _) = counting_hook();
        let lease = PresenceLease::new(presence, "startup".into(), stop);
        let action = lease
            .begin_computer(
                &ComputerAction::Screenshot,
                None,
                &haider_tools::ComputerCancelToken::new(),
            )
            .await
            .unwrap();
        let capture = lease.conceal_for_capture();
        tokio::pin!(capture);
        if block_waiter {
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut capture)
                    .await
                    .is_err()
            );
            // Only the async waiter is delayed. The real pipe reader still
            // records when Ready and Ack arrive on its separate thread.
            std::thread::sleep(Duration::from_millis(1100));
        }
        let capture = capture.await;
        assert_eq!(
            capture.is_ok(),
            expect_ok,
            "startup={startup}, ack={ack_delay}, ready={emits_ready}, blocked={block_waiter}"
        );
        drop(capture);
        drop(action);
        lease.end(false);
    }
}

#[test]
fn duplicate_ready_cannot_extend_a_capture_verification_window() {
    let ready = overlay::ReadyState::default();
    let event = PresenceEvent::Ready {
        platform: "fake".into(),
        capture_excluded: false,
    };
    ready.record(&event);
    let clock = ready.readiness();
    let first = *clock.borrow();
    assert!(first.is_some());
    ready.record(&event);
    assert_eq!(*clock.borrow(), first);
}
