#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::monitor_tests::MonitorWorld;
use super::*;
use tokio::sync::Notify;
use tokio::time::timeout;

async fn verify_monitor_owner_shutdown_cancel(session_task: bool, prior_reader: bool) {
    let label = if prior_reader {
        "shutdown-cancelled-reader"
    } else if session_task {
        "shutdown-session-owner"
    } else {
        "shutdown-runtime-owner"
    };
    let world = MonitorWorld::new(label).await;
    let service = world.hub.inner_monitor().clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let joined = Arc::new(Notify::new());
    let started = Arc::clone(&entered);
    let gate = Arc::clone(&release);
    let retained_store = world.store.clone();
    let work = async move {
        started.notify_one();
        gate.notified().await;
        drop(retained_store);
    };
    let task = if session_task {
        service
            .spawn_session_task(&world.hub.downgrade(), &world.session, work)
            .expect("admitted monitor owner")
    } else {
        MonitorTask::new(tokio::spawn(work))
    };
    let lifetime = task.lifetime.clone();
    let completed = task.completed;
    let seen = Arc::clone(&joined);
    let observed = MonitorTask {
        lifetime: lifetime.clone(),
        completed: async move {
            seen.notify_one();
            completed.await
        }
        .boxed()
        .shared(),
    };
    if session_task {
        let mut sessions = service.inner.session_tasks.lock().expect("session owners");
        let original = sessions
            .get_mut(&world.session)
            .expect("registered session")
            .iter_mut()
            .find(|task| task.lifetime.id() == lifetime.id())
            .expect("original owner");
        *original = observed;
    } else {
        service
            .inner
            .runtime_tasks
            .lock()
            .expect("runtime owners")
            .push(observed);
    }
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("owner entered");
    let reader_cancel_preserved_work = if prior_reader {
        let reader_service = service.clone();
        let session = world.session.clone();
        let reader = tokio::spawn(async move { reader_service.join_session_tasks(&session).await });
        let reading = timeout(Duration::from_secs(5), joined.notified())
            .await
            .is_ok();
        reader.abort();
        let cancelled = reader.await.is_err_and(|error| error.is_cancelled());
        reading && cancelled && !lifetime.is_finished()
    } else {
        true
    };
    let closing = world.hub.clone();
    let shutdown = tokio::spawn(async move { closing.shutdown().await });
    let closing_owner = if prior_reader {
        timeout(Duration::from_secs(5), async {
            while !*service.inner.shutdown.borrow() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
    } else {
        timeout(Duration::from_secs(5), joined.notified()).await
    };
    let pending = !shutdown.is_finished() && !lifetime.is_finished();
    shutdown.abort();
    let cancelled = shutdown.await.is_err_and(|error| error.is_cancelled());
    let aborted_before_release = timeout(Duration::from_secs(5), async {
        while !lifetime.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Retire the real store owner before every assertion on the broken path.
    release.notify_one();
    timeout(Duration::from_secs(5), async {
        while !lifetime.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("monitor owner cleanup");
    // A repeated close can report joins intentionally cancelled by the
    // first forced teardown. This cleanup outcome is not a Graceful claim.
    let _ = world.hub.shutdown().await;
    world.store.close().await.expect("store close");
    closing_owner.expect("full shutdown started joining monitor owners");
    assert!(
        reader_cancel_preserved_work,
        "cancelling a join reader killed its work"
    );
    assert!(pending && cancelled, "cancel an in-progress full shutdown");
    assert!(
        aborted_before_release,
        "full shutdown detached a monitor owner (session={session_task}, prior_reader={prior_reader})"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn autobackground_full_shutdown_cancellation_aborts_monitor_runtime_owner() {
    verify_monitor_owner_shutdown_cancel(false, false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn autobackground_full_shutdown_cancellation_aborts_monitor_session_owner() {
    verify_monitor_owner_shutdown_cancel(true, false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn autobackground_full_shutdown_retains_monitor_owner_after_join_reader_cancel() {
    verify_monitor_owner_shutdown_cancel(true, true).await;
}
