#![allow(clippy::unwrap_used)]

use super::*;

#[tokio::test]
async fn close_timeout_and_error_fail_closed() {
    assert!(
        confirm_close(async { Ok(()) }, Duration::from_millis(5))
            .await
            .is_ok()
    );
    assert!(
        confirm_close(
            async { Err("server refused".into()) },
            Duration::from_millis(5)
        )
        .await
        .is_err()
    );
    let timed_out = confirm_close(std::future::pending(), Duration::from_millis(5)).await;
    assert_eq!(
        timed_out,
        Err("desktop notification close timed out".into())
    );
}

#[test]
fn cross_session_updates_are_recorded_but_never_posted_during_conceal() {
    let mut popup = LinuxPopupState::default();
    assert!(popup.show("initial"));
    assert!(popup.pointer("click", true));
    popup.conceal();
    assert!(!popup.show("new session"));
    assert!(!popup.pointer("wait", true));
    assert!(!popup.pointer("type", false));
    assert!(!popup.pointer("key", true));
    assert!(!popup.pointer("click at (1, 2)", true));
    assert_eq!(
        popup.reveal(true, false).as_deref(),
        Some("click at (1, 2)")
    );
    assert!(popup.pointer("after reveal", true));
    assert_eq!(
        popup.reveal(true, false),
        None,
        "duplicate reveal never reposts"
    );
}

#[test]
fn hide_or_stop_during_conceal_has_no_notification_to_restore() {
    let mut popup = LinuxPopupState::default();
    popup.show("initial");
    popup.conceal();
    popup.hide();
    assert!(
        popup.show("new generation"),
        "Hide resets conceal for a later run"
    );
    assert_eq!(popup.reveal(false, false), None);
    popup.conceal();
    assert_eq!(popup.reveal(true, true), None);
}

#[test]
fn concealed_label_and_body_are_preserved_verbatim() {
    let bodies = [
        String::new(),
        "  mixed CASE / stop \\ \n".to_owned(),
        "مرحبا · café · 🔴".to_owned(),
        "x".repeat(8192),
    ];
    for body in bodies {
        let mut popup = LinuxPopupState::default();
        popup.conceal();
        assert!(!popup.show(&body));
        assert!(!popup.pointer(&body, true));
        assert_eq!(popup.reveal(true, false).as_deref(), Some(body.as_str()));
    }
}

#[test]
fn capture_only_cycles_never_reannounce_but_real_updates_still_do() {
    let mut popup = LinuxPopupState::default();
    assert!(popup.show("initial"));
    for _ in 0..10 {
        popup.conceal();
        assert_eq!(
            popup.reveal(true, false),
            None,
            "capture must not re-pop a banner"
        );
    }
    popup.conceal();
    assert!(!popup.pointer("a real click", true));
    assert_eq!(popup.reveal(true, false).as_deref(), Some("a real click"));
    popup.conceal();
    assert_eq!(popup.reveal(true, false), None);
    popup.hide();
    assert!(popup.show("new run"));
}

#[tokio::test(start_paused = true)]
async fn screenshot_burst_pays_one_settle_with_a_fake_notifier() {
    let started = tokio::time::Instant::now();
    let mut popup = LinuxPopupState::default();
    let mut notifications = usize::from(popup.show("presence"));
    let mut open = true;
    for _ in 0..10 {
        popup.conceal();
        conceal_popup(open, async { Ok(()) }).await.unwrap();
        open = false;
        if popup.reveal(true, false).is_some() {
            notifications += 1;
            open = true;
        }
    }
    assert_eq!(notifications, 1, "screenshots never reannounce presence");
    assert_eq!(started.elapsed(), Duration::from_millis(200));
    assert!(
        conceal_popup(true, async { Err("close refused".into()) })
            .await
            .is_err()
    );
}

#[test]
fn retired_deferred_updates_never_leak_into_a_new_capture_cycle() {
    for (active, stopping) in [(false, false), (true, true)] {
        let mut popup = LinuxPopupState::default();
        popup.conceal();
        popup.pointer("old update", true);
        assert_eq!(popup.reveal(active, stopping), None);
        assert!(popup.show("new run"));
        popup.conceal();
        assert_eq!(popup.reveal(true, false), None);
    }
}
