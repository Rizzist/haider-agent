//! Cancellation ownership across the early full-hub shutdown awaits.
use super::*;

/// The later `OwnedTasks` guards cover handles moved into the actor drain.
/// This backstop also covers cancellation while those owners are still in
/// their registries, and monitor handles moved into their separate drain.
struct HubShutdownGuard {
    hub: SessionHub,
    monitors: Vec<tokio::task::AbortHandle>,
    armed: bool,
}

impl HubShutdownGuard {
    fn new(hub: &SessionHub) -> Self {
        Self {
            hub: hub.clone(),
            monitors: hub.inner.monitors.begin_shutdown(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HubShutdownGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Every abort below must observe the same fence, including an actor
        // returning from a synchronous store boundary on another worker.
        self.hub.inner.force_stop.store(true, Ordering::Release);
        self.hub.begin_draining();
        self.hub.task_registry().abort_pipelines();

        let inner = &self.hub.inner;
        let mut tasks = std::mem::take(&mut self.monitors);
        // actor_for_inner checks draining while holding this same lock and
        // publishes its join before releasing it. The barrier excludes an
        // admitted actor from appearing behind this abort snapshot.
        let actors = recovering(&inner.actors);
        tasks.extend(
            recovering(&inner.session_actor_tasks)
                .values()
                .map(JoinHandle::abort_handle),
        );
        tasks.extend(
            recovering(&inner.actor_tasks)
                .iter()
                .map(JoinHandle::abort_handle),
        );
        tasks.extend(
            recovering(&inner.usage_reset_tasks)
                .iter()
                .map(JoinHandle::abort_handle),
        );
        tasks.extend(
            recovering(&inner.session_close_tasks)
                .iter()
                .map(JoinHandle::abort_handle),
        );
        tasks.extend(
            recovering(&inner.replay_tasks)
                .values()
                .map(|replay| replay.task.abort_handle()),
        );
        tasks.extend(
            recovering(&inner.idle_release_tasks)
                .values()
                .map(|idle| idle.task.abort_handle()),
        );
        if let Some(task) = recovering(&inner.append_commit_task).as_ref() {
            tasks.push(task.abort_handle());
        }
        drop(actors);
        for task in tasks {
            task.abort();
        }
    }
}

fn recovering<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SessionHub {
    /// Begins drain with §6.6's bounded checkpoint grace: new work is
    /// rejected, but commands that already reached their actor complete
    /// their persist AND publish to still-registered attachments, and the
    /// replay tasks stream those final committed envelopes into the
    /// connection sinks before winding down. Only then is attachment
    /// ownership swept. The enclosing barrier deadline bounds the whole
    /// grace: after this call owns the drain, cancelling it aborts every
    /// owned task through the abort-on-drop guards (the forced path).
    /// Concurrent callers wait for that owner before inspecting its task
    /// registries; cancelling a waiter does not cancel the active drain.
    ///
    /// After this method returns, no hub-OWNED task retains the store. One
    /// ledgered exception can outlive it: an already-started blocking store
    /// operation — read, append, or menu CAS, which all share the
    /// `spawn_blocking` adapter — cannot be cancelled and may finish on the
    /// blocking pool afterwards (OPTIMIZATIONS, rider item 6).
    ///
    /// FORCED-PATH LAW: on the forced path an append/CAS may therefore
    /// COMMIT WITHOUT PUBLICATION. That is safe by seq-resume (R9/R11): the
    /// client's next attach replays from its applied cursor and receives the
    /// committed-unpublished envelope then. The forced path is allowed to be
    /// lossy on PUBLICATION, never on durability.
    ///
    /// DELIVERED-OR-FORCED LAW: replay tasks report terminal suffix status
    /// into this join. Any failure to read the durable suffix or enqueue its
    /// final marker is recorded and returns [`SessionHubShutdownOutcome::Forced`];
    /// it can never be mistaken for a graceful join.
    pub async fn shutdown(&self) -> Result<SessionHubShutdownOutcome, SessionHubError> {
        self.inner.lockdown_saves.close();
        // A waiting caller owns no drain tasks yet. Cancelling that waiter
        // leaves the active owner's guarded shutdown in charge.
        let _shutdown_owner = self.inner.shutdown_serial.lock().await;
        // Serialize task registration with drain admission. Existing close
        // barriers still need the actor and worker registries below.
        let close_tasks = {
            let mut tasks = lock(&self.inner.session_close_tasks)?;
            self.inner
                .close_admission_stopped
                .store(true, Ordering::Release);
            self.task_registry().close_admission();
            std::mem::take(&mut *tasks)
        };
        let mut pipeline_guard = HubShutdownGuard::new(self);
        let mut close_tasks = OwnedTasks::new(close_tasks, Arc::clone(&self.inner.force_stop));
        for outcome in close_tasks.join_all().await {
            outcome.map_err(|error| {
                SessionHubError::Task(format!("session close task failed: {error}"))
            })?;
        }
        self.inner
            .monitors
            .shutdown()
            .await
            .map_err(|error| SessionHubError::Task(error.to_string()))?;
        // W-A fence law: background tasks die with the daemon. The kill
        // ladders run BEFORE the drain flag so completion facts can still
        // journal; anything unsettled is reaped by next-start adoption.
        let deadline = self.shutdown_background_tasks().await;
        let pipeline_drain = self
            .task_registry()
            .close_pipelines(&self.inner.force_stop, deadline)
            .await
            .map_err(|error| SessionHubError::Task(error.to_string()))?;
        self.begin_draining();
        // Claim accepted resets under the registration lock after admission
        // closes. Their existing actors remain alive until the effects finish.
        let usage_reset_tasks = std::mem::take(&mut *lock(&self.inner.usage_reset_tasks)?);
        let mut usage_reset_tasks =
            OwnedTasks::new(usage_reset_tasks, Arc::clone(&self.inner.force_stop));
        if let Ok(peer) = self.peer_service() {
            peer.shutdown().await;
        }
        let _ = usage_reset_tasks.join_all().await;
        // Install the abort-on-drop guards (each raises the forced-stop
        // fence before aborting — see OwnedTasks) plus the standalone fence
        // backstop, all before the first await. If the global drain deadline
        // cancels this future, no hub task is detached and no actor starts
        // another store command.
        let replay_tasks = std::mem::take(&mut *lock(&self.inner.replay_tasks)?)
            .into_values()
            .map(|replay| replay.task)
            .collect();
        let mut replay_tasks = OwnedTasks::new(replay_tasks, Arc::clone(&self.inner.force_stop));
        let actors = {
            let mut actors = lock(&self.inner.actors)?;
            actors.drain().map(|(_, actor)| actor).collect::<Vec<_>>()
        };
        let session_actor_tasks = std::mem::take(&mut *lock(&self.inner.session_actor_tasks)?)
            .into_values()
            .collect::<Vec<_>>();
        let mut session_actor_tasks =
            OwnedTasks::new(session_actor_tasks, Arc::clone(&self.inner.force_stop));
        let actor_tasks = std::mem::take(&mut *lock(&self.inner.actor_tasks)?);
        let mut actor_tasks = OwnedTasks::new(actor_tasks, Arc::clone(&self.inner.force_stop));
        let idle_release_tasks = std::mem::take(&mut *lock(&self.inner.idle_release_tasks)?);
        let idle_handles = idle_release_tasks
            .into_values()
            .map(|idle| {
                idle.head.send_replace(None);
                idle.task
            })
            .collect();
        let mut idle_release_tasks =
            OwnedTasks::new(idle_handles, Arc::clone(&self.inner.force_stop));
        let append_commit_task = lock(&self.inner.append_commit_task)?.take();
        let mut append_commit_task = OwnedTasks::new(
            append_commit_task.into_iter().collect(),
            Arc::clone(&self.inner.force_stop),
        );
        // Backstop: dropped-without-disarm covers any cancellation window the
        // task guards cannot see (declared LAST so it drops FIRST).
        let mut forced = ForcedStopGuard {
            fence: Arc::clone(&self.inner.force_stop),
            armed: true,
        };
        self.inner.observer.observe(HubObservation::ShutdownGuarded);
        // GRACE ORDER (P1-3): accepted resets finish, then actors stop. `Stop` queues behind
        // whatever already reached each actor, so an append or CAS inside its
        // store await commits AND publishes to receivers that are still
        // registered — never to orphaned senders. New commands were already
        // rejected at every hub seam by the draining flag.
        for actor in actors {
            let _ = actor.commands.send(ActorCommand::Stop).await;
        }
        let _ = session_actor_tasks.join_all().await;
        let _ = actor_tasks.join_all().await;
        let _ = idle_release_tasks.join_all().await;
        self.inner.append_committer.shutdown().await;
        let append_outcomes = append_commit_task.join_all().await;
        if append_outcomes.iter().any(Result::is_err) {
            return Err(SessionHubError::Task(
                "append group-commit task failed during shutdown".into(),
            ));
        }
        self.inner
            .observer
            .observe(HubObservation::ShutdownActorsStopped);
        // Actor death drops every catch-up sender; each replay task drains
        // what was already buffered, streams it into its sink, and exits on
        // the closed channel. Join WITHOUT aborting so those final committed
        // envelopes reach the connection outboxes (§6.6's final-broadcast
        // grace; the write side runs under the connection drain deadline).
        let replay_outcomes = replay_tasks.join_all().await;
        let mut outcome = if self.inner.force_stop.load(Ordering::Acquire)
            || pipeline_drain == crate::tasks::TaskPipelineDrain::Forced
        {
            SessionHubShutdownOutcome::Forced
        } else {
            SessionHubShutdownOutcome::Graceful
        };
        let mut join_failure = None;
        for replay_outcome in replay_outcomes {
            match replay_outcome {
                Ok(ReplayCompletion::Complete) => {}
                Ok(ReplayCompletion::FinalSuffixFailed(failure)) => {
                    tracing::error!(
                        stage = failure.stage,
                        error = %failure.message,
                        "final attachment suffix was not delivered during shutdown; forcing outcome"
                    );
                    outcome = SessionHubShutdownOutcome::Forced;
                }
                Err(error) => {
                    tracing::error!(
                        error = ?error,
                        "attachment replay task failed while shutdown was joining it"
                    );
                    join_failure.get_or_insert_with(|| {
                        SessionHubError::Task(format!(
                            "attachment replay task failed during shutdown: {error}"
                        ))
                    });
                }
            }
        }
        let owners = {
            let mut owners = lock(&self.inner.attachments)?;
            owners.drain().collect::<Vec<_>>()
        };
        let descendant_owners = {
            let mut owners = lock(&self.inner.descendant_attachments)?;
            owners.drain().collect::<Vec<_>>()
        };
        // The drained owners bypass `take_attachment`; clear their admission
        // ledger wholesale (no new reservation is admitted while draining).
        *lock(&self.inner.attachment_slots)? = AttachmentSlots::default();
        for (_, owner) in &owners {
            let _ = owner.cancel.send(true);
        }
        for (_, owner) in &descendant_owners {
            let _ = owner.cancel.send(true);
        }
        // Every task joined in order, so the abort fence stays down even when
        // a recorded suffix failure makes the reported outcome Forced.
        forced.armed = false;
        pipeline_guard.disarm();
        match join_failure {
            Some(error) => Err(error),
            None => Ok(outcome),
        }
    }
}
