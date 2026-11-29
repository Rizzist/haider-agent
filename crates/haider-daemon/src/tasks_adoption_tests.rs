#![allow(clippy::expect_used)]
//! Task consumers wait for a complete recovery; ownership checks stay live.
//! Mutation U publishes readiness before restoration and must fail the waiting
//! consumer cases instead of returning a false unknown-task result.

use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::tasks::TaskFacade;
use crate::tasks_runtime_tests::{
    DropJournal, create_task_session, read_all, task_facts, workspace,
};
use haider_core::SqliteStoreHandle;
use haider_protocol::ids::{RunId, SessionId, TaskId};
use haider_protocol::task::{TaskEventPayload, TaskStarted};
use haider_tools::PidLiveness;
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::Notify;
use tokio::time::{Duration, timeout};

const DEAD_PRIOR_PID: i32 = 999_999_990;

#[derive(Clone, Default)]
pub(crate) struct RecoveryGate {
    pub(crate) entered: Arc<Notify>,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl RecoveryGate {
    pub(crate) fn probe(&self, pid: i32) -> PidLiveness {
        assert_eq!(pid, DEAD_PRIOR_PID);
        self.entered.notify_one();
        let (released, changed) = &*self.released;
        let released = released.lock().expect("recovery gate");
        let (released, _) = changed
            .wait_timeout_while(
                released,
                haider_platform::TEST_WAIT_TIMEOUT.saturating_mul(2),
                |released| !*released,
            )
            .expect("wait for recovery release");
        assert!(*released, "the fixture must release its recovery owner");
        // This seam never signals a numeric process group. The test stages
        // only a dead prior-life PID, with no actual child to own or leak.
        PidLiveness::Dead
    }

    pub(crate) fn release(&self) {
        let (released, changed) = &*self.released;
        *released.lock().expect("release recovery gate") = true;
        changed.notify_all();
    }
}

pub(crate) struct RecoveryFixture {
    gate: RecoveryGate,
    owner: Option<tokio::task::JoinHandle<Result<(), haider_protocol::error::HaiderError>>>,
    pub(crate) facade: TaskFacade,
    pub(crate) hub: SessionHub,
    store: SqliteStoreHandle,
    pub(crate) session: SessionId,
    task: TaskId,
    cwd: String,
    _workspace: tempfile::TempDir,
    _profile: tempfile::TempDir,
}

impl RecoveryFixture {
    pub(crate) async fn new(label: &str) -> Self {
        let profile = tempfile::tempdir().expect("profile");
        let (workspace, cwd) = workspace();
        let store = SqliteStoreHandle::open(profile.path())
            .await
            .expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let session = create_task_session(&hub, label, &cwd).await;
        let task = TaskId::new(format!("task-{label}"));
        let started = TaskStarted {
            task: task.clone(),
            name: "prior task".into(),
            command: "prior command".into(),
            pid: DEAD_PRIOR_PID,
            started_at_ms: 1,
        };
        let mut facts = [crate::tasks::test_task_fact_envelope(
            &hub,
            &session,
            &RunId::new("prior-run"),
            &format!("task-started-{}", task.as_str()),
            started.to_payload_value().expect("started payload"),
        )];
        hub.append(&mut facts).await.expect("durable prior task");
        let facade = TaskFacade::with_kill_grace(hub.clone(), Duration::from_millis(20));
        let gate = RecoveryGate::default();
        let worker_gate = gate.clone();
        let worker_facade = facade.clone();
        let worker_session = session.clone();
        let owner = tokio::spawn(async move {
            worker_facade
                .adopt_session_with_probe(&worker_session, move |pid| worker_gate.probe(pid))
                .await
        });
        timeout(haider_platform::TEST_WAIT_TIMEOUT, gate.entered.notified())
            .await
            .expect("recovery pauses after scanning the prior task");
        Self {
            gate,
            owner: Some(owner),
            facade,
            hub,
            store,
            session,
            task,
            cwd,
            _workspace: workspace,
            _profile: profile,
        }
    }

    pub(crate) async fn finish(mut self) {
        self.gate.release();
        timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            self.owner.take().expect("recovery owner"),
        )
        .await
        .expect("recovery finishes")
        .expect("recovery owner joins")
        .expect("recovery succeeds");
        let envelopes = read_all(&self.store, &self.session).await;
        let completions = task_facts(&envelopes)
            .into_iter()
            .filter(|(_, fact)| {
                matches!(fact, TaskEventPayload::TaskCompleted(fact) if fact.task == self.task)
            })
            .count();
        self.hub.shutdown().await.expect("hub shutdown");
        self.store.clone().close().await.expect("store close");
        assert_eq!(completions, 1, "one recovery owner journals completion");
    }
}

impl Drop for RecoveryFixture {
    fn drop(&mut self) {
        self.gate.release();
        if let Some(owner) = &self.owner {
            owner.abort();
        }
    }
}

#[derive(Clone, Copy)]
enum Consumer {
    Status,
    Page,
    Wait,
    Kill,
    Reserve,
    Adopt,
}

impl Consumer {
    fn label(self) -> &'static str {
        match self {
            Self::Status => "recovery-status",
            Self::Page => "recovery-page",
            Self::Wait => "recovery-wait",
            Self::Kill => "recovery-kill",
            Self::Reserve => "recovery-reserve",
            Self::Adopt => "recovery-duplicate",
        }
    }
}

async fn consume(
    facade: TaskFacade,
    session: SessionId,
    task: TaskId,
    cwd: String,
    consumer: Consumer,
) -> serde_json::Value {
    let result = match consumer {
        Consumer::Status => facade.task_output(&session, task.as_str(), None).await,
        Consumer::Page => facade.task_output(&session, task.as_str(), Some(0)).await,
        Consumer::Wait => {
            facade
                .task_output_wait(&session, task.as_str(), Some(0), 10)
                .await
        }
        Consumer::Kill => {
            let mut broker = haider_tools::EffectBroker::new(
                Box::new(DropJournal),
                &cwd,
                session.clone(),
                facade.hub.worker_generation(),
            )
            .expect("kill broker");
            let mut policy = haider_tools::PermissionPolicy::default();
            policy.allow(haider_protocol::effect::EffectClass::ProcessExec);
            facade
                .task_kill(&session, task.as_str(), &mut broker, &policy)
                .await
        }
        Consumer::Reserve => {
            let reservation = facade.reserve_foreground(&session).await.expect("reserve");
            let result = serde_json::json!({
                "reserved": reservation.is_some(),
                "known": facade.hub.task_registry().get(&session, &task).is_some(),
            });
            drop(reservation);
            return result;
        }
        Consumer::Adopt => {
            facade
                .adopt_session(&session)
                .await
                .expect("second adopter");
            return serde_json::json!({
                "known": facade.hub.task_registry().get(&session, &task).is_some(),
            });
        }
    };
    serde_json::from_str(&result.expect("task consumer").preview).expect("typed task result")
}

fn assert_recovered(result: &serde_json::Value, consumer: Consumer) {
    match consumer {
        Consumer::Reserve => {
            assert_eq!(result["reserved"], true);
            assert_eq!(result["known"], true);
        }
        Consumer::Adopt => assert_eq!(result["known"], true),
        _ => {
            assert_eq!(result["state"]["state"], "failed", "{result}");
            assert!(
                result["state"]["reason"]
                    .as_str()
                    .expect("orphan reason")
                    .starts_with("orphaned by daemon restart"),
                "{result}"
            );
            if matches!(consumer, Consumer::Kill) {
                assert_eq!(result["status"], "already_terminal");
            }
        }
    }
}

async fn verify_consumer_waits(consumer: Consumer) {
    let fixture = RecoveryFixture::new(consumer.label()).await;
    let facade = fixture.facade.clone();
    let session = fixture.session.clone();
    let task = fixture.task.clone();
    let cwd = fixture.cwd.clone();
    let entered = Arc::new(Notify::new());
    let worker_entered = Arc::clone(&entered);
    let mut reader = tokio::spawn(async move {
        worker_entered.notify_one();
        consume(facade, session, task, cwd, consumer).await
    });
    timeout(haider_platform::TEST_WAIT_TIMEOUT, entered.notified())
        .await
        .expect("consumer starts observing recovery");
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    let early = timeout(Duration::from_millis(50), &mut reader).await;
    let waited_for_recovery = early.is_err();
    fixture.gate.release();
    let result = match early {
        Ok(result) => result,
        Err(_) => timeout(haider_platform::TEST_WAIT_TIMEOUT, reader)
            .await
            .expect("consumer resumes after recovery"),
    }
    .expect("consumer joins");
    fixture.finish().await;
    assert!(
        waited_for_recovery,
        "a task consumer returned before its shared recovery finished: {result}"
    );
    assert_recovered(&result, consumer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_status_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Status).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_page_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Page).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_wait_ms_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Wait).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_kill_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Kill).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_reservation_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Reserve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_duplicate_adopter_waits_for_complete_projection() {
    verify_consumer_waits(Consumer::Adopt).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_cancelled_waiter_keeps_cohort_owner() {
    let fixture = RecoveryFixture::new("recovery-cancelled").await;
    let facade = fixture.facade.clone();
    let session = fixture.session.clone();
    let task = fixture.task.clone();
    let cwd = fixture.cwd.clone();
    let entered = Arc::new(Notify::new());
    let worker_entered = Arc::clone(&entered);
    let mut reader = tokio::spawn(async move {
        worker_entered.notify_one();
        consume(facade, session, task, cwd, Consumer::Status).await
    });
    timeout(haider_platform::TEST_WAIT_TIMEOUT, entered.notified())
        .await
        .expect("output waiter starts observing recovery");
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    let pending = timeout(Duration::from_millis(50), &mut reader)
        .await
        .is_err();
    let cancelled = if pending {
        reader.abort();
        reader.await.is_err_and(|error| error.is_cancelled())
    } else {
        false
    };
    fixture.finish().await;
    assert!(
        pending,
        "the output waiter must be observing pending recovery"
    );
    assert!(cancelled, "only the caller-side waiter was cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_ownership_remains_readable_while_reaping() {
    let fixture = RecoveryFixture::new("recovery-ownership").await;
    let owned = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        fixture.facade.owns_task(&fixture.session, &fixture.task),
    )
    .await;
    fixture.finish().await;
    assert!(
        owned
            .expect("ownership does not wait for recovery")
            .expect("ownership")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autobackground_recovery_other_session_keeps_unknown_task_result() {
    let fixture = RecoveryFixture::new("recovery-isolation").await;
    let other = create_task_session(&fixture.hub, "independent-session", &fixture.cwd).await;
    let output = timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        fixture
            .facade
            .task_output(&other, fixture.task.as_str(), Some(0)),
    )
    .await;
    fixture.finish().await;
    let output: serde_json::Value = serde_json::from_str(
        &output
            .expect("other session stays responsive")
            .expect("output")
            .preview,
    )
    .expect("unknown task result");
    assert_eq!(output["status"], "unknown_task");
}

#[tokio::test]
async fn autobackground_recovery_failed_scan_does_not_publish_readiness() {
    let profile = tempfile::tempdir().expect("profile");
    let (_workspace, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "recovery-store-error", &cwd).await;
    let facade = TaskFacade::new(hub.clone());
    store.close().await.expect("inject unavailable store");
    let first = facade.adopt_session(&session).await;
    let second = facade.adopt_session(&session).await;
    // The closed store may also reject shutdown bookkeeping. It owns no
    // child, and shutdown must still finish rather than retain recovery.
    let _ = timeout(haider_platform::TEST_WAIT_TIMEOUT, hub.shutdown())
        .await
        .expect("closed-store shutdown finishes");
    assert!(first.is_err(), "the initial scan must fail");
    assert!(
        second.is_err(),
        "a failed scan must be retried, not treated as ready"
    );
}
