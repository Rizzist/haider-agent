//! Transfer a running foreground supervisor into the existing task lifecycle.
use super::*;
use async_trait::async_trait;
use base64::Engine;
use haider_protocol::item::{ItemDelta, ToolStatus};
use haider_tools::{CommandOutputSink, ProcessExecution};

pub(crate) const FOREGROUND_WAIT: Duration = Duration::from_secs(60);
pub(crate) const TEST_FOREGROUND_WAIT: Duration =
    Duration::from_secs(haider_tools::TEST_RUN_WALL_TIMEOUT_SECS);
// A script must await its process step; its own explicit walls cancel it.
tokio::task_local! { pub(crate) static SCRIPT_PROCESS: (); }
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_OBSERVATION: Duration; }

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferPausePoint {
    BeforeStartedFact,
    AfterStartedFact,
}
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TransferPause {
    pub(crate) point: TransferPausePoint,
    pub(crate) process_id: Arc<std::sync::atomic::AtomicI32>,
    pub(crate) registered: Arc<tokio::sync::Notify>,
    pub(crate) resume: Arc<tokio::sync::Notify>,
}
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_TRANSFER_PAUSE: TransferPause; }

#[cfg(test)]
async fn pause_transfer_at(point: TransferPausePoint) {
    if let Ok(pause) = TEST_TRANSFER_PAUSE.try_with(Clone::clone)
        && pause.point == point
    {
        pause.registered.notify_one();
        pause.resume.notified().await;
    }
}

pub(crate) fn foreground_wait(test_run: bool) -> Duration {
    #[cfg(test)]
    if let Ok(wait) = TEST_OBSERVATION.try_with(|wait| *wait) {
        return wait;
    }
    if test_run {
        TEST_FOREGROUND_WAIT
    } else {
        FOREGROUND_WAIT
    }
}

pub(crate) fn foreground_bounds(
    test_run: bool,
    timeout_ms: Option<u64>,
) -> haider_tools::ProcessBounds {
    let mut bounds = if test_run {
        haider_tools::test_run_process_bounds()
    } else {
        haider_tools::ProcessBounds::default()
    };
    bounds.wall_timeout = timeout_ms.map(Duration::from_millis).unwrap_or_else(|| {
        if crate::android_policy::enabled() {
            Duration::from_secs(600)
        } else {
            Duration::MAX
        }
    });
    bounds
}

/// Shared foreground-delivery ownership, including already-pending writes.
#[derive(Clone)]
pub(crate) struct ForegroundOutputControl {
    detached: tokio::sync::watch::Sender<bool>,
}
impl ForegroundOutputControl {
    fn new() -> Self {
        let (detached, _) = tokio::sync::watch::channel(false);
        Self { detached }
    }

    fn is_detached(&self) -> bool {
        *self.detached.borrow()
    }

    pub(crate) fn detach(&self) {
        // Retain the state even if no delivery is currently listening.
        self.detached.send_replace(true);
    }

    async fn wait_until_detached(&self) {
        let mut detached = self.detached.subscribe();
        let _ = detached.wait_for(|value| *value).await;
    }
}

/// One bounded capture from spawn onward, including output before transfer.
/// Stream redactors are shared across the boundary so split secrets stay safe.
pub(crate) struct TaskCapture<S> {
    inner: S,
    pub(crate) output: SharedTaskOutput,
    pub(crate) detached: ForegroundOutputControl,
}
impl<S> TaskCapture<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            output: shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES),
            detached: ForegroundOutputControl::new(),
        }
    }

    // Retain bytes before delivery. Transfer releases even a pending old
    // callback, so it cannot stall task capture or process cancellation.
    async fn foreground_delivery<F>(&self, delivery: F) -> ToolResult<()>
    where
        F: std::future::Future<Output = ToolResult<()>>,
    {
        tokio::select! {
            biased;
            () = self.detached.wait_until_detached() => Ok(()),
            result = delivery => {
                // Ownership can change after the watch was polled but before
                // a simultaneously-ready sink returned its result.
                if self.detached.is_detached() { Ok(()) } else { result }
            }
        }
    }
}
#[async_trait]
impl<S: CommandOutputSink> CommandOutputSink for TaskCapture<S> {
    async fn emit(&self, call_id: &str, delta: ItemDelta) -> ToolResult<()> {
        if let ItemDelta::CommandOutput { stream, chunk_b64 } = &delta {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(chunk_b64)
                .map_err(|error| ToolError::Runtime {
                    message: format!("decode task capture: {error}"),
                })?;
            lock_task_output(&self.output).append_stream(*stream, &bytes);
        }
        self.foreground_delivery(self.inner.emit(call_id, delta))
            .await
    }
    async fn finish(&self, call_id: &str) -> ToolResult<()> {
        lock_task_output(&self.output).finish_streams();
        self.foreground_delivery(self.inner.finish(call_id)).await
    }
}

pub(crate) struct ForegroundReservation {
    hub: SessionHub,
    session: SessionId,
    generation: u64,
}
impl Drop for ForegroundReservation {
    fn drop(&mut self) {
        if let Some(session) = self.hub.task_registry().lock().get_mut(&self.session) {
            session.reserved_foreground = session.reserved_foreground.saturating_sub(1);
        }
    }
}

pub(crate) struct ForegroundTransfer {
    pub(crate) execution: ProcessExecution,
    pub(crate) output: SharedTaskOutput,
    pub(crate) detached: ForegroundOutputControl,
    pub(crate) shell: crate::shell_registry::ShellHandle,
    pub(crate) reservation: ForegroundReservation,
}

impl TaskFacade {
    /// Atomic admission before spawn. Saturation keeps foreground ownership
    /// without a default deadline, rather than refusing/killing running work.
    pub(crate) async fn reserve_foreground(
        &self,
        session: &SessionId,
    ) -> ToolResult<Option<ForegroundReservation>> {
        self.adopt_session(session)
            .await
            .map_err(runtime_tool_error)?;
        let registry = self.hub.task_registry();
        let mut sessions = registry.lock();
        let shutdown = *registry.shutdown.borrow();
        if shutdown.closed {
            return Err(ToolError::Runtime {
                message: "background task admission is closed".into(),
            });
        }
        let state = sessions.entry(session.clone()).or_default();
        let running = state
            .tasks
            .values()
            .filter(|entry| entry.state == TaskLiveState::Running)
            .count();
        if running.saturating_add(state.reserved_foreground) >= AUTO_BACKGROUND_CONCURRENCY_CAP {
            return Ok(None);
        }
        state.reserved_foreground += 1;
        Ok(Some(ForegroundReservation {
            hub: self.hub.clone(),
            session: session.clone(),
            generation: shutdown.generation,
        }))
    }

    pub(crate) async fn task_output_wait(
        &self,
        session: &SessionId,
        task: &str,
        cursor: Option<u64>,
        wait_ms: u64,
    ) -> ToolResult<BoundedResult> {
        if wait_ms > 86_400_000 {
            return Err(ToolError::invalid_argument(
                "wait_ms must be in 0..=86400000",
            ));
        }
        self.adopt_session(session)
            .await
            .map_err(runtime_tool_error)?;
        if !task.starts_with("cap:") && !task.starts_with("capture:") {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            while self
                .hub
                .task_registry()
                .get(session, &TaskId::new(task))
                .is_some_and(|entry| entry.state == TaskLiveState::Running)
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep_until(
                    deadline.min(tokio::time::Instant::now() + Duration::from_millis(25)),
                )
                .await;
            }
        }
        self.task_output(session, task, cursor).await
    }

    /// A session-owned cohort supervises preparation; durable registration
    /// precedes the foreground receipt and close-fence release. No command,
    /// permission check, or output reader is restarted.
    pub(crate) async fn promote_foreground(
        &self,
        context: TaskSpawnContext,
        command: String,
        mut transfer: ForegroundTransfer,
    ) -> ToolResult<BoundedResult> {
        // The cohort owns this handle before its first journal await. Broker
        // close/drop and an old output callback cannot abandon the process
        // while TaskStarted is being published.
        transfer.detached.detach();
        transfer.execution.begin_handoff();
        let (send, receipt) = tokio::sync::oneshot::channel();
        let facade = self.clone();
        let session = context.session_id.clone();
        let cancel = transfer.execution.cancel_handle();
        let generation = transfer.reservation.generation;
        let mut shutdown = self.hub.task_registry().shutdown.subscribe();
        #[cfg(test)]
        let pause = TEST_TRANSFER_PAUSE.try_with(Clone::clone).ok();
        #[cfg(test)]
        if let Some(pause) = pause.as_ref() {
            pause.process_id.store(
                transfer.execution.pid(),
                std::sync::atomic::Ordering::Release,
            );
        }
        // Dropping the caller only drops its receipt waiter. Registration and
        // the eventual process pipeline are joined by the session close fence.
        self.hub.task_registry().spawn_pipeline(&session, async move {
            let register = facade.register_foreground_task(context, command, transfer);
            #[cfg(test)]
            let register = async move {
                match pause {
                    Some(pause) => TEST_TRANSFER_PAUSE.scope(pause, register).await,
                    None => register.await,
                }
            };
            tokio::pin!(register);
            if shutdown.borrow_and_update().cancels_generation(generation) {
                cancel.cancel();
            }
            let result = tokio::select! {
                result = &mut register => result,
                changed = shutdown.changed() => {
                    if changed.is_ok() && shutdown.borrow_and_update().cancels_generation(generation) {
                        cancel.cancel();
                    }
                    register.await
                }
            };
            let _ = send.send(result);
        });
        receipt.await.map_err(|error| ToolError::Runtime {
            message: format!("foreground ownership transfer failed: {error}"),
        })?
    }

    async fn register_foreground_task(
        &self,
        context: TaskSpawnContext,
        command: String,
        transfer: ForegroundTransfer,
    ) -> ToolResult<BoundedResult> {
        let ForegroundTransfer {
            mut execution,
            output,
            detached: _,
            shell,
            reservation,
        } = transfer;
        let task = haider_protocol::task::foreground_task_id(
            &context.session_id,
            &context.run_id,
            &context.call_id,
            execution.effect(),
        );
        let name = default_task_name(&command);
        let started_at_ms = execution.started_at_ms();
        let pid = execution.pid();
        let started = TaskStarted {
            task: task.clone(),
            name: name.clone(),
            command: bounded_task_command(&command),
            pid,
            started_at_ms,
        };
        let registration: ToolResult<()> = async {
            self.adopt_session(&context.session_id)
                .await
                .map_err(runtime_tool_error)?;
            let mut envelopes = [self.task_fact_envelope(
                &context.session_id,
                &context.run_id,
                context.branch_id.as_ref(),
                context.agent_id.as_ref(),
                &format!("task-started-{}", task.as_str()),
                started
                    .to_payload_value()
                    .map_err(|error| runtime_tool_error(internal_serialization(error)))?,
                PromptRender::Verbatim,
            )];
            #[cfg(test)]
            pause_transfer_at(TransferPausePoint::BeforeStartedFact).await;
            self.hub
                .append(&mut envelopes)
                .await
                .map_err(runtime_tool_error)?;
            #[cfg(test)]
            pause_transfer_at(TransferPausePoint::AfterStartedFact).await;
            Ok(())
        }
        .await;
        if let Err(error) = registration {
            // Keep the reservation and registration cohort alive until the
            // original process has actually completed supervised cleanup.
            execution.cancel();
            let cleanup = execution.wait().await;
            let _ = shell.exited(None);
            return Err(match cleanup {
                Ok(_) => error,
                Err(cleanup) => ToolError::Runtime {
                    message: format!("{error}; foreground process cleanup reported: {cleanup}"),
                },
            });
        }
        let registry = self.hub.task_registry();
        let (kill, mut kill_signal) = task_kill_channel();
        let admitted = registry.insert_foreground(
            &context.session_id,
            TaskEntry {
                task: task.clone(),
                name: name.clone(),
                command,
                pid,
                started_at_ms,
                state: TaskLiveState::Running,
                run_id: context.run_id.clone(),
                branch_id: context.branch_id.clone(),
                agent_id: context.agent_id.clone(),
                output: Some(Arc::clone(&output)),
                kill: Some(kill),
                terminal_fact: None,
            },
            reservation.generation,
        );
        // Preparation already moved output and process supervision. Publish
        // the foreground outcome only after the durable task is visible.
        drop(reservation);
        let transfer = if admitted {
            execution.detach().await
        } else {
            Err(ToolError::Runtime {
                message: "session stopped during foreground ownership transfer".into(),
            })
        };
        if transfer.is_err() {
            execution.cancel();
        }
        let cancel = execution.cancel_handle();
        let mut close = shell.close_receiver();
        let facade = self.clone();
        let session = context.session_id.clone();
        let pipeline_task = task.clone();
        let track_session = context.session_id.clone();
        let output_bytes = lock_task_output(&output).captured_bytes();
        registry.spawn_pipeline(&track_session, async move {
            let wait = execution.wait();
            tokio::pin!(wait);
            let mut close_open = true;
            let mut kill_open = true;
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut wait => break result,
                    changed = kill_signal.changed(), if kill_open => {
                        if changed.is_err() { kill_open = false; }
                        else if *kill_signal.borrow_and_update() { cancel.cancel(); }
                    }
                    changed = close.changed(), if close_open => {
                        if changed.is_err() { close_open = false; }
                        else if *close.borrow_and_update() { cancel.cancel(); }
                    }
                }
            };
            lock_task_output(&output).finish_streams();
            let (status, process_signal) = match result {
                Ok(result) => {
                    let signal =
                        crate::worker::process_signal_from_result(&context.run_id, &result);
                    (
                        BackgroundExitStatus {
                            exit_code: result.exit_code,
                            signal: result.signal,
                            killed: result.status == ToolStatus::Cancelled,
                            fault: result
                                .limit_reached
                                .map(|limit| format!("process limit reached: {limit:?}")),
                            workspace_mutation: result.workspace_mutation,
                        },
                        Some(signal),
                    )
                }
                Err(error) => (
                    BackgroundExitStatus {
                        exit_code: None,
                        signal: None,
                        killed: false,
                        fault: Some(error.to_string()),
                        workspace_mutation: None,
                    },
                    None,
                ),
            };
            let _ = shell.add_output(
                usize::try_from(lock_task_output(&output).captured_bytes()).unwrap_or(usize::MAX),
            );
            let _ = shell.exited(status.exit_code);
            facade
                .complete_task_with_process_signal(&session, &pipeline_task, status, process_signal)
                .await;
        });
        transfer?;
        Ok(BoundedResult { preview: json!({ "status": "still_running", "task_id": task,
            "name": name, "state": "running", "output_bytes": output_bytes, "collect": "task_output (wait_ms observes completion); completion reports to the session; stop with task_kill" }).to_string(),
            truncated: false, truncation: None, effects: Vec::new(), data: None, artifact: None,
            images: Vec::new(), cursor: None, status: ToolResultStatus::Completed, reason: None,
            presentation: None, orchestration: None })
    }
}
