//! Session-scoped background task coordination (W-A).
//!
//! The JOURNAL is the truth: `task_started` / `task_completed` facts (the
//! additive [`TaskEventPayload`] union) are appended on the session's own
//! timeline, and [`TaskRegistry`] — held by the hub — is an in-memory
//! projection rebuilt lazily per session ([`TaskFacade::adopt_session`]).
//! Re-adoption after a daemon restart reaps stale process groups through an
//! injectable pid-liveness seam and journals the orphaned completion
//! honestly.
//!
//! Completion is a SESSION MESSAGE: the completed fact renders as a
//! transcript row and (when no run was steered) carries the bounded prompt
//! notice for the next turn; when a run is ACTIVE the same notice is
//! delivered as a durable mid-turn STEER through the existing nudge
//! machinery (the S1 `message_subagent` precedent), and the fact then
//! journals with `PromptRender::Omit` so exactly one prompt copy exists.

use crate::session_hub::SessionHub;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use haider_core::{TurnAcceptCommand, TurnAdmissionDisposition, TurnCancelCommand};
use haider_protocol::DeliveryMode;
use haider_protocol::envelope::{
    EventEnvelope, PromptRender, RawEnvelope, RenderTargets, SCHEMA_VERSION,
};
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::{AgentId, BranchId, EventId, RunId, SessionId, TaskId};
use haider_protocol::state::RunState;
use haider_protocol::task::{
    TASK_CONCURRENCY_CAP, TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES, TaskCompleted,
    TaskCompletionDelivery, TaskEventPayload, TaskStarted, TaskTerminalState,
};
use haider_protocol::tool::{BoundedResult, ToolResultStatus, ToolTruncation};
use haider_tools::{
    BACKGROUND_KILL_GRACE, BackgroundExec, BackgroundExitStatus, EffectBroker, EffectOperation,
    PermissionPolicy, PidLiveness, ProcessExec, SharedTaskOutput, TaskKillHandle, ToolError,
    ToolResult, default_task_name, lock_task_output, probe_group_liveness, reap_orphan_group,
    shared_task_output, supervise_background, task_kill_channel,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Automatic foreground transfers have their own admission capacity.
const AUTO_BACKGROUND_CONCURRENCY_CAP: usize = 64;

/// Bounded command summary carried by the started fact (display only).
const TASK_COMMAND_SUMMARY_BYTES: usize = 512;
/// Bounded failure-reason detail carried by a failed completion.
const TASK_FAILURE_REASON_CHARS: usize = 400;
/// One `task_output` cursor read returns at most this many bytes.
pub(crate) const TASK_OUTPUT_READ_BYTES: usize = 8 * 1024;
/// Kill settles when the supervised ladder reports terminal within this
/// margin past TERM + grace + KILL.
const KILL_SETTLE_MARGIN: Duration = Duration::from_secs(3);
const KILL_SETTLE_POLL: Duration = Duration::from_millis(25);

/// Live/terminal projection state of one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskLiveState {
    Running,
    Terminal(TaskTerminalState),
}

/// One session's task, as projected into the registry.
#[derive(Clone)]
pub(crate) struct TaskEntry {
    pub(crate) task: TaskId,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) pid: i32,
    pub(crate) started_at_ms: u64,
    pub(crate) state: TaskLiveState,
    run_id: RunId,
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
    /// Present while output has no durable backing. Successful CAS storage
    /// atomically replaces this allocation with `terminal_fact.artifact`.
    output: Option<SharedTaskOutput>,
    /// `None` for entries re-adopted from a prior daemon life (their
    /// supervision — and live output — died with that daemon).
    kill: Option<TaskKillHandle>,
    /// Staged as soon as CAS succeeds so reads can cross the live-to-durable
    /// swap; its delivery field is finalized when the state becomes terminal.
    terminal_fact: Option<TaskCompleted>,
}

#[derive(Default)]
struct SessionTasks {
    adopted: bool,
    adoption_serial: Arc<tokio::sync::Mutex<()>>,
    reserved_foreground: usize,
    tasks: HashMap<TaskId, TaskEntry>,
    /// Shared by all observe callers, including batch reads and reconnects.
    progress: HashMap<TaskId, (tokio::time::Instant, haider_rpc::ObserveTaskWire)>,
    captures: std::collections::VecDeque<(String, haider_protocol::ids::ArtifactRef)>,
}

impl SessionTasks {
    fn has_owned_work(&self) -> bool {
        self.reserved_foreground > 0
            || self
                .tasks
                .values()
                .any(|entry| entry.state == TaskLiveState::Running)
    }
}

/// A stop fences the admitted cohort; a full hub shutdown also seals admission.
#[derive(Clone, Copy, Default)]
struct TaskShutdownState {
    generation: u64,
    closed: bool,
}

impl TaskShutdownState {
    fn cancels_generation(self, generation: u64) -> bool {
        self.closed || self.generation != generation
    }
}

/// In-memory projection of every session's background tasks (hub-owned).
pub(crate) struct TaskRegistry {
    sessions: StdMutex<HashMap<SessionId, SessionTasks>>,
    pipelines: StdMutex<TaskPipelines>,
    shutdown: tokio::sync::watch::Sender<TaskShutdownState>,
}

type PipelineResult = Result<(), Arc<tokio::task::JoinError>>;

#[derive(Clone)]
struct TaskPipeline {
    completed: Shared<BoxFuture<'static, PipelineResult>>,
    lifetime: tokio::task::AbortHandle,
}

impl TaskPipeline {
    fn new(task: tokio::task::JoinHandle<()>) -> Self {
        Self {
            lifetime: task.abort_handle(),
            completed: task.map(|result| result.map_err(Arc::new)).boxed().shared(),
        }
    }
}

#[derive(Default)]
struct SessionPipelines {
    tasks: Vec<TaskPipeline>,
    failure: Option<Arc<tokio::task::JoinError>>,
}

impl SessionPipelines {
    fn prune_finished(&mut self) {
        let failure = &mut self.failure;
        self.tasks.retain(|task| {
            if !task.lifetime.is_finished() {
                return true;
            }
            match task.completed.clone().now_or_never() {
                Some(Err(error)) => {
                    failure.get_or_insert(error);
                    false
                }
                Some(Ok(())) => false,
                None => true,
            }
        });
    }

    fn settled(&mut self, tasks: &[(TaskPipeline, PipelineResult)], forced: bool) {
        let joined: HashSet<_> = tasks.iter().map(|(task, _)| task.lifetime.id()).collect();
        self.tasks
            .retain(|task| !joined.contains(&task.lifetime.id()));
        for (_, result) in tasks {
            if let Err(error) = result
                && !(forced && error.is_cancelled())
            {
                self.failure.get_or_insert_with(|| Arc::clone(error));
            }
        }
    }
}

#[derive(Default)]
struct TaskPipelines {
    sealed: bool,
    sessions: HashMap<SessionId, SessionPipelines>,
}

/// Whether the full hub's completion owners settled within their grace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskPipelineDrain {
    Graceful,
    Forced,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        let (shutdown, _) = tokio::sync::watch::channel(TaskShutdownState::default());
        Self {
            sessions: StdMutex::default(),
            pipelines: StdMutex::default(),
            shutdown,
        }
    }
}

impl TaskRegistry {
    pub(crate) fn has_owned_work(&self) -> bool {
        self.lock().values().any(SessionTasks::has_owned_work)
            || self.pipeline_lock().sessions.values().any(|session| {
                session
                    .tasks
                    .iter()
                    .any(|task| !task.lifetime.is_finished())
            })
    }

    fn has_session_owned_work(&self, session_id: &SessionId) -> bool {
        self.lock()
            .get(session_id)
            .is_some_and(SessionTasks::has_owned_work)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn has_session_projection(&self, session_id: &SessionId) -> bool {
        self.lock().contains_key(session_id)
    }

    /// Spawn and publish ownership under the same lock used by the final
    /// quiescence check. An admitted parent may publish cleanup until that
    /// check seals the fully drained registry.
    pub(crate) fn spawn_pipeline(
        &self,
        session: &SessionId,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut pipelines = self.pipeline_lock();
        if pipelines.sealed {
            // A rejected future can own a reservation whose destructor takes
            // the session lock. Never run that destructor under this lock.
            drop(pipelines);
            drop(work);
            return false;
        }
        let session = pipelines.sessions.entry(session.clone()).or_default();
        session.prune_finished();
        session.tasks.push(TaskPipeline::new(tokio::spawn(work)));
        true
    }

    #[cfg(test)]
    pub(crate) fn track_pipeline(&self, session: &SessionId, task: tokio::task::JoinHandle<()>) {
        let task = TaskPipeline::new(task);
        let mut pipelines = self.pipeline_lock();
        let sealed = pipelines.sealed;
        let session = pipelines.sessions.entry(session.clone()).or_default();
        session.prune_finished();
        session.tasks.push(task.clone());
        drop(pipelines);
        if sealed {
            task.lifetime.abort();
        }
    }

    pub(crate) async fn join_session(&self, session: &SessionId) -> Result<(), HaiderError> {
        loop {
            let tasks = {
                let mut pipelines = self.pipeline_lock();
                let tasks = pipelines.sessions.entry(session.clone()).or_default();
                if tasks.tasks.is_empty() {
                    let failure = tasks.failure.take();
                    pipelines.sessions.remove(session);
                    return pipeline_join_result(failure);
                }
                tasks.tasks.clone()
            };
            let settled = Self::join_readers(tasks).await;
            // Readers never take the registry's owners. Cancellation leaves
            // every still-owned cohort visible to another join or full stop.
            self.pipeline_lock()
                .sessions
                .entry(session.clone())
                .or_default()
                .settled(&settled, false);
        }
    }

    /// Join every admitted wave, including children published by a parent
    /// while it is being joined. Session projections and the pipeline seal
    /// are checked together, in session-then-pipeline lock order.
    async fn join_all_pipelines(&self, forced: bool) -> Result<(), HaiderError> {
        loop {
            let cohorts = {
                let sessions = self.lock();
                let mut pipelines = self.pipeline_lock();
                let cohorts: Vec<_> = pipelines
                    .sessions
                    .iter()
                    .filter(|(_, session)| !session.tasks.is_empty())
                    .map(|(id, session)| (id.clone(), session.tasks.clone()))
                    .collect();
                if cohorts.is_empty()
                    && (forced || !sessions.values().any(SessionTasks::has_owned_work))
                {
                    pipelines.sealed = true;
                    let failure = pipelines
                        .sessions
                        .values_mut()
                        .filter_map(|session| session.failure.take())
                        .find(|error| !(forced && error.is_cancelled()));
                    pipelines.sessions.clear();
                    return pipeline_join_result(failure);
                }
                cohorts
            };
            if cohorts.is_empty() {
                tokio::time::sleep(KILL_SETTLE_POLL).await;
                continue;
            }
            for (id, tasks) in cohorts {
                let settled = Self::join_readers(tasks).await;
                self.pipeline_lock()
                    .sessions
                    .entry(id)
                    .or_default()
                    .settled(&settled, forced);
            }
        }
    }

    /// The full hub close owns this bounded drain. A slow completion cannot
    /// outlive the actors it needs, and an expired grace cannot be reported
    /// as a graceful shutdown. Abort only after raising the store fence.
    pub(crate) async fn close_pipelines(
        &self,
        force_stop: &AtomicBool,
        deadline: tokio::time::Instant,
    ) -> Result<TaskPipelineDrain, HaiderError> {
        if let Ok(joined) = tokio::time::timeout_at(deadline, self.join_all_pipelines(false)).await
        {
            joined?;
            // timeout_at may poll ready work before its expired timer. The
            // elapsed budget still requires an honest Forced outcome.
            if tokio::time::Instant::now() < deadline {
                return Ok(TaskPipelineDrain::Graceful);
            }
        }
        force_stop.store(true, Ordering::Release);
        self.abort_pipelines();
        self.join_all_pipelines(true).await?;
        Ok(TaskPipelineDrain::Forced)
    }

    pub(crate) fn abort_pipelines(&self) {
        let tasks: Vec<_> = {
            let mut pipelines = self.pipeline_lock();
            pipelines.sealed = true;
            pipelines
                .sessions
                .values()
                .flat_map(|session| session.tasks.iter().map(|task| task.lifetime.clone()))
                .collect()
        };
        for task in tasks {
            task.abort();
        }
    }

    async fn join_readers(tasks: Vec<TaskPipeline>) -> Vec<(TaskPipeline, PipelineResult)> {
        let mut settled = Vec::with_capacity(tasks.len());
        for task in tasks {
            let result = task.completed.clone().await;
            settled.push((task, result));
        }
        settled
    }

    fn pipeline_lock(&self) -> std::sync::MutexGuard<'_, TaskPipelines> {
        self.pipelines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionTasks>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn retain_capture(
        &self,
        session_id: &SessionId,
        handle: String,
        artifact: haider_protocol::ids::ArtifactRef,
    ) {
        let mut sessions = self.lock();
        let session = sessions.entry(session_id.clone()).or_default();
        session.captures.retain(|(existing, _)| existing != &handle);
        // Cache only 256 references per session. Eviction never invalidates a
        // handle: foreground_capture_page reconstructs its CAS reference from
        // the session journal (also after daemon restart). At 100k captures
        // this remains 256 entries; a 100k-handle stress test with realistic
        // CAS identifiers measures under 64 KiB of retained entry heap.
        if session.captures.len() >= 256 {
            session.captures.pop_front();
        }
        session.captures.push_back((handle, artifact));
    }

    pub(crate) fn capture(
        &self,
        session_id: &SessionId,
        handle: &str,
    ) -> Option<haider_protocol::ids::ArtifactRef> {
        self.lock()
            .get(session_id)?
            .captures
            .iter()
            .find(|(key, _)| key == handle)
            .map(|(_, artifact)| artifact.clone())
    }

    fn is_adopted(&self, session_id: &SessionId) -> bool {
        self.lock()
            .get(session_id)
            .is_some_and(|session| session.adopted)
    }

    fn adoption_serial(&self, session_id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            &self
                .lock()
                .entry(session_id.clone())
                .or_default()
                .adoption_serial,
        )
    }

    fn finish_adoption(&self, session_id: &SessionId) {
        if let Some(session) = self.lock().get_mut(session_id) {
            session.adopted = true;
        }
    }

    /// Seed a complete projection in registry-only tests. Production recovery
    /// publishes readiness only after its journal scan and restoration finish.
    #[cfg(test)]
    fn begin_adoption(&self, session_id: &SessionId) -> bool {
        let mut sessions = self.lock();
        let session = sessions.entry(session_id.clone()).or_default();
        if session.adopted {
            return false;
        }
        session.adopted = true;
        true
    }

    #[cfg(test)]
    fn insert(&self, session_id: &SessionId, entry: TaskEntry) {
        let generation = self.shutdown.borrow().generation;
        self.insert_at_generation(session_id, entry, generation);
    }

    fn insert_at_generation(&self, session_id: &SessionId, entry: TaskEntry, generation: u64) {
        let mut sessions = self.lock();
        // Linearize late admission against the shutdown scan: either the
        // scan sees this entry, or this entry sees the sticky stop request.
        if self.shutdown.borrow().cancels_generation(generation)
            && let Some(kill) = entry.kill.as_ref()
        {
            kill.kill();
        }
        sessions
            .entry(session_id.clone())
            .or_default()
            .tasks
            .insert(entry.task.clone(), entry);
    }

    fn insert_if_absent(&self, session_id: &SessionId, entry: TaskEntry) {
        self.lock()
            .entry(session_id.clone())
            .or_default()
            .tasks
            .entry(entry.task.clone())
            .or_insert(entry);
    }

    /// A foreground reservation requires an existing session projection.
    /// A delete fence removing it must not be undone by late registration.
    fn insert_foreground(&self, session_id: &SessionId, entry: TaskEntry, generation: u64) -> bool {
        let mut sessions = self.lock();
        if (self.shutdown.borrow().cancels_generation(generation)
            || !sessions.contains_key(session_id))
            && let Some(kill) = entry.kill.as_ref()
        {
            kill.kill();
        }
        let Some(session) = sessions.get_mut(session_id) else {
            return false;
        };
        session.tasks.insert(entry.task.clone(), entry);
        true
    }

    pub(crate) fn get(&self, session_id: &SessionId, task: &TaskId) -> Option<TaskEntry> {
        self.lock()
            .get(session_id)
            .and_then(|session| session.tasks.get(task))
            .cloned()
    }

    /// The monitor sees only a task owned by this session and its durable
    /// terminal digest. It never reads a process or an output side-effect file.
    pub(crate) fn monitor_completion(
        &self,
        session_id: &SessionId,
        task: &TaskId,
    ) -> Option<TaskCompleted> {
        self.get(session_id, task)
            .and_then(|entry| entry.terminal_fact)
    }

    fn known(&self, session_id: &SessionId, task: &TaskId) -> bool {
        self.lock()
            .get(session_id)
            .is_some_and(|session| session.tasks.contains_key(task))
    }

    fn set_terminal(
        &self,
        session_id: &SessionId,
        task: &TaskId,
        state: TaskTerminalState,
        fact: TaskCompleted,
    ) {
        if let Some(entry) = self
            .lock()
            .get_mut(session_id)
            .and_then(|session| session.tasks.get_mut(task))
        {
            entry.state = TaskLiveState::Terminal(state);
            entry.terminal_fact = Some(fact);
            entry.kill = None;
        }
    }

    /// Switches completed output to its durable backing in one registry
    /// step. Readers see either the intact live buffer or the CAS reference,
    /// never an evicted buffer without a source for cursor pages.
    fn stage_durable_output(&self, session_id: &SessionId, task: &TaskId, fact: &TaskCompleted) {
        if fact.artifact.is_none() {
            return;
        }
        if let Some(entry) = self
            .lock()
            .get_mut(session_id)
            .and_then(|session| session.tasks.get_mut(task))
            .filter(|entry| entry.state == TaskLiveState::Running)
        {
            entry.terminal_fact = Some(fact.clone());
            entry.output = None;
        }
    }

    pub(crate) fn running_count(&self, session_id: &SessionId) -> usize {
        self.lock().get(session_id).map_or(0, |session| {
            session
                .tasks
                .values()
                .filter(|entry| entry.state == TaskLiveState::Running)
                .count()
        })
    }

    /// Read the bounded live registry only; observing never adopts, journals,
    /// or steers a task. Publish at most one new snapshot per task per second,
    /// coalescing output at this wire boundary rather than slowing the pipes.
    /// Terminal output remains on TaskCompleted/task_output and bypasses this
    /// cache: completed tasks disappear from the next read immediately.
    pub(crate) fn observe_tasks(&self, session_id: &SessionId) -> Vec<haider_rpc::ObserveTaskWire> {
        let mut sessions = self.lock();
        let Some(session) = sessions.get_mut(session_id) else {
            return Vec::new();
        };
        let SessionTasks {
            tasks, progress, ..
        } = session;
        progress.retain(|task, _| {
            tasks.get(task).is_some_and(|entry| {
                entry.state == TaskLiveState::Running && entry.output.is_some()
            })
        });
        let tick = tokio::time::Instant::now();
        let now = now_ms();
        let mut tasks: Vec<_> = tasks
            .values()
            .filter(|entry| entry.state == TaskLiveState::Running)
            .filter_map(|entry| {
                let output = entry.output.as_ref()?;
                if let Some((next, snapshot)) = progress.get(&entry.task)
                    && tick < *next
                {
                    return Some(snapshot.clone());
                }
                let output = lock_task_output(output);
                let snapshot = haider_rpc::ObserveTaskWire {
                    task_id: entry.task.clone(),
                    name: bounded_task_command(&haider_tools::redact_lockdown_text(&entry.name)),
                    elapsed_ms: now.saturating_sub(entry.started_at_ms),
                    last_line: output.progress_line().map(ToOwned::to_owned),
                    bytes: output.captured_bytes(),
                };
                progress.insert(
                    entry.task.clone(),
                    (tick + Duration::from_secs(1), snapshot.clone()),
                );
                Some(snapshot)
            })
            .collect();
        tasks.sort_by(|left, right| left.task_id.as_str().cmp(right.task_id.as_str()));
        tasks.truncate(AUTO_BACKGROUND_CONCURRENCY_CAP.max(TASK_CONCURRENCY_CAP));
        tasks
    }

    pub(crate) fn release_terminal_session(&self, session_id: &SessionId) {
        let mut sessions = self.lock();
        if sessions.get(session_id).is_some_and(|session| {
            session
                .tasks
                .values()
                .all(|entry| entry.state != TaskLiveState::Running)
        }) {
            sessions.remove(session_id);
        }
    }

    fn running_entries(&self, session_id: &SessionId) -> Vec<TaskEntry> {
        self.lock()
            .get(session_id)
            .map_or_else(Vec::new, |session| {
                session
                    .tasks
                    .values()
                    .filter(|entry| entry.state == TaskLiveState::Running)
                    .cloned()
                    .collect()
            })
    }

    /// Removes and returns the whole session projection (delete fence).
    fn remove_session(&self, session_id: &SessionId) -> Vec<TaskEntry> {
        self.lock()
            .remove(session_id)
            .map_or_else(Vec::new, |session| session.tasks.into_values().collect())
    }

    pub(crate) fn close_admission(&self) {
        let _sessions = self.lock();
        self.shutdown.send_modify(|state| state.closed = true);
    }

    fn stop_current_generation(&self) -> Vec<SessionId> {
        let sessions = self.lock();
        self.shutdown
            .send_modify(|state| state.generation = state.generation.wrapping_add(1));
        sessions
            .iter()
            .filter(|(_, session)| session.has_owned_work())
            .map(|(session_id, _)| session_id.clone())
            .collect()
    }
}

fn pipeline_join_result(failure: Option<Arc<tokio::task::JoinError>>) -> Result<(), HaiderError> {
    match failure {
        Some(error) => Err(HaiderError::new(
            ErrorCode::Internal,
            format!("background task pipeline failed during close: {error}"),
            true,
        )),
        None => Ok(()),
    }
}
/// The one `task_kill` control effect (existing process ceiling).
struct TaskKillEffect {
    task: TaskId,
    name: String,
    pid: i32,
}

impl EffectOperation for TaskKillEffect {
    fn effect_class(&self) -> haider_protocol::effect::EffectClass {
        haider_protocol::effect::EffectClass::ProcessExec
    }

    fn summary(&self) -> String {
        format!("kill background task `{}` ({})", self.name, self.task)
    }

    fn arguments(&self) -> ToolResult<serde_json::Value> {
        Ok(json!({
            "task_id": self.task,
            "pid": self.pid,
        }))
    }
}

/// Worker-side coordinates for one background spawn.
pub(crate) struct TaskSpawnContext {
    pub(crate) session_id: SessionId,
    pub(crate) run_id: RunId,
    pub(crate) branch_id: Option<BranchId>,
    pub(crate) agent_id: Option<AgentId>,
    pub(crate) call_id: String,
}

/// Stateless handle over the hub-owned registry (the delegation pattern):
/// every clone shares the ONE projection inside the hub.
#[derive(Clone)]
pub(crate) struct TaskFacade {
    pub(crate) hub: SessionHub,
    kill_grace: Duration,
}

impl TaskFacade {
    pub(crate) fn new(hub: SessionHub) -> Self {
        Self {
            hub,
            kill_grace: BACKGROUND_KILL_GRACE,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_kill_grace(hub: SessionHub, kill_grace: Duration) -> Self {
        Self { hub, kill_grace }
    }

    /// Rebuilds one session's registry projection from its journal, exactly
    /// once per daemon life, reaping orphans through the REAL liveness probe.
    pub(crate) async fn adopt_session(&self, session_id: &SessionId) -> Result<(), HaiderError> {
        self.adopt_session_with_probe(session_id, probe_group_liveness)
            .await
    }

    /// Ownership can be read from the journal while recovery is in progress.
    /// Monitor controls must stay responsive without reading a partial output
    /// projection or waiting for an orphan's process group to be reaped.
    pub(crate) async fn owns_task(
        &self,
        session_id: &SessionId,
        task_id: &TaskId,
    ) -> Result<bool, HaiderError> {
        self.start_session_adoption(session_id)?;
        if self.hub.task_registry().get(session_id, task_id).is_some() {
            return Ok(true);
        }
        Ok(self
            .scan_session_tasks(session_id)
            .await?
            .started
            .contains_key(task_id))
    }

    /// Supervisor startup must admit recovery before spawning it. Otherwise
    /// a task first polled after close could reopen the evicted actor. The
    /// supervisor is retired before close drains this shared join registry.
    pub(crate) fn start_session_adoption(&self, session_id: &SessionId) -> Result<(), HaiderError> {
        self.start_session_adoption_with_probe(session_id, probe_group_liveness)
    }

    /// Polled by the supervisor itself. A refused close releases the lease
    /// and resumes startup; retiring the supervisor drops this pending future
    /// before any recovery task can be spawned behind a successful close.
    pub(crate) async fn start_session_adoption_when_available(
        &self,
        session_id: &SessionId,
    ) -> Result<(), HaiderError> {
        let _activity = self.hub.session_activity(session_id).await?;
        self.start_session_adoption(session_id)
    }

    pub(crate) fn start_session_adoption_with_probe<P>(
        &self,
        session_id: &SessionId,
        probe: P,
    ) -> Result<(), HaiderError>
    where
        P: Fn(i32) -> PidLiveness + Send + Sync + 'static,
    {
        let activity = self.hub.try_session_activity(session_id)?;
        let facade = self.clone();
        let session = session_id.clone();
        let admitted = self.hub.task_registry().spawn_pipeline(session_id, async move {
            if let Err(error) = facade
                .adopt_session_with_activity(&session, probe, activity)
                .await
            {
                tracing::warn!(session_id = %session, ?error, "background-task adoption failed at supervisor start");
            }
        });
        if !admitted {
            return Err(HaiderError::new(
                ErrorCode::Busy,
                "background task admission is closed",
                false,
            ));
        }
        Ok(())
    }

    /// LT6 seam: adoption with an injectable pid-liveness probe. A started
    /// fact without a completed fact is an orphan candidate; a live stale
    /// pgid is killed (TERM → grace → KILL) and the completion journaled
    /// honestly — the journal stays the truth across restarts.
    pub(crate) async fn adopt_session_with_probe<P>(
        &self,
        session_id: &SessionId,
        probe: P,
    ) -> Result<(), HaiderError>
    where
        P: Fn(i32) -> PidLiveness + Send + Sync + 'static,
    {
        let activity = self.hub.try_session_activity(session_id)?;
        let facade = self.clone();
        let session = session_id.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        self.hub
            .task_registry()
            .spawn_pipeline(session_id, async move {
                let result = facade
                    .adopt_session_with_activity(&session, probe, activity)
                    .await;
                let _ = send.send(result);
            });
        receive.await.map_err(|error| {
            HaiderError::new(
                ErrorCode::Internal,
                format!("task recovery stopped: {error}"),
                true,
            )
        })?
    }

    async fn adopt_session_with_activity<P>(
        &self,
        session_id: &SessionId,
        probe: P,
        activity: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Result<(), HaiderError>
    where
        P: Fn(i32) -> PidLiveness + Send + Sync,
    {
        let registry = self.hub.task_registry();
        if registry.is_adopted(session_id) {
            return Ok(());
        }
        // The session cohort owns this guard, so dropping a caller cannot
        // release recovery early. Cancellation or a failed scan leaves the
        // readiness flag false and permits the next owner to retry.
        let _adoption_owner = registry.adoption_serial(session_id).lock_owned().await;
        if registry.is_adopted(session_id) {
            return Ok(());
        }
        let scan = self.scan_session_tasks(session_id).await?;
        for (task, started) in scan.started {
            if registry.known(session_id, &task) {
                continue;
            }
            if let Some(completed) = scan.completed.get(&task) {
                let state = completed.state.clone();
                registry.insert_if_absent(
                    session_id,
                    TaskEntry {
                        task: task.clone(),
                        name: completed.name.clone(),
                        command: started.fact.command.clone(),
                        pid: started.fact.pid,
                        started_at_ms: started.fact.started_at_ms,
                        state: TaskLiveState::Terminal(state),
                        run_id: started.run_id.clone(),
                        branch_id: started.branch_id.clone(),
                        agent_id: started.agent_id.clone(),
                        output: completed
                            .artifact
                            .is_none()
                            .then(|| shared_task_output(0, 0)),
                        kill: None,
                        terminal_fact: Some(completed.clone()),
                    },
                );
                continue;
            }
            // Orphan: a prior daemon life started it and never completed it.
            let reap = reap_orphan_group(started.fact.pid, self.kill_grace, &probe).await;
            {
                // Every reaper outcome needs an independent absence witness:
                // even AlreadyDead can originate from a TERM permission or
                // missing-process result. Retain the admitted lease until a
                // read-only probe observes absence. Never signal the numeric
                // orphan PGID after the original sweep relinquishes it.
                let pid = started.fact.pid;
                let retained_activity = Arc::clone(&activity);
                registry.spawn_pipeline(session_id, async move {
                    let _activity = retained_activity;
                    while !matches!(
                        haider_tools::probe_group_liveness_evidence(pid),
                        haider_tools::EvidencePidLiveness::Dead
                    ) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                });
            }
            let reason = match reap {
                haider_tools::OrphanReap::AlreadyDead => {
                    "orphaned by daemon restart (reaper reported already dead; output lost)"
                        .to_owned()
                }
                haider_tools::OrphanReap::Killed => {
                    "orphaned by daemon restart; stale process group termination requested"
                        .to_owned()
                }
                haider_tools::OrphanReap::Failed { message } => bounded_chars(
                    &format!("orphaned by daemon restart; reap failed: {message}"),
                    TASK_FAILURE_REASON_CHARS,
                ),
            };
            let state = TaskTerminalState::Failed { reason };
            let completed = TaskCompleted {
                completion_consumer: None,
                task: task.clone(),
                name: started.fact.name.clone(),
                state: state.clone(),
                elapsed_ms: now_ms().saturating_sub(started.fact.started_at_ms),
                output_bytes: 0,
                output_sha256: None,
                tail: String::new(),
                // An orphaned start has no observed output to digest.
                output_digest: None,
                output_digest_complete: false,
                artifact: None,
                truncated: false,
                full_output_unavailable: false,
                delivery: TaskCompletionDelivery::DeliveredQueued,
                workspace_mutation: None,
            };
            let mut envelopes = [self.task_fact_envelope(
                session_id,
                &started.run_id,
                started.branch_id.as_ref(),
                started.agent_id.as_ref(),
                &format!("task-completed-{}", task.as_str()),
                completed
                    .to_payload_value()
                    .map_err(internal_serialization)?,
                PromptRender::Verbatim,
            )];
            self.hub.append(&mut envelopes).await?;
            registry.insert_if_absent(
                session_id,
                TaskEntry {
                    task: task.clone(),
                    name: started.fact.name.clone(),
                    command: started.fact.command.clone(),
                    pid: started.fact.pid,
                    started_at_ms: started.fact.started_at_ms,
                    state: TaskLiveState::Terminal(state),
                    run_id: started.run_id,
                    branch_id: started.branch_id,
                    agent_id: started.agent_id,
                    output: Some(shared_task_output(0, 0)),
                    kill: None,
                    terminal_fact: Some(completed),
                },
            );
        }
        registry.finish_adoption(session_id);
        Ok(())
    }

    /// Spawns one background task: cap check, the hardened broker spawn (the
    /// effect terminalizes at the spawn boundary), the durable started fact,
    /// registry insertion, and the detached supervision + completion
    /// pipeline. Returns IMMEDIATELY with the typed running result (LT1).
    pub(crate) async fn spawn_background(
        &self,
        context: TaskSpawnContext,
        command: String,
        cwd: Option<String>,
        name: Option<String>,
        broker: &mut EffectBroker,
        policy: &PermissionPolicy,
    ) -> ToolResult<BoundedResult> {
        let registry = self.hub.task_registry();
        let generation = registry.shutdown.borrow().generation;
        self.adopt_session(&context.session_id)
            .await
            .map_err(runtime_tool_error)?;
        let running = registry.running_count(&context.session_id);
        if running >= TASK_CONCURRENCY_CAP {
            return Ok(BoundedResult {
                preview: json!({
                    "status": "refused",
                    "kind": "task_cap_reached",
                    "running": running,
                    "cap": TASK_CONCURRENCY_CAP,
                    "message": "background task cap reached; wait for a completion or task_kill one",
                })
                .to_string(),
                truncated: false,
                truncation: None,
                effects: Vec::new(),
                data: None,
                artifact: None,
                images: Vec::new(),
                cursor: None,
                status: ToolResultStatus::Rejected,
                reason: Some("background task concurrency cap reached".into()),
                presentation: None,
            orchestration: None,
            });
        }
        let name = name.unwrap_or_else(|| default_task_name(&command));
        let mut operation = ProcessExec::new(context.call_id.clone(), command.clone());
        if let Some(cwd) = cwd.as_ref() {
            operation = operation.with_cwd(cwd.clone());
        }
        let operation = BackgroundExec::new(operation, name.clone())?;
        let spawn = broker.process_exec_background(&operation, policy).await?;
        let shell = match self.hub.shell_registry().open(
            haider_rpc::ShellKindWire::Local,
            name.clone(),
            cwd.unwrap_or_else(|| ".".into()),
        ) {
            Ok(shell) => shell,
            Err(error) => {
                let (kill, kill_signal) = task_kill_channel();
                kill.kill();
                let grace = self.kill_grace;
                registry.spawn_pipeline(&context.session_id, async move {
                    supervise_background(spawn, kill_signal, shared_task_output(0, 0), grace).await;
                });
                return Err(ToolError::Runtime {
                    message: format!("cannot register background shell: {error}"),
                });
            }
        };
        if let Err(error) = shell.running() {
            let (kill, kill_signal) = task_kill_channel();
            kill.kill();
            let grace = self.kill_grace;
            registry.spawn_pipeline(&context.session_id, async move {
                supervise_background(spawn, kill_signal, shared_task_output(0, 0), grace).await;
            });
            return Err(ToolError::Runtime {
                message: format!("cannot start registered background shell: {error}"),
            });
        }
        let task = TaskId::new(format!(
            "task-{}",
            &crate::delegation::stable_digest(&[
                context.session_id.as_str(),
                context.run_id.as_str(),
                &context.call_id,
            ])[..16]
        ));
        let started_at_ms = now_ms();
        let pid = spawn.pid;
        let started = TaskStarted {
            task: task.clone(),
            name: name.clone(),
            command: bounded_task_command(&command),
            pid,
            started_at_ms,
        };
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
        if let Err(error) = self.hub.append(&mut envelopes).await {
            // No durable record may mean a leaked child: kill through the
            // supervised ladder so the group is reaped, then fail honestly.
            let (kill, kill_signal) = task_kill_channel();
            kill.kill();
            let grace = self.kill_grace;
            registry.spawn_pipeline(&context.session_id, async move {
                supervise_background(spawn, kill_signal, shared_task_output(0, 0), grace).await;
            });
            let _ = shell.exited(None);
            return Err(runtime_tool_error(error));
        }
        let (kill, kill_signal) = task_kill_channel();
        let output = shared_task_output(TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES);
        registry.insert_at_generation(
            &context.session_id,
            TaskEntry {
                task: task.clone(),
                name: name.clone(),
                command: command.clone(),
                pid,
                started_at_ms,
                state: TaskLiveState::Running,
                run_id: context.run_id.clone(),
                branch_id: context.branch_id.clone(),
                agent_id: context.agent_id.clone(),
                output: Some(Arc::clone(&output)),
                kill: Some(kill.clone()),
                terminal_fact: None,
            },
            generation,
        );
        let facade = self.clone();
        let session_id = context.session_id.clone();
        let pipeline_task = task.clone();
        let output_for_shell = Arc::clone(&output);
        let supervision = supervise_background(spawn, kill_signal, output, self.kill_grace);
        registry.spawn_pipeline(&context.session_id, async move {
            tokio::pin!(supervision);
            let mut close = shell.close_receiver();
            let mut close_open = true;
            let status = loop {
                tokio::select! {
                    status = &mut supervision => break status,
                    changed = close.changed(), if close_open => {
                        if changed.is_err() {
                            close_open = false;
                        } else if *close.borrow_and_update() {
                            kill.kill();
                        }
                    }
                }
            };
            let output_bytes = lock_task_output(&output_for_shell).captured_bytes();
            let _ = shell.add_output(usize::try_from(output_bytes).unwrap_or(usize::MAX));
            let _ = shell.exited(status.exit_code);
            facade
                .complete_task(&session_id, &pipeline_task, status)
                .await;
        });
        Ok(BoundedResult {
            preview: json!({
                "task_id": task,
                "name": name,
                "state": "running",
            })
            .to_string(),
            truncated: false,
            truncation: None,
            effects: Vec::new(),
            data: None,
            artifact: None,
            images: Vec::new(),
            cursor: None,
            status: ToolResultStatus::Completed,
            reason: None,
            presentation: None,
            orchestration: None,
        })
    }

    /// Terminal half of the pipeline: bound output into a CAS artifact,
    /// atomically journal completion evidence and its optional steer, settle
    /// the registry projection, then wake the active run after commit.
    async fn complete_task(
        &self,
        session_id: &SessionId,
        task: &TaskId,
        status: BackgroundExitStatus,
    ) {
        self.complete_task_with_process_signal(session_id, task, status, None)
            .await;
    }

    async fn complete_task_with_process_signal(
        &self,
        session_id: &SessionId,
        task: &TaskId,
        status: BackgroundExitStatus,
        process_signal: Option<haider_protocol::graph::ProcessSignalRecorded>,
    ) {
        let registry = self.hub.task_registry();
        let Some(mut entry) = registry.get(session_id, task) else {
            // The delete fence removed the session projection: the session
            // (and its journal) is gone — nothing to record.
            return;
        };
        let state = if status.killed {
            TaskTerminalState::Killed
        } else if let Some(fault) = status.fault.clone() {
            TaskTerminalState::Failed {
                reason: bounded_chars(&fault, TASK_FAILURE_REASON_CHARS),
            }
        } else if status.exit_code == Some(0) {
            TaskTerminalState::Completed { exit_code: Some(0) }
        } else if let Some(exit_code) = status.exit_code {
            TaskTerminalState::Failed {
                reason: format!("process exited with code {exit_code}"),
            }
        } else if let Some(signal) = status.signal {
            TaskTerminalState::Failed {
                reason: if signal == 9 {
                    "process ended by signal 9 (SIGKILL); out-of-memory termination is possible"
                        .into()
                } else {
                    format!("process ended by signal {signal}")
                },
            }
        } else {
            TaskTerminalState::Failed {
                reason: "process ended without an exit status".into(),
            }
        };
        let Some(output) = entry.output.as_ref() else {
            tracing::warn!(%session_id, task = %task, "running task lost its live output buffer");
            return;
        };
        let (output_bytes, output_lines, output_sha256, truncated, tail, retained) = {
            let buffer = lock_task_output(output);
            (
                buffer.total_bytes(),
                buffer.source_lines(),
                buffer.output_sha256(),
                buffer.truncated(),
                buffer.tail_lossy(),
                buffer.retained().to_vec(),
            )
        };
        // The completion event ARRIVES with its digest: the shared foreground
        // adapter selects secret-redacted output under the notice budget
        // (single reduction path), so the
        // model can decide without a wake-up read. A digest displays the
        // complete output only when nothing was dropped beyond the
        // retention cap either.
        let failed = !matches!(state, TaskTerminalState::Completed { .. });
        let (output_digest, output_digest_complete) =
            haider_tools::task_completion_digest_with_source(
                &entry.command,
                &retained,
                failed,
                Some((
                    usize::try_from(output_bytes).unwrap_or(usize::MAX),
                    output_lines,
                )),
            )
            .map_or((None, false), |(digest, complete)| {
                (Some(digest), complete && !truncated)
            });
        let (artifact, full_output_unavailable) = if retained.is_empty() {
            (None, false)
        } else {
            match self.hub.put_internal_artifact(retained).await {
                Ok(artifact) => (Some(artifact), false),
                Err(error) => {
                    tracing::warn!(%session_id, task = %task, ?error, "task output artifact was not stored");
                    (None, true)
                }
            }
        };
        let mut completed = TaskCompleted {
            completion_consumer: None,
            task: task.clone(),
            name: entry.name.clone(),
            state: state.clone(),
            elapsed_ms: now_ms().saturating_sub(entry.started_at_ms),
            output_bytes,
            output_sha256: Some(output_sha256),
            tail,
            output_digest,
            output_digest_complete,
            artifact,
            truncated,
            full_output_unavailable,
            delivery: TaskCompletionDelivery::DeliveredQueued,
            workspace_mutation: status.workspace_mutation.clone(),
        };
        if completed.artifact.is_some() {
            // Publish the CAS reference and discard the registry and
            // completion-local live buffer handles immediately after the
            // durable write succeeds.
            // The provisional fact also preserves summary metadata while
            // delivery and journaling finish; `set_terminal` replaces it
            // with the final delivery disposition below.
            registry.stage_durable_output(session_id, task, &completed);
            entry.output = None;
        }
        let notice =
            haider_core::task_event_notice(&TaskEventPayload::TaskCompleted(completed.clone()));
        let steer = match self.active_run(session_id).await {
            Ok(Some((run, branch))) => {
                match self.completion_steer_command(session_id, &run, branch, &entry, &notice) {
                    Ok(command) => Some(command),
                    Err(error) => {
                        tracing::warn!(%session_id, task = %task, ?error, "task completion steer could not be encoded; delivering queued");
                        None
                    }
                }
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%session_id, task = %task, ?error, "active-run scan failed; delivering queued");
                None
            }
        };
        let payload = match completed.to_payload_value() {
            Ok(payload) => payload,
            Err(error) => {
                completed.state = TaskTerminalState::Failed {
                    reason: "process exited, but completion evidence could not be encoded".into(),
                };
                tracing::warn!(%session_id, task = %task, ?error, "task completion fact was not encodable");
                registry.set_terminal(session_id, task, completed.state.clone(), completed);
                return;
            }
        };
        let envelope = self.task_fact_envelope(
            session_id,
            &entry.run_id,
            entry.branch_id.as_ref(),
            entry.agent_id.as_ref(),
            &format!("task-completed-{}", task.as_str()),
            payload,
            PromptRender::Verbatim,
        );
        let process = process_signal.map(|signal| haider_core::ProcessSignalCommand {
            session_id: session_id.clone(),
            worker_generation: self.hub.worker_generation(),
            branch_id: entry.branch_id.clone(),
            signal,
            stamp_workspace_revision: true,
            device_id: self.hub.device_id(),
        });
        let had_steer = steer.is_some();
        let mut committed = self
            .hub
            .record_task_completion(envelope.clone(), process.clone(), steer)
            .await;
        if committed.is_err() && had_steer {
            // Acceptance and completion rolled back together. Retry only the
            // queued completion; never expose a notice without its evidence.
            tracing::warn!(%session_id, task = %task, error = ?committed.as_ref().err(), "task completion steer transaction failed; retrying queued");
            committed = self
                .hub
                .record_task_completion(envelope, process, None)
                .await;
        }
        match committed {
            Ok(commit) => {
                let completed = commit.completion;
                registry.set_terminal(session_id, task, completed.state.clone(), completed);
                if let Some(wake) = commit.wake
                    && let Err(error) = self
                        .hub
                        .wake_task_completion(session_id, wake, notice)
                        .await
                {
                    // The committed steer owns the single prompt copy even
                    // when the best-effort live wake fails (the S1 law).
                    tracing::warn!(%session_id, task = %task, ?error, "durable task-completion steer wake was not delivered");
                }
            }
            Err(error) => {
                completed.state = TaskTerminalState::Failed {
                    reason: "process exited, but completion evidence could not be journaled".into(),
                };
                tracing::warn!(%session_id, task = %task, ?error, "task completion fact was not journaled");
                registry.set_terminal(session_id, task, completed.state.clone(), completed);
            }
        }
    }

    /// Bounded tail/cursor read (LT5): no broker — reading output is not an
    /// effect (the `request_input`/`message_subagent` actor-owned pattern).
    pub(crate) async fn task_output(
        &self,
        session_id: &SessionId,
        task_id: &str,
        cursor: Option<u64>,
    ) -> ToolResult<BoundedResult> {
        if task_id.starts_with("capture:") || task_id.starts_with("cap:") {
            return self
                .foreground_capture_page(session_id, task_id, cursor)
                .await;
        }
        self.adopt_session(session_id)
            .await
            .map_err(runtime_tool_error)?;
        let task = TaskId::new(task_id);
        let Some(entry) = self.hub.task_registry().get(session_id, &task) else {
            return Ok(unknown_task_result(task_id));
        };
        let terminal_fact = entry.terminal_fact.clone();
        let artifact = match &entry.state {
            TaskLiveState::Running => None,
            TaskLiveState::Terminal(_) => terminal_fact
                .as_ref()
                .and_then(|fact| fact.artifact.clone()),
        };
        let state = task_state_value(&entry.state);
        let (preview, result_cursor, truncated, provenance) = match cursor {
            None => {
                // A terminal status read carries the completion digest, so
                // "where a result exists" the status ARRIVES with it (972
                // cross-report finding #1); a running task has no digest yet.
                let (output_bytes, truncated, tail, output_sha256, digest) =
                    if let Some(fact) = terminal_fact.as_ref() {
                        (
                            fact.output_bytes,
                            fact.truncated,
                            fact.tail.clone(),
                            fact.output_sha256.clone(),
                            fact.output_digest.clone(),
                        )
                    } else {
                        let Some(output) = entry.output.as_ref() else {
                            return Err(missing_task_output_backing(&task));
                        };
                        let buffer = lock_task_output(output).live_snapshot();
                        (
                            buffer.total_bytes(),
                            buffer.truncated(),
                            buffer.tail_lossy(),
                            Some(buffer.output_sha256()),
                            None,
                        )
                    };
                (
                    json!({
                        "task_id": task,
                        "name": entry.name,
                        "state": state,
                        "output_bytes": output_bytes,
                        "truncated": truncated,
                        "tail": tail,
                        "digest": digest,
                    }),
                    None,
                    truncated,
                    output_sha256.map(|sha256| (output_bytes, sha256)),
                )
            }
            Some(cursor) => {
                let (bytes, next_cursor, exhausted, output_bytes, truncated, output_sha256) =
                    if let Some((artifact, output_bytes, truncated, output_sha256)) =
                        terminal_fact.as_ref().and_then(|fact| {
                            fact.artifact.as_ref().map(|artifact| {
                                (
                                    artifact,
                                    fact.output_bytes,
                                    fact.truncated,
                                    fact.output_sha256.clone(),
                                )
                            })
                        })
                    {
                        let retained = self
                            .hub
                            .get_internal_artifact(artifact)
                            .await
                            .map_err(|error| ToolError::cas(error.message))?;
                        let (bytes, next_cursor, exhausted) =
                            read_task_output_page(&retained, cursor, TASK_OUTPUT_READ_BYTES);
                        (
                            bytes,
                            next_cursor,
                            exhausted,
                            output_bytes,
                            truncated,
                            output_sha256,
                        )
                    } else {
                        let Some(output) = entry.output.as_ref() else {
                            return Err(missing_task_output_backing(&task));
                        };
                        let buffer = lock_task_output(output).live_snapshot();
                        let (bytes, next_cursor, exhausted) = read_task_output_page(
                            buffer.retained(),
                            cursor,
                            TASK_OUTPUT_READ_BYTES,
                        );
                        (
                            bytes,
                            next_cursor,
                            exhausted,
                            buffer.total_bytes(),
                            buffer.truncated(),
                            terminal_fact.as_ref().map_or_else(
                                || Some(buffer.output_sha256()),
                                |fact| fact.output_sha256.clone(),
                            ),
                        )
                    };
                (
                    json!({
                        "task_id": task,
                        "name": entry.name,
                        "state": state,
                        "output_bytes": output_bytes,
                        "truncated": truncated,
                        "chunk": String::from_utf8_lossy(&bytes).into_owned(),
                        "next_cursor": next_cursor,
                        "exhausted": exhausted,
                    }),
                    Some(next_cursor.to_string()),
                    truncated,
                    output_sha256.map(|sha256| (output_bytes, sha256)),
                )
            }
        };
        let mut result = BoundedResult {
            preview: preview.to_string(),
            truncated,
            truncation: None,
            effects: Vec::new(),
            data: None,
            artifact,
            images: Vec::new(),
            cursor: result_cursor,
            status: ToolResultStatus::Completed,
            reason: None,
            presentation: None,
            orchestration: None,
        };
        if truncated && let Some((original_bytes, sha256)) = provenance {
            result.declare_truncation(ToolTruncation {
                truncated: true,
                original_bytes,
                payload_bytes: result.preview.len() as u64,
                sha256,
            });
        }
        Ok(result)
    }

    /// Brokered pgid kill (LT5): journals intent/outcome around the
    /// supervised TERM → grace → KILL ladder and waits for the terminal
    /// settle so `Ok` means the group actually died.
    pub(crate) async fn task_kill(
        &self,
        session_id: &SessionId,
        task_id: &str,
        broker: &mut EffectBroker,
        policy: &PermissionPolicy,
    ) -> ToolResult<BoundedResult> {
        self.adopt_session(session_id)
            .await
            .map_err(runtime_tool_error)?;
        let task = TaskId::new(task_id);
        let Some(entry) = self.hub.task_registry().get(session_id, &task) else {
            return Ok(unknown_task_result(task_id));
        };
        if let TaskLiveState::Terminal(state) = &entry.state {
            return Ok(BoundedResult {
                preview: json!({
                    "task_id": task,
                    "status": "already_terminal",
                    "state": task_state_value(&TaskLiveState::Terminal(state.clone())),
                })
                .to_string(),
                truncated: false,
                truncation: None,
                effects: Vec::new(),
                data: None,
                artifact: None,
                images: Vec::new(),
                cursor: None,
                status: ToolResultStatus::Completed,
                reason: None,
                presentation: None,
                orchestration: None,
            });
        }
        let operation = TaskKillEffect {
            task: task.clone(),
            name: entry.name.clone(),
            pid: entry.pid,
        };
        let intent = broker.begin_task_effect(&operation, policy).await?;
        let result = self.kill_and_settle(session_id, &task, &entry).await;
        let state = broker.finish_task_effect(&intent, result).await?;
        Ok(BoundedResult {
            preview: json!({
                "task_id": task,
                "status": "killed",
                "state": task_state_value(&TaskLiveState::Terminal(state)),
            })
            .to_string(),
            truncated: false,
            truncation: None,
            effects: Vec::new(),
            data: None,
            artifact: None,
            images: Vec::new(),
            cursor: None,
            status: ToolResultStatus::Completed,
            reason: None,
            presentation: None,
            orchestration: None,
        })
    }

    async fn kill_and_settle(
        &self,
        session_id: &SessionId,
        task: &TaskId,
        entry: &TaskEntry,
    ) -> ToolResult<TaskTerminalState> {
        let Some(kill) = entry.kill.as_ref() else {
            return Err(ToolError::Runtime {
                message: format!("background task `{task}` has no live supervision to kill"),
            });
        };
        kill.kill();
        let deadline = tokio::time::Instant::now() + self.kill_grace * 2 + KILL_SETTLE_MARGIN;
        loop {
            if let Some(TaskEntry {
                state: TaskLiveState::Terminal(state),
                ..
            }) = self.hub.task_registry().get(session_id, task)
            {
                return Ok(state);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ToolError::Runtime {
                    message: format!(
                        "background task `{task}` did not settle after the kill ladder"
                    ),
                });
            }
            tokio::time::sleep(KILL_SETTLE_POLL).await;
        }
    }

    /// Latest run a steer can actually reach: nonterminal, not cancelling,
    /// and not merely Queued — a queued run has no live harness to nudge,
    /// and its prompt is compiled AFTER the completion fact lands, so the
    /// Verbatim fact already reaches it (queued delivery, honestly).
    async fn active_run(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<(RunId, Option<BranchId>)>, HaiderError> {
        let mut cursor = 0;
        let mut states = HashMap::<RunId, (RunState, Option<BranchId>, u64)>::new();
        loop {
            let page = self
                .hub
                .read_internal_session_for(
                    haider_platform::phase_trace::StoreReadCaller::Tasks,
                    session_id,
                    cursor,
                    256,
                )
                .await?;
            if page.is_empty() {
                break;
            }
            cursor = page.last().map_or(cursor, |envelope| envelope.seq);
            for envelope in page {
                let Some(run_id) = envelope.run_id.clone() else {
                    continue;
                };
                if let Ok(haider_protocol::EventPayload::RunState(state)) =
                    envelope.payload.decode_event()
                {
                    states.insert(run_id, (state, envelope.branch_id, envelope.seq));
                }
            }
        }
        Ok(states
            .into_iter()
            .filter(|(_, (state, _, _))| {
                !state.is_terminal() && *state != RunState::Cancelling && *state != RunState::Queued
            })
            .max_by_key(|(_, (_, _, seq))| *seq)
            .map(|(run_id, (_, branch_id, _))| (run_id, branch_id)))
    }

    /// Delivers a durable typed subsystem notification to an active run
    /// without starting provider work when the session is idle. The caller's
    /// separately journaled fact remains the queued/next-turn fallback.
    pub(crate) async fn deliver_notification(
        &self,
        session_id: &SessionId,
        notification_id: &str,
        notice: &str,
    ) -> Result<bool, HaiderError> {
        let Some((run_id, branch_id)) = self.active_run(session_id).await? else {
            return Ok(false);
        };
        let identity = format!("{notification_id}-{}", run_id.as_str());
        let request_json = serde_json::to_string(&json!({
            "session_id": session_id,
            "run_id": run_id,
            "notification_id": notification_id,
            "text": notice,
            "mode": DeliveryMode::Steer,
        }))
        .map_err(internal_serialization)?;
        let accepted = self
            .hub
            .accept_internal_turn(TurnAcceptCommand {
                command_id: format!("notification-steer-{identity}"),
                request_digest: crate::delegation::digest_bytes(request_json.as_bytes()),
                request_json,
                session_id: session_id.clone(),
                worker_generation: self.hub.worker_generation(),
                branch_id,
                run_id,
                agent_id: None,
                text: notice.to_owned(),
                attachments: Vec::new(),
                mode: DeliveryMode::Steer,
                queued_event_id: EventId::new(format!("notification-steer-queued-{identity}")),
                user_event_id: EventId::new(format!("notification-steer-user-{identity}")),
                active_event_id: EventId::new(format!("notification-steer-active-{identity}")),
                device_id: self.hub.device_id(),
            })
            .await?;
        if accepted.disposition != TurnAdmissionDisposition::SteerPending {
            let request_json = serde_json::to_string(&json!({
                "session_id": session_id,
                "run_id": accepted.run_id,
                "reason": "notification-steer-race",
            }))
            .map_err(internal_serialization)?;
            let cancel = TurnCancelCommand {
                command_id: format!("notification-steer-race-cancel-{identity}"),
                request_digest: crate::delegation::digest_bytes(request_json.as_bytes()),
                request_json,
                session_id: session_id.clone(),
                worker_generation: self.hub.worker_generation(),
                run_id: accepted.run_id.clone(),
                cancelling_event_id: EventId::new(format!(
                    "notification-steer-race-cancelling-{identity}"
                )),
                device_id: self.hub.device_id(),
            };
            if let Err(error) = self.hub.cancel_internal_turn(cancel).await {
                tracing::warn!(%session_id, ?error, "stray notification admission was not cancelled");
            }
            return Ok(false);
        }
        if let Err(error) = self
            .hub
            .submit_internal_nudge(accepted, notice.to_owned())
            .await
        {
            tracing::warn!(%session_id, ?error, "durable notification steer wake was not delivered");
        }
        Ok(true)
    }

    /// Prepare receipt coordinates; the store admits this only in the
    /// same transaction as the evidence it announces.
    fn completion_steer_command(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        branch_id: Option<BranchId>,
        entry: &TaskEntry,
        notice: &str,
    ) -> Result<TurnAcceptCommand, HaiderError> {
        let identity = format!("{}-{}", entry.task.as_str(), run_id.as_str());
        let request_json = serde_json::to_string(&json!({
            "session_id": session_id,
            "run_id": run_id,
            "task": entry.task,
            "text": notice,
            "mode": DeliveryMode::Steer,
        }))
        .map_err(internal_serialization)?;
        Ok(TurnAcceptCommand {
            command_id: format!("task-steer-{identity}"),
            request_digest: crate::delegation::digest_bytes(request_json.as_bytes()),
            request_json,
            session_id: session_id.clone(),
            worker_generation: self.hub.worker_generation(),
            branch_id,
            run_id: run_id.clone(),
            agent_id: entry.agent_id.clone(),
            text: notice.to_owned(),
            attachments: Vec::new(),
            mode: DeliveryMode::Steer,
            queued_event_id: EventId::new(format!("task-steer-queued-{identity}")),
            user_event_id: EventId::new(format!("task-steer-user-{identity}")),
            active_event_id: EventId::new(format!("task-steer-active-{identity}")),
            device_id: self.hub.device_id(),
        })
    }

    async fn scan_session_tasks(&self, session_id: &SessionId) -> Result<TaskScan, HaiderError> {
        let mut cursor = 0;
        let mut scan = TaskScan::default();
        loop {
            let page = self
                .hub
                .read_internal_session_for(
                    haider_platform::phase_trace::StoreReadCaller::Tasks,
                    session_id,
                    cursor,
                    256,
                )
                .await?;
            if page.is_empty() {
                return Ok(scan);
            }
            cursor = page.last().map_or(cursor, |envelope| envelope.seq);
            for envelope in page {
                let Some(event) = TaskEventPayload::from_payload_value(&envelope.payload) else {
                    continue;
                };
                match event {
                    TaskEventPayload::TaskStarted(fact) => {
                        scan.started.insert(
                            fact.task.clone(),
                            ScannedStart {
                                fact,
                                run_id: envelope
                                    .run_id
                                    .unwrap_or_else(|| RunId::new("task-unknown-run")),
                                branch_id: envelope.branch_id,
                                agent_id: envelope.agent_id,
                            },
                        );
                    }
                    TaskEventPayload::TaskCompleted(fact) => {
                        scan.completed.insert(fact.task.clone(), fact);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn task_fact_envelope(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        event_id: &str,
        payload: serde_json::Value,
        prompt: PromptRender,
    ) -> RawEnvelope {
        EventEnvelope {
            schema_version: SCHEMA_VERSION,
            event_id: EventId::new(event_id),
            seq: 0,
            session_id: session_id.clone(),
            branch_id: branch_id.cloned(),
            run_id: Some(run_id.clone()),
            agent_id: agent_id.cloned(),
            device_id: self.hub.device_id(),
            authority_epoch: 0,
            worker_generation: self.hub.worker_generation(),
            causation_id: None,
            correlation_id: None,
            committed_at_ms: 0,
            render: RenderTargets {
                ui: true,
                durable: true,
                prompt,
            },
            payload: payload.into(),
        }
    }
}

/// Test-only fact builder: the exact production envelope shape without a
/// spawned child, for staging prior-life journal states.
#[cfg(test)]
pub(crate) fn test_task_fact_envelope(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    event_id: &str,
    payload: serde_json::Value,
) -> RawEnvelope {
    TaskFacade::new(hub.clone()).task_fact_envelope(
        session_id,
        run_id,
        None,
        None,
        event_id,
        payload,
        PromptRender::Verbatim,
    )
}

#[derive(Default)]
struct TaskScan {
    started: HashMap<TaskId, ScannedStart>,
    completed: HashMap<TaskId, TaskCompleted>,
}

struct ScannedStart {
    fact: TaskStarted,
    run_id: RunId,
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
}

impl SessionHub {
    /// Session-delete fence (LT7): kill every live pgid this session owns —
    /// registry entries via their supervised ladders (their completion
    /// pipelines find the projection gone and record nothing into the
    /// deleted journal), plus prior-life journal orphans via detached reaps.
    pub(crate) async fn fence_background_tasks(&self, session_id: &SessionId) {
        let entries = self.task_registry().remove_session(session_id);
        let mut fenced_pids = Vec::new();
        for entry in entries {
            fenced_pids.push(entry.pid);
            if entry.state == TaskLiveState::Running
                && let Some(kill) = entry.kill.as_ref()
            {
                kill.kill();
            }
        }
        // Prior-life orphans exist only in the journal (about to be
        // deleted): read the store directly — the session actor is already
        // stopped at this point in the delete path.
        let mut cursor = 0;
        let mut started = HashMap::<TaskId, i32>::new();
        let mut completed = std::collections::HashSet::<TaskId>::new();
        loop {
            let Ok(page) = self.store_read(session_id, cursor, 256).await else {
                break;
            };
            if page.is_empty() {
                break;
            }
            cursor = page.last().map_or(cursor, |envelope| envelope.seq);
            for envelope in page {
                match TaskEventPayload::from_payload_value(&envelope.payload) {
                    Some(TaskEventPayload::TaskStarted(fact)) => {
                        started.insert(fact.task, fact.pid);
                    }
                    Some(TaskEventPayload::TaskCompleted(fact)) => {
                        completed.insert(fact.task);
                    }
                    None => {}
                }
            }
        }
        for (task, pid) in started {
            if completed.contains(&task) || fenced_pids.contains(&pid) {
                continue;
            }
            tokio::spawn(reap_orphan_group(
                pid,
                BACKGROUND_KILL_GRACE,
                probe_group_liveness,
            ));
        }
    }

    /// Signal the admitted background cohort without awaiting completion.
    fn request_background_task_stop(&self) -> Vec<SessionId> {
        let registry = self.task_registry();
        let sessions = registry.stop_current_generation();
        for session_id in &sessions {
            for entry in registry.running_entries(session_id) {
                if let Some(kill) = entry.kill.as_ref() {
                    kill.kill();
                }
            }
        }
        sessions
    }

    /// Daemon-shutdown fence (LT7): every running task's pgid dies with the
    /// daemon. Kills are requested through the supervised ladders and given
    /// a bounded settle so completion facts can still journal before the
    /// hub drains. Return that same deadline for the full completion drain.
    pub(crate) async fn shutdown_background_tasks(&self) -> tokio::time::Instant {
        let deadline = tokio::time::Instant::now() + BACKGROUND_KILL_GRACE + KILL_SETTLE_MARGIN;
        let registry = self.task_registry();
        let sessions = self.request_background_task_stop();
        if sessions.is_empty() {
            return deadline;
        }
        while tokio::time::Instant::now() < deadline {
            if sessions
                .iter()
                .all(|session_id| !registry.has_session_owned_work(session_id))
            {
                return deadline;
            }
            tokio::time::sleep(KILL_SETTLE_POLL).await;
        }
        tracing::warn!("background tasks did not settle before shutdown; next start reaps orphans");
        deadline
    }
}

fn task_state_value(state: &TaskLiveState) -> serde_json::Value {
    match state {
        TaskLiveState::Running => json!("running"),
        TaskLiveState::Terminal(terminal) => {
            serde_json::to_value(terminal).unwrap_or_else(|_| json!("terminal"))
        }
    }
}

fn unknown_task_result(task_id: &str) -> BoundedResult {
    BoundedResult {
        preview: json!({
            "status": "unknown_task",
            "task_id": task_id,
            "message": "no background task with this id exists in this session",
        })
        .to_string(),
        truncated: false,
        truncation: None,
        effects: Vec::new(),
        data: None,
        artifact: None,
        images: Vec::new(),
        cursor: None,
        status: ToolResultStatus::Unknown,
        reason: Some("no background task with this id exists in this session".into()),
        presentation: None,
        orchestration: None,
    }
}

fn bounded_chars(text: &str, cap: usize) -> String {
    text.chars().take(cap).collect()
}

fn bounded_task_command(command: &str) -> String {
    haider_tools::elide_text_head_tail(
        command,
        TASK_COMMAND_SUMMARY_BYTES,
        "background_task_command",
    )
    .map_or_else(|| command.to_owned(), |elided| elided.text)
}

fn missing_task_output_backing(task: &TaskId) -> ToolError {
    ToolError::Lifecycle {
        message: format!("background task `{task}` has no readable output backing"),
    }
}

fn read_task_output_page(retained: &[u8], cursor: u64, max: usize) -> (Vec<u8>, u64, bool) {
    let retained_len = u64::try_from(retained.len()).unwrap_or(u64::MAX);
    let start = usize::try_from(cursor.min(retained_len)).unwrap_or(usize::MAX);
    let start = start.min(retained.len());
    let end = start.saturating_add(max).min(retained.len());
    (
        retained[start..end].to_vec(),
        u64::try_from(end).unwrap_or(u64::MAX),
        end >= retained.len(),
    )
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn runtime_tool_error(error: HaiderError) -> ToolError {
    ToolError::Runtime {
        message: error.message,
    }
}

fn internal_serialization(error: serde_json::Error) -> HaiderError {
    HaiderError::new(
        haider_protocol::error::ErrorCode::Internal,
        format!("cannot encode background task fact: {error}"),
        false,
    )
}

#[path = "tasks_autobackground.rs"]
mod autobackground;
pub(crate) use autobackground::{
    ForegroundTransfer, SCRIPT_PROCESS, TaskCapture, foreground_bounds, foreground_wait,
};

#[cfg(test)]
pub(crate) use autobackground::FOREGROUND_WAIT;
#[cfg(all(test, unix))]
pub(crate) use autobackground::{
    TEST_OBSERVATION, TEST_TRANSFER_PAUSE, TransferPause, TransferPausePoint,
};

#[cfg(test)]
#[path = "tasks_capture_tests.rs"]
mod capture_tests;

#[cfg(test)]
#[path = "tasks_eviction_tests.rs"]
mod eviction_tests;

#[cfg(test)]
#[path = "task_progress_wire_tests.rs"]
mod task_progress_wire_tests;
