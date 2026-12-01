//! Long-lived background shell tasks (W-A).
//!
//! [`EffectBroker::process_exec_background`] is the ONE spawn seam for
//! detached tasks. It reuses the hardened foreground confinement — the
//! anchored cwd re-walk, `env_clear`, and an own process group so kill is a
//! pgid kill — and adds the gate52 fd close-sweep: a background child
//! outlives the turn, so an accidentally inherited descriptor outlives the
//! caller's expectations with it (the daemon auto-spawn lesson).
//!
//! The broker effect terminalizes at successful spawn (the `spawn_subagent`
//! precedent): supervision transfers to the session-scoped registry, the
//! child is never entered into the broker's foreground [`ProcessRegistry`],
//! and broker close at turn end therefore never touches it — outliving the
//! turn is the feature, not a leak.

use crate::broker::{EffectBroker, EffectOperation, PermissionPolicy};
use crate::process::{
    Captured, OutputPipeClosure, PreparedProcessExec, ProcessBounds, ProcessExec,
    begin_group_termination, kill_group_for_sweep, observe_process_leader_exit,
    platform_group_exists, process_arguments, process_group_exists, read_output,
    reap_process_leader, set_anchored_current_dir, shell_command, signal_group,
    signal_group_for_sweep,
};
use crate::workspace_receipt::WorkspaceReceiptLease;
use crate::{ToolError, ToolResult};
use haider_platform::{ProcessGroup, ProcessId as Pid, ProcessSignal as Signal};
use haider_protocol::effect::WorkspaceMutation;
use haider_protocol::ids::EffectId;
use haider_protocol::item::OutputStream;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::env;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::process::{Child, ChildStderr, ChildStdout};
use tokio::sync::{mpsc, watch};
use tokio::time::{Sleep, sleep};

/// Grace between the group TERM and the KILL escalation for task kills.
pub const BACKGROUND_KILL_GRACE: Duration = Duration::from_secs(2);

/// Hard cap on a task display name.
pub const MAX_TASK_NAME_CHARS: usize = 80;

/// Derives the default display name from the command's first token.
#[must_use]
pub fn default_task_name(command: &str) -> String {
    let token = command.split_whitespace().next().unwrap_or("task");
    let base = token.rsplit('/').next().unwrap_or(token);
    let name: String = base.chars().take(MAX_TASK_NAME_CHARS).collect();
    if name.is_empty() { "task".into() } else { name }
}

/// One background execution request: the confined operation plus its
/// display name. `background: true` joins the canonical argument digest, so
/// an approval for a foreground shape never silently covers the detached
/// shape (and vice versa); the display name deliberately does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundExec {
    operation: ProcessExec,
    name: String,
}

impl BackgroundExec {
    pub fn new(operation: ProcessExec, name: impl Into<String>) -> ToolResult<Self> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(ToolError::invalid_argument(
                "background task name must not be empty",
            ));
        }
        if name.chars().count() > MAX_TASK_NAME_CHARS {
            return Err(ToolError::invalid_argument(format!(
                "background task name must be at most {MAX_TASK_NAME_CHARS} characters"
            )));
        }
        Ok(Self { operation, name })
    }

    pub fn operation(&self) -> &ProcessExec {
        &self.operation
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

fn background_arguments(operation: &ProcessExec) -> ToolResult<Value> {
    let mut arguments =
        process_arguments(&operation.command, &operation.cwd, &operation.env_allowlist)?;
    arguments["background"] = Value::Bool(true);
    Ok(arguments)
}

impl EffectOperation for BackgroundExec {
    fn effect_class(&self) -> haider_protocol::effect::EffectClass {
        haider_protocol::effect::EffectClass::ProcessExec
    }

    fn summary(&self) -> String {
        format!(
            "run background task `{}`: {}",
            self.name, self.operation.command
        )
    }

    fn arguments(&self) -> ToolResult<Value> {
        let mut arguments = background_arguments(&self.operation)?;
        arguments["name"] = Value::String(self.name.clone());
        Ok(arguments)
    }

    fn canonical_arguments(&self, workspace_root: &Path) -> ToolResult<Value> {
        background_arguments(&self.operation.resolved(workspace_root)?)
    }

    fn approval_preview(&self) -> Vec<String> {
        vec![
            format!("Exact command: {}", self.operation.command),
            format!(
                "Escaped command: {}",
                serde_json::to_string(&self.operation.command)
                    .unwrap_or_else(|_| format!("{:?}", self.operation.command))
            ),
            format!("Working directory: {}", self.operation.cwd.display()),
            "Background: detached from the turn; completion reports as a session message".into(),
        ]
    }
}

struct PreparedBackgroundExec<'a> {
    prepared: &'a PreparedProcessExec,
    name: &'a str,
}

impl EffectOperation for PreparedBackgroundExec<'_> {
    fn effect_class(&self) -> haider_protocol::effect::EffectClass {
        haider_protocol::effect::EffectClass::ProcessExec
    }

    fn summary(&self) -> String {
        format!(
            "run background task `{}`: {} [detached; output cap {} bytes]",
            self.name,
            self.prepared.operation.command,
            haider_protocol::task::TASK_OUTPUT_RETAIN_BYTES,
        )
    }

    fn arguments(&self) -> ToolResult<Value> {
        let mut arguments = background_arguments(&self.prepared.operation)?;
        arguments["name"] = Value::String(self.name.to_owned());
        Ok(arguments)
    }

    fn canonical_arguments(&self, _workspace_root: &Path) -> ToolResult<Value> {
        background_arguments(&self.prepared.operation)
    }

    fn approval_preview(&self) -> Vec<String> {
        vec![
            format!("Exact command: {}", self.prepared.operation.command),
            format!(
                "Escaped command: {}",
                serde_json::to_string(&self.prepared.operation.command)
                    .unwrap_or_else(|_| format!("{:?}", self.prepared.operation.command))
            ),
            format!(
                "Working directory: {}",
                self.prepared.operation.cwd.display()
            ),
            "Background: detached from the turn; completion reports as a session message".into(),
        ]
    }
}

/// A freshly spawned background child. Cancellation ownership remains with
/// this value until supervision relinquishes it before reaping the leader.
/// Dropping an untransferred owner terminates its original process group.
pub struct BackgroundSpawn {
    pub call_id: String,
    pub effect: EffectId,
    /// Process-group leader pid (`pgid == pid`).
    pub pid: i32,
    process: BackgroundChild,
    stdout: ChildStdout,
    stderr: ChildStderr,
    pid_handle: Pid,
    workspace_root: PathBuf,
    workspace_receipt: WorkspaceReceiptLease,
}

// Keep Child and cancellation authority together. Drop runs before the
// Child field is released, so a live or unreaped leader still pins its PGID.
struct BackgroundChild {
    child: Option<Child>,
    group: ProcessGroup,
    pid: Pid,
    cancel_on_drop: bool,
}

impl Drop for BackgroundChild {
    fn drop(&mut self) {
        if !self.cancel_on_drop {
            return;
        }
        let Some(child) = self.child.take() else {
            return;
        };
        let _ = haider_platform::signal_process_group(self.group, Signal::KILL);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Reaping owns only native resources, never a hub/store handle.
            drop(runtime.spawn(reap_abandoned_background(child, self.group, self.pid)));
        } else {
            haider_platform::release_process_group(self.group);
            drop(child);
        }
    }
}

fn report_abandoned_background_error(
    reported: &mut bool,
    pid: Pid,
    phase: &str,
    error: impl std::fmt::Display,
) {
    if !*reported {
        // Cleanup must continue even if a detached caller closed stderr.
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr().lock(),
            format_args!(
                "haiderd: abandoned background group {} {phase} failed; retrying: {error}\n",
                pid.as_raw_nonzero()
            ),
        );
        *reported = true;
    }
}

async fn reap_abandoned_background(mut child: Child, group: ProcessGroup, pid: Pid) {
    // Report the first cleanup fault without flooding stderr on each retry.
    let mut failure_reported = false;
    loop {
        match observe_process_leader_exit(pid).await {
            Ok(()) => break,
            Err(error) => report_abandoned_background_error(
                &mut failure_reported,
                pid,
                "leader observation",
                error,
            ),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    loop {
        #[cfg(target_os = "macos")]
        let complete = haider_platform::process_group_contains_only_leader(group, pid);
        #[cfg(not(target_os = "macos"))]
        let complete = haider_platform::process_group_exists(group).map(|exists| !exists);
        match complete {
            Ok(true) => break,
            Ok(false) => {
                let _ = haider_platform::signal_process_group(group, Signal::KILL);
            }
            Err(error) => report_abandoned_background_error(
                &mut failure_reported,
                pid,
                "group observation",
                error,
            ),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Relinquish authority BEFORE reaping: never probe/signal this numeric
    // group again after the leader can release its PID for reuse.
    haider_platform::release_process_group(group);
    loop {
        match child.wait().await {
            Ok(_) => return,
            Err(error) => {
                report_abandoned_background_error(&mut failure_reported, pid, "leader reap", error)
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl std::fmt::Debug for BackgroundSpawn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackgroundSpawn")
            .field("call_id", &self.call_id)
            .field("effect", &self.effect)
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl EffectBroker {
    /// Begins one short task-control effect (`task_kill`): intent →
    /// authorize → dispatched, exactly the `begin_agent_spawn` shape. The
    /// caller performs the control action, then terminalizes with
    /// [`Self::finish_task_effect`].
    pub async fn begin_task_effect<O>(
        &mut self,
        operation: &O,
        policy: &PermissionPolicy,
    ) -> ToolResult<haider_protocol::effect::EffectIntent>
    where
        O: EffectOperation,
    {
        self.begin(operation, policy).await
    }

    /// Terminalizes a task-control effect with the action's result.
    pub async fn finish_task_effect<T>(
        &mut self,
        intent: &haider_protocol::effect::EffectIntent,
        result: ToolResult<T>,
    ) -> ToolResult<T> {
        self.finish(intent, result).await
    }

    /// Spawns a long-lived background command through the hardened path.
    ///
    /// The four effect phases journal here and the effect terminalizes at
    /// the spawn boundary: `Ok` means the child is alive in its own process
    /// group. The child is deliberately NOT registered in the foreground
    /// process registry — broker close (turn end, esc) must never cancel it.
    pub async fn process_exec_background(
        &mut self,
        operation: &BackgroundExec,
        policy: &PermissionPolicy,
    ) -> ToolResult<BackgroundSpawn> {
        let prepared = PreparedProcessExec::new(
            operation.operation(),
            self.workspace_root(),
            self.duplicate_workspace_dir()?,
            ProcessBounds::default(),
        )?;
        let resolved = prepared.operation.clone();
        let intent = self
            .begin(
                &PreparedBackgroundExec {
                    prepared: &prepared,
                    name: operation.name(),
                },
                policy,
            )
            .await?;
        let workspace_root = self.workspace_root().to_path_buf();
        let workspace_receipt = self.begin_detached_workspace_receipt().await;
        let cwd_fd =
            match prepared.cwd_for_spawn(self.workspace_root(), self.duplicate_workspace_dir()?) {
                Ok(cwd_fd) => cwd_fd,
                Err(error) => return self.finish(&intent, Err(error)).await,
            };
        let mut command = shell_command(&resolved.command);
        command
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        haider_platform::configure_process_environment(&mut command);
        for name in &resolved.env_allowlist {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        #[cfg(unix)]
        set_anchored_current_dir(&mut command, cwd_fd);
        #[cfg(windows)]
        if let Err(error) = set_anchored_current_dir(&mut command, &cwd_fd) {
            return self.finish(&intent, Err(error)).await;
        }
        haider_platform::configure_process_group(&mut command);
        haider_platform::configure_background_process(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return self
                    .finish(
                        &intent,
                        Err(ToolError::io("spawn background task", &resolved.cwd, error)),
                    )
                    .await;
            }
        };
        let Some(raw_pid) = child.id() else {
            let _ = child.start_kill();
            return self
                .finish(
                    &intent,
                    Err(ToolError::Runtime {
                        message: "spawned background task did not expose a process id".into(),
                    }),
                )
                .await;
        };
        let platform_group = match haider_platform::register_process_group(raw_pid) {
            Ok(group) => group,
            Err(error) => {
                let _ = child.start_kill();
                return self
                    .finish(
                        &intent,
                        Err(ToolError::Runtime {
                            message: format!(
                                "attach background process {raw_pid} to its platform process group: {error}"
                            ),
                        }),
                    )
                    .await;
            }
        };
        let pid_raw = child.id().and_then(|raw| i32::try_from(raw).ok());
        let Some(pid_handle) = pid_raw.and_then(Pid::from_raw) else {
            let _ = haider_platform::signal_process_group(
                platform_group,
                haider_platform::ProcessSignal::Kill,
            );
            haider_platform::release_process_group(platform_group);
            return self
                .finish(
                    &intent,
                    Err(ToolError::Runtime {
                        message: "spawned background task did not expose a process id".into(),
                    }),
                )
                .await;
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
            let _ = signal_group(pid_handle, Signal::KILL);
            haider_platform::release_process_group(platform_group);
            return self
                .finish(
                    &intent,
                    Err(ToolError::Runtime {
                        message: "spawned background task output pipes are unavailable".into(),
                    }),
                )
                .await;
        };
        let spawn = BackgroundSpawn {
            call_id: resolved.call_id.clone(),
            effect: intent.effect.clone(),
            pid: pid_handle.as_raw_nonzero().get(),
            process: BackgroundChild {
                child: Some(child),
                group: platform_group,
                pid: pid_handle,
                cancel_on_drop: true,
            },
            stdout,
            stderr,
            pid_handle,
            workspace_root,
            workspace_receipt,
        };
        self.finish(&intent, Ok(spawn)).await
    }
}

/// Deterministic completion digest for one background task, using the same
/// adapter as foreground `process_exec` for secret-redacted retained bytes
/// ([`crate::reduce_tool_output`] is the shared reduction path). Rust uses
/// the smaller notice budget while
/// selecting whole diagnostics and failure details; other adapters keep the
/// shared head/tail cap after reduction. The boolean reports
/// whether the digest displays the complete retained output; only an
/// incomplete display earns a paging pointer (row-63 policy). Reapplying to
/// the same bytes always produces byte-identical output.
#[must_use]
pub fn task_completion_digest(retained: &[u8], failed: bool) -> Option<(String, bool)> {
    task_completion_digest_for_command("", retained, failed)
}

/// Completion digest using the same output route as foreground shell output.
#[must_use]
pub fn task_completion_digest_for_command(
    command: &str,
    retained: &[u8],
    failed: bool,
) -> Option<(String, bool)> {
    task_completion_digest_with_source(command, retained, failed, None)
}

/// Complete observed safe-source counts survive the live retention cap.
#[must_use]
pub fn task_completion_digest_with_source(
    command: &str,
    retained: &[u8],
    failed: bool,
    source_totals: Option<(usize, usize)>,
) -> Option<(String, bool)> {
    task_completion_digest_with_segments(command, retained, failed, source_totals)
        .map(|(view, complete)| (view.text, complete))
}

/// Completion text with structural source identities before task serialization.
#[must_use]
pub fn task_completion_digest_with_segments(
    command: &str,
    retained: &[u8],
    failed: bool,
    source_totals: Option<(usize, usize)>,
) -> Option<(crate::RenderedOutput, bool)> {
    if retained.is_empty() {
        return None;
    }
    let digest_budget = haider_protocol::task::TASK_TAIL_BYTES.saturating_sub(1024);
    if let Err(error) = std::str::from_utf8(retained) {
        let totals = source_totals.unwrap_or((
            retained.len(),
            retained.iter().filter(|&&byte| byte == b'\n').count()
                + usize::from(!retained.ends_with(b"\n")),
        ));
        if error.error_len().is_none() {
            // The retention cap split one UTF-8 character. Keep the wave's
            // lossy text and route, excluding its generated replacement from
            // every subsequent source selection.
            let text = String::from_utf8_lossy(retained);
            let reduced = crate::shell::reduce_command_output_with_source_tail(
                "process_exec",
                command,
                &text,
                failed,
                digest_budget,
                Some(totals),
                3,
            );
            return Some((
                crate::RenderedOutput {
                    text: reduced.text,
                    source: reduced.source,
                },
                false,
            ));
        }
        // Binary output keeps its normal lossy display with explicit origin
        // spans, so replacements never become retained source bytes.
        let (text, mut source) = crate::OutputSource::from_bytes(retained);
        source.bytes = totals.0;
        source.lines = totals.1;
        let capped = source.cap(
            &text,
            digest_budget,
            "background_task_digest_byte_cap",
            true,
        );
        let source = source.after_cap(text.len(), &capped);
        return Some((
            crate::RenderedOutput {
                text: capped.text,
                source,
            },
            false,
        ));
    }
    let output = String::from_utf8_lossy(retained).into_owned();
    // Select directly from the safe retained source at the final budget.
    let digest = crate::reduce_command_output_with_source(
        "process_exec",
        command,
        &output,
        failed,
        digest_budget,
        source_totals,
    );
    let complete = digest.source.retained_counts().0 == digest.source.bytes;
    Some((
        crate::RenderedOutput {
            text: digest.text,
            source: digest.source,
        },
        complete,
    ))
}

/// Bounded combined stdout+stderr for one background task: a retained head
/// (cap [`haider_protocol::task::TASK_OUTPUT_RETAIN_BYTES`]) for cursor
/// reads and the completion artifact, a rolling tail preview, and a total
/// byte counter. Output beyond the cap is dropped — never buffered — so
/// memory stays bounded while the task keeps running.
#[derive(Clone, Debug)]
pub struct TaskOutputBuffer {
    original_hasher: sha2::Sha256,
    retained: Vec<u8>,
    retain_cap: usize,
    tail: VecDeque<u8>,
    tail_cap: usize,
    total: u64,
    source_newlines: usize,
    source_ends_with_newline: bool,
    progress_stdout: TaskProgressLine,
    progress_stderr: TaskProgressLine,
    progress_stream: Option<OutputStream>,
    pending_lines: [crate::OutputRedactor; 2],
}

/// Parse complete lines before redacting: chunk boundaries and rolling-tail
/// eviction must never expose a token suffix or lose PEM redaction state.
#[derive(Clone, Debug, Default)]
struct TaskProgressLine {
    pending: Vec<u8>,
    overflow: bool,
    raw_state: crate::redact::RedactionState,
    state: crate::redact::RedactionState,
    last: Option<String>,
}

impl TaskProgressLine {
    fn append(&mut self, bytes: &[u8]) -> bool {
        let mut completed = false;
        for byte in bytes {
            if *byte == b'\n' {
                completed = true;
                if self.overflow {
                    self.last = None;
                    // A discarded line could contain a PEM opening marker or an
                    // unfinished quoted value. Stay redacted until an explicit
                    // delimiter arrives.
                    self.state.discard_oversized_line();
                    self.raw_state.discard_oversized_line();
                } else {
                    let raw = String::from_utf8_lossy(&self.pending);
                    // Normalization can hide a PEM marker inside an OSC payload.
                    // Keep raw and displayed redaction state independently, so
                    // either representation can protect following lines.
                    let raw_safe = crate::redact::redact_line_with_state(&raw, &mut self.raw_state);
                    let line: String = crate::shell::strip_ansi(&raw)
                        .chars()
                        .filter(|character| !character.is_control())
                        .collect();
                    let normalized_safe =
                        crate::redact::redact_line_with_state(&line, &mut self.state);
                    let mut safe = if raw_safe.replacements == 0 {
                        normalized_safe.text
                    } else if raw_safe.text == "[REDACTED:private_key]" {
                        raw_safe.text
                    } else {
                        // Escape removal must not expose a suffix of a token
                        // that was recognized only in the raw representation.
                        "[REDACTED:task_line]".into()
                    };
                    let mut end = safe.len().min(256);
                    while !safe.is_char_boundary(end) {
                        end -= 1;
                    }
                    safe.truncate(end);
                    self.last = Some(safe);
                }
                self.pending.clear();
                self.overflow = false;
            } else if self.pending.len() < 4096 {
                self.pending.push(*byte);
            } else {
                self.overflow = true;
            }
        }
        completed
    }
}

impl TaskOutputBuffer {
    #[must_use]
    pub fn new(retain_cap: usize, tail_cap: usize) -> Self {
        Self {
            original_hasher: sha2::Sha256::default(),
            retained: Vec::new(),
            retain_cap,
            tail: VecDeque::new(),
            tail_cap,
            total: 0,
            source_newlines: 0,
            source_ends_with_newline: false,
            progress_stdout: TaskProgressLine::default(),
            progress_stderr: TaskProgressLine::default(),
            progress_stream: None,
            pending_lines: Default::default(),
        }
    }

    /// Live reads include a redacted snapshot of unfinished lines. Keep those
    /// views separate from committed bytes so a later token suffix cannot
    /// freeze an unclassified fragment into the completion journal or CAS.
    #[must_use]
    pub fn live_snapshot(&self) -> Self {
        let mut snapshot = self.clone();
        snapshot.finish_streams();
        snapshot
    }

    pub fn append(&mut self, bytes: &[u8]) {
        self.track_progress(OutputStream::Stdout, bytes);
        self.commit(bytes);
    }

    pub fn append_stream(&mut self, stream: OutputStream, bytes: &[u8]) {
        self.track_progress(stream, bytes);
        // Classify before the retained-head or completion-tail bounds can
        // split a credential. Unfinished lines remain replaceable live views.
        let index = usize::from(stream == OutputStream::Stderr);
        let safe = self.pending_lines[index].push_bytes(bytes);
        self.commit(&safe);
    }

    pub fn finish_streams(&mut self) {
        for mut redactor in std::mem::take(&mut self.pending_lines) {
            self.commit(&redactor.finish_bytes());
        }
    }

    fn track_progress(&mut self, stream: OutputStream, bytes: &[u8]) {
        let progress = match stream {
            OutputStream::Stdout => &mut self.progress_stdout,
            OutputStream::Stderr => &mut self.progress_stderr,
        };
        if progress.append(bytes) {
            self.progress_stream = Some(stream);
        }
    }

    fn commit(&mut self, bytes: &[u8]) {
        use sha2::Digest as _;
        self.original_hasher.update(bytes);
        self.total = self.total.saturating_add(bytes.len() as u64);
        self.source_newlines = self
            .source_newlines
            .saturating_add(bytes.iter().filter(|&&byte| byte == b'\n').count());
        if !bytes.is_empty() {
            self.source_ends_with_newline = bytes.ends_with(b"\n");
        }
        let room = self.retain_cap.saturating_sub(self.retained.len());
        self.retained
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
        self.tail.extend(bytes.iter().copied());
        while self.tail.len() > self.tail_cap {
            self.tail.pop_front();
        }
    }

    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total
    }

    /// Exact source lines observed before retention, including a final partial line.
    #[must_use]
    pub fn source_lines(&self) -> usize {
        self.source_newlines + usize::from(self.total > 0 && !self.source_ends_with_newline)
    }

    /// Bytes in the current safe rendering, including unfinished lines after
    /// the same redactor used by live paging. Never expose the raw stream size
    /// to task observation after a credential has been masked.
    #[must_use]
    pub fn captured_bytes(&self) -> u64 {
        self.live_snapshot().total_bytes()
    }

    /// Last complete, redacted output line, bounded to 256 UTF-8 bytes.
    #[must_use]
    pub fn progress_line(&self) -> Option<&str> {
        match self.progress_stream? {
            OutputStream::Stdout => self.progress_stdout.last.as_deref(),
            OutputStream::Stderr => self.progress_stderr.last.as_deref(),
        }
    }

    /// Hash every captured byte, independent of retained head/tail limits.
    #[must_use]
    pub fn output_sha256(&self) -> String {
        use sha2::Digest as _;
        format!("{:x}", self.original_hasher.clone().finalize())
    }

    /// True when output beyond the retained cap was dropped.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.total > self.retained.len() as u64
    }

    #[must_use]
    pub fn retained(&self) -> &[u8] {
        &self.retained
    }

    /// Last-`tail_cap` bytes as lossy UTF-8.
    #[must_use]
    pub fn tail_lossy(&self) -> String {
        let (front, back) = self.tail.as_slices();
        let mut bytes = Vec::with_capacity(self.tail.len());
        bytes.extend_from_slice(front);
        bytes.extend_from_slice(back);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Reads up to `max` retained bytes from `cursor`, returning the chunk
    /// and the next cursor. A cursor past the retained region yields an
    /// empty chunk (the drop beyond the cap is visible via
    /// [`Self::truncated`], never silently rewound).
    #[must_use]
    pub fn read_from(&self, cursor: u64, max: usize) -> (Vec<u8>, u64) {
        let start = usize::try_from(cursor.min(self.retained.len() as u64)).unwrap_or(usize::MAX);
        let start = start.min(self.retained.len());
        let end = start.saturating_add(max).min(self.retained.len());
        (self.retained[start..end].to_vec(), end as u64)
    }
}

#[cfg(test)]
#[path = "task_output_redaction_tests.rs"]
mod output_redaction_tests;

/// Shared handle to one task's live output.
pub type SharedTaskOutput = Arc<Mutex<TaskOutputBuffer>>;

#[must_use]
pub fn shared_task_output(retain_cap: usize, tail_cap: usize) -> SharedTaskOutput {
    Arc::new(Mutex::new(TaskOutputBuffer::new(retain_cap, tail_cap)))
}

/// Locks a shared output buffer, tolerating a poisoned writer.
pub fn lock_task_output(output: &SharedTaskOutput) -> std::sync::MutexGuard<'_, TaskOutputBuffer> {
    output.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cloneable kill capability for one supervised background task. It can only
/// request the supervised TERM → grace → KILL ladder; it cannot inspect or
/// forge a result.
#[derive(Clone, Debug)]
pub struct TaskKillHandle {
    sender: watch::Sender<bool>,
}

impl TaskKillHandle {
    pub fn kill(&self) {
        self.sender.send_replace(true);
    }
}

#[must_use]
pub fn task_kill_channel() -> (TaskKillHandle, watch::Receiver<bool>) {
    let (sender, receiver) = watch::channel(false);
    (TaskKillHandle { sender }, receiver)
}

/// Terminal observation of one supervised background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundExitStatus {
    /// Leader exit code; `None` when it was ended by a signal.
    pub exit_code: Option<i32>,
    /// Terminating signal when no conventional exit code exists.
    pub signal: Option<i32>,
    /// True when the kill ladder was requested before natural exit was observed.
    pub killed: bool,
    /// Supervision fault detail (probe/signal/reap errors), if any.
    pub fault: Option<String>,
    /// Mutation observed between process spawn and terminal supervision.
    pub workspace_mutation: Option<WorkspaceMutation>,
}

/// Supervises one background child to its terminal observation: pipes tee
/// into the bounded buffer and the leader exit is observed without reaping
/// (`WNOWAIT`). A kill request sweeps the invocation's group TERM → grace →
/// KILL while the zombie pins its pgid, then reaps the leader. Natural leader
/// completion instead closes inherited output and relinquishes group authority,
/// leaving any surviving descendants unmanaged. This mirrors the foreground
/// supervisor's ownership boundary with the turn-scoped concerns (wall timeout,
/// cancel watch, output-cap kill) deliberately absent: a background task has no
/// wall clock and output beyond the cap is dropped, not fatal.
pub async fn supervise_background(
    spawn: BackgroundSpawn,
    kill: watch::Receiver<bool>,
    output: SharedTaskOutput,
    grace: Duration,
) -> BackgroundExitStatus {
    let exit_observation = Box::pin(observe_process_leader_exit(spawn.pid_handle));
    supervise_background_with_exit_observation(spawn, kill, output, grace, exit_observation).await
}

type BackgroundLeaderExitObservation = Pin<Box<dyn Future<Output = ToolResult<()>> + Send>>;

async fn supervise_background_with_exit_observation(
    spawn: BackgroundSpawn,
    mut kill: watch::Receiver<bool>,
    output: SharedTaskOutput,
    grace: Duration,
    mut exit_observation: BackgroundLeaderExitObservation,
) -> BackgroundExitStatus {
    let BackgroundSpawn {
        call_id,
        effect,
        pid: _,
        mut process,
        stdout,
        stderr,
        pid_handle: pid,
        workspace_root,
        workspace_receipt,
    } = spawn;
    let group = process.group;
    let Some(child) = process.child.as_mut() else {
        return BackgroundExitStatus {
            exit_code: None,
            signal: None,
            killed: false,
            fault: Some("background child ownership was already released".into()),
            workspace_mutation: None,
        };
    };
    let pipe_closure = OutputPipeClosure::capture(&stdout, &stderr);
    let (captured_sender, mut captured) = mpsc::channel(1);
    let (output_stop, stdout_stop) = watch::channel(false);
    let (stdout_ready_sender, stdout_ready) = tokio::sync::oneshot::channel();
    let (stderr_ready_sender, stderr_ready) = tokio::sync::oneshot::channel();
    tokio::spawn(read_output(
        stdout,
        OutputStream::Stdout,
        captured_sender.clone(),
        Some(stdout_stop),
        Some(stdout_ready_sender),
    ));
    tokio::spawn(read_output(
        stderr,
        OutputStream::Stderr,
        captured_sender.clone(),
        Some(output_stop.subscribe()),
        Some(stderr_ready_sender),
    ));
    drop(captured_sender);
    let (_stdout_ready, _stderr_ready) = tokio::join!(stdout_ready, stderr_ready);

    let stdin = Arc::new(tokio::sync::Mutex::new(None));
    let mut fatal: Option<ToolError> = None;
    let mut escalation_notes = Vec::new();
    let mut lifecycle_events = Vec::new();
    let mut killed = false;
    let mut kill_open = true;
    let mut output_open = true;
    let mut exit_status = None;
    let mut leader_exit_observed = false;
    let mut leader_is_zombie = false;
    let mut leader_reaped = false;
    let mut sweep_group = Some(group);
    #[cfg(windows)]
    let mut normal_completion_relinquished = false;
    let mut kill_deadline: Option<Pin<Box<Sleep>>> = None;
    let mut pipe_drain_deadline: Option<Pin<Box<Sleep>>> = None;
    if *kill.borrow() {
        killed = true;
        begin_group_termination(
            sweep_group,
            pid,
            false,
            grace,
            &mut kill_deadline,
            &mut fatal,
            &mut escalation_notes,
            &mut lifecycle_events,
        )
        .await;
    }

    while !leader_reaped || output_open || kill_deadline.is_some() || pipe_drain_deadline.is_some()
    {
        tokio::select! {
            biased;
            // Exit observation ends natural-completion ownership. In
            // particular, never signal the numeric group after reaping it.
            changed = kill.changed(), if kill_open && !killed && !leader_exit_observed => {
                match changed {
                    Ok(()) if *kill.borrow() => {
                        killed = true;
                        begin_group_termination(
                            sweep_group,
                            pid,
                            leader_is_zombie,
                            grace,
                            &mut kill_deadline,
                            &mut fatal,
                            &mut escalation_notes,
                            &mut lifecycle_events,
                        ).await;
                    }
                    Ok(()) => {}
                    Err(_) => kill_open = false,
                }
            }
            () = async {
                if let Some(deadline) = pipe_drain_deadline.as_mut() {
                    deadline.await;
                }
            }, if pipe_drain_deadline.is_some() => {
                pipe_drain_deadline = None;
                if pipe_closure.can_finish_drain(&captured) {
                    continue;
                }
                output_open = false;
                escalation_notes.push(
                    "output pipes remained open after the process-group sweep; \
                     a descendant may have escaped with setsid"
                        .into(),
                );
            }
            maybe_chunk = captured.recv(), if output_open => {
                match maybe_chunk {
                    Some(Captured::Chunk(stream, bytes)) => {
                        lock_task_output(&output).append_stream(stream, &bytes);
                    }
                    Some(Captured::ReadError(stream, error)) => {
                        fatal.get_or_insert_with(|| ToolError::Runtime {
                            message: format!(
                                "read {stream:?} from background task `{call_id}`: {error}"
                            ),
                        });
                    }
                    None => {
                        output_open = false;
                        pipe_drain_deadline = None;
                    }
                }
            }
            observed = &mut exit_observation, if !leader_exit_observed => {
                leader_exit_observed = true;
                leader_is_zombie = match observed {
                    Ok(()) => true,
                    Err(error) => {
                        fatal.get_or_insert(error);
                        killed = true;
                        begin_group_termination(
                            sweep_group,
                            pid,
                            false,
                            grace,
                            &mut kill_deadline,
                            &mut fatal,
                            &mut escalation_notes,
                            &mut lifecycle_events,
                        ).await;
                        false
                    }
                };
                if kill_deadline.is_none() {
                    sweep_group = None;
                    process.cancel_on_drop = false;
                    reap_process_leader(
                        child,
                        &stdin,
                        &call_id,
                        &mut exit_status,
                        &mut fatal,
                        &mut lifecycle_events,
                    )
                    .await;
                    leader_reaped = true;
                    if killed && output_open {
                        pipe_drain_deadline = Some(Box::pin(sleep(grace)));
                    } else if !killed {
                        // Preserve bytes whose pipe readiness raced the leader
                        // exit observation, without waiting for descendants or
                        // arming the teardown grace timer.
                        tokio::task::yield_now().await;
                        match haider_platform::detach_process_group(group) {
                            Ok(()) => {
                                #[cfg(windows)]
                                {
                                    normal_completion_relinquished = true;
                                }
                                output_stop.send_replace(true);
                            }
                            Err(error) => {
                                fatal.get_or_insert_with(|| ToolError::Runtime {
                                    message: format!(
                                        "detach normally completed background process group {}: {error}",
                                        pid.as_raw_nonzero()
                                    ),
                                });
                                // A completed task does not become teardown
                                // because the OS refused ownership detachment.
                                // Abandon the exact fail-closed Job authority;
                                // closing it here would itself kill descendants.
                                haider_platform::abandon_process_group(group);
                                #[cfg(windows)]
                                {
                                    normal_completion_relinquished = true;
                                }
                                output_stop.send_replace(true);
                            }
                        }
                    }
                }
            }
            () = async {
                if let Some(deadline) = kill_deadline.as_mut() {
                    deadline.await;
                }
            }, if kill_deadline.is_some() => {
                match platform_group_exists(group, pid) {
                    Ok(false) => {
                        kill_deadline = None;
                    }
                    Ok(true) => {
                        if let Err(error) =
                            kill_group_for_sweep(group, pid, leader_is_zombie).await
                        {
                            escalation_notes.push(format!(
                                "SIGKILL escalation failed for background task group {}: {error}",
                                pid.as_raw_nonzero()
                            ));
                            fatal.get_or_insert(error);
                            break;
                        }
                        kill_deadline = None;
                    }
                    Err(error) => {
                        escalation_notes.push(format!(
                            "process-group probe failed during background SIGKILL \
                             escalation: {error}"
                        ));
                        fatal.get_or_insert(error);
                        break;
                    }
                }
                if kill_deadline.is_none() && leader_exit_observed && !leader_reaped {
                    sweep_group = None;
                    process.cancel_on_drop = false;
                    reap_process_leader(
                        child,
                        &stdin,
                        &call_id,
                        &mut exit_status,
                        &mut fatal,
                        &mut lifecycle_events,
                    )
                    .await;
                    leader_reaped = true;
                    if output_open {
                        pipe_drain_deadline = Some(Box::pin(sleep(grace)));
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    {
        // Even a query/signal failure must close the exact Job authority.
        // KILL_ON_JOB_CLOSE is the final fail-safe and prevents an error path
        // from returning while descendants remain alive behind a retained
        // registry handle.
        if !normal_completion_relinquished {
            process.cancel_on_drop = false;
            haider_platform::release_process_group(group);
        }
        if !leader_reaped {
            match tokio::time::timeout(grace, child.wait()).await {
                Ok(Ok(status)) => {
                    exit_status = Some(status);
                }
                Ok(Err(error)) => {
                    fatal.get_or_insert_with(|| ToolError::Runtime {
                        message: format!("reap failed background task `{call_id}`: {error}"),
                    });
                }
                Err(_) => {
                    fatal.get_or_insert_with(|| ToolError::Runtime {
                        message: format!(
                            "background task `{call_id}` did not reap after closing its Job"
                        ),
                    });
                }
            }
        }
    }

    lock_task_output(&output).finish_streams();
    if exit_status.is_none() && !killed {
        fatal.get_or_insert_with(|| ToolError::Runtime {
            message: format!("background task `{call_id}` ended without an exit status"),
        });
    }
    let mut fault_parts: Vec<String> = escalation_notes;
    if let Some(error) = &fatal {
        fault_parts.push(error.to_string());
    }
    let workspace_mutation =
        workspace_receipt
            .finish_for_root(workspace_root)
            .await
            .map(|mutation_digest| WorkspaceMutation {
                effect_id: effect,
                mutation_digest,
                workspace_revision: None,
                subject_digest: None,
                redacted_content: false,
            });
    BackgroundExitStatus {
        exit_code: exit_status
            .as_ref()
            .and_then(std::process::ExitStatus::code),
        signal: exit_status.as_ref().and_then(haider_platform::exit_signal),
        killed,
        fault: (!fault_parts.is_empty()).then(|| fault_parts.join("; ")),
        workspace_mutation,
    }
}

#[cfg(all(test, unix))]
mod supervisor_tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::broker::JournalSink;
    use async_trait::async_trait;
    use haider_protocol::EventPayload;
    use haider_protocol::effect::EffectClass;
    use haider_protocol::ids::SessionId;

    #[derive(Debug, Default)]
    struct NoopJournal;

    #[async_trait]
    impl JournalSink for NoopJournal {
        async fn append(&mut self, _payload: EventPayload) -> ToolResult<()> {
            Ok(())
        }
    }

    /// Queue the kill after its arm was polled Pending and real exit was
    /// observed. The next drain poll is after reap; the descendant must still
    /// answer a fresh FIFO request after supervision returns.
    #[tokio::test]
    async fn late_kill_during_natural_output_drain_leaves_descendant_alive() {
        let mut fixture = crate::process::NaturalExitFixture::new();
        let mut broker = EffectBroker::new_at(
            Box::new(NoopJournal),
            fixture.workspace(),
            SessionId::new("background-late-kill-session"),
            1,
            1_700_000_000_000,
        )
        .expect("create broker");
        let mut policy = PermissionPolicy::default();
        policy.allow(EffectClass::ProcessExec);
        let operation = BackgroundExec::new(
            ProcessExec::new("background-late-kill", fixture.command()),
            "background-late-kill",
        )
        .expect("valid background operation");
        let spawn = broker
            .process_exec_background(&operation, &policy)
            .await
            .expect("spawn background fixture");
        let pid = spawn.pid_handle;
        let (kill, kill_signal) = task_kill_channel();
        let exit_observation: BackgroundLeaderExitObservation = Box::pin(async move {
            observe_process_leader_exit(pid).await?;
            kill.kill();
            Ok(())
        });
        let output = shared_task_output(1024, 64);
        let status = tokio::time::timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            supervise_background_with_exit_observation(
                spawn,
                kill_signal,
                Arc::clone(&output),
                Duration::from_millis(10),
                exit_observation,
            ),
        )
        .await
        .expect("natural background completion stays bounded");
        assert_eq!(status.exit_code, Some(0));
        assert!(
            !status.killed,
            "late kill must not relabel natural completion: {status:?}"
        );
        assert!(
            status.fault.is_none(),
            "late kill must not start a sweep: {status:?}"
        );
        assert_eq!(lock_task_output(&output).retained(), b"leader");
        fixture.assert_alive().await;
        fixture.finish().await;
        broker.close().await.expect("broker closes");
    }

    /// A background exit-observer error while the leader is live is a
    /// supervision failure, not a natural-completion detach boundary.
    #[tokio::test]
    async fn exit_observer_failure_sweeps_the_background_process_group() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let descendant_started = workspace.path().join("background-observer-started.log");
        let descendant_survived = workspace.path().join("background-observer-survived.log");
        let mut broker = EffectBroker::new_at(
            Box::new(NoopJournal),
            workspace.path(),
            SessionId::new("background-observer-failure-session"),
            1,
            1_700_000_000_000,
        )
        .expect("create broker");
        let mut policy = PermissionPolicy::default();
        policy.allow(EffectClass::ProcessExec);
        let operation = BackgroundExec::new(
            ProcessExec::new(
                "background-observer-failure",
                concat!(
                    "trap '' TERM; ",
                    "/usr/bin/perl -e '$SIG{TERM}=q(IGNORE); ",
                    "open $started, q(>), q(background-observer-started.log); ",
                    "print $started q(started); close $started; ",
                    "alarm 600; while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(background-observer-survived.log); ",
                    "print $survived q(survived); close $survived; sleep 30' & ",
                    "while :; do :; done",
                ),
            ),
            "background-observer-failure",
        )
        .expect("valid background operation");
        let spawn = broker
            .process_exec_background(&operation, &policy)
            .await
            .expect("spawn background process");
        let pid = spawn.pid;
        let mut fixture_group = crate::process::FixtureProcessGroup::new(spawn.process.group);
        let (_kill, kill_signal) = task_kill_channel();
        let observer_started = descendant_started.clone();
        let exit_observation: BackgroundLeaderExitObservation = Box::pin(async move {
            let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
            while std::time::Instant::now() < deadline {
                if observer_started.exists() {
                    return Err(ToolError::Runtime {
                        message: "injected background exit-observer failure".into(),
                    });
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(ToolError::Runtime {
                message: "background descendant did not start before observer injection".into(),
            })
        });

        let status = tokio::time::timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            supervise_background_with_exit_observation(
                spawn,
                kill_signal,
                shared_task_output(1024, 64),
                Duration::from_millis(100),
                exit_observation,
            ),
        )
        .await
        .expect("observer-failure supervision remains bounded");

        assert!(
            status.killed,
            "observer fault did not enter teardown: {status:?}"
        );
        assert!(
            status
                .fault
                .as_deref()
                .is_some_and(|fault| fault.contains("background exit-observer failure")),
            "observer failure was not preserved: {status:?}"
        );
        assert!(descendant_started.exists(), "owned descendant starts");
        fixture_group.assert_swept(pid).await;
        std::fs::write(workspace.path().join("release-descendant"), b"released")
            .expect("release descendant after teardown");
        assert!(
            !descendant_survived.exists(),
            "background observer failure detached instead of sweeping the group"
        );
        broker.close().await.expect("broker closes");
    }
}

/// Liveness verdict for one orphan-candidate process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidLiveness {
    Alive,
    Dead,
}

/// Observation-only liveness verdict for crash-window evidence. Unlike the
/// orphan reaper's fail-safe verdict, probe errors remain explicitly unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidencePidLiveness {
    Alive,
    Dead,
    Unknown,
}

/// Outcome of one orphan process-group reap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrphanReap {
    AlreadyDead,
    Killed,
    Failed { message: String },
}

/// Real pgid liveness probe (`killpg(pgid, 0)`); tests inject fakes.
#[must_use]
pub fn probe_group_liveness(pid_raw: i32) -> PidLiveness {
    match Pid::from_raw(pid_raw) {
        Some(pid) => match process_group_exists(pid) {
            Ok(true) => PidLiveness::Alive,
            // A probe failure is treated as alive: reaping then fails loudly
            // instead of silently forgetting a possibly-live group.
            Ok(false) => PidLiveness::Dead,
            Err(_) => PidLiveness::Alive,
        },
        None => PidLiveness::Dead,
    }
}

/// Checks process-group existence without signaling or otherwise mutating it.
#[must_use]
pub fn probe_group_liveness_evidence(pid_raw: i32) -> EvidencePidLiveness {
    let Some(pid) = Pid::from_raw(pid_raw) else {
        return EvidencePidLiveness::Unknown;
    };
    match process_group_exists(pid) {
        Ok(true) => EvidencePidLiveness::Alive,
        Ok(false) => EvidencePidLiveness::Dead,
        Err(_) => EvidencePidLiveness::Unknown,
    }
}

/// Reaps one stale background process group after a daemon restart: probe
/// liveness through the injected seam, then TERM → grace → KILL the pgid.
/// The orphan was reparented when the previous daemon died, so `ESRCH` at
/// any rung means the group is gone. A permission denial is not proof of
/// cleanup: only a caller-owned unreaped zombie with no remaining group members
/// can be confirmed as swept. Non-child orphan groups retain signal failures.
pub async fn reap_orphan_group<P>(pid_raw: i32, grace: Duration, probe: P) -> OrphanReap
where
    P: Fn(i32) -> PidLiveness,
{
    if probe(pid_raw) == PidLiveness::Dead {
        return OrphanReap::AlreadyDead;
    }
    let Some(pid) = Pid::from_raw(pid_raw) else {
        return OrphanReap::Failed {
            message: format!("orphan pid {pid_raw} is not representable"),
        };
    };
    match signal_group_for_sweep(pid, Signal::TERM, false).await {
        Ok(true) => {}
        Ok(false) => return OrphanReap::AlreadyDead,
        Err(error) => {
            return OrphanReap::Failed {
                message: format!("orphan TERM failed: {error}"),
            };
        }
    }
    sleep(grace).await;
    match process_group_exists(pid) {
        Ok(false) => OrphanReap::Killed,
        Ok(true) => match signal_group_for_sweep(pid, Signal::KILL, false).await {
            Ok(_) => OrphanReap::Killed,
            Err(error) => OrphanReap::Failed {
                message: format!("orphan KILL failed: {error}"),
            },
        },
        Err(error) => OrphanReap::Failed {
            message: format!("orphan probe failed after TERM: {error}"),
        },
    }
}

/// Task tool manifests (registered by the daemon's single tool registry).
#[must_use]
pub fn task_output_manifest() -> haider_protocol::tool::ToolManifest {
    haider_protocol::tool::ToolManifest {
        name: "task_output".into(),
        description: "Read a foreground capture handle or bounded output from a background task started with \
                      process_exec background=true or automatic foreground handoff. Without a cursor it returns the \
                      rolling tail preview; with a cursor it pages the retained output. Optional wait_ms waits \
                      for completion or an observation deadline; it never stops the task."
            .into(),
        effects: vec![],
        dispatch: haider_protocol::tool::DispatchMode::Await,
        input_schema: json!({
            "type": "object",
            "properties": {
                "wait_ms": { "type":"integer", "minimum":0, "maximum":86400000,
                    "description":"Optional completion observation wait; expiry returns the live task without killing it" },
                "task_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Task id, or a capture alias/handle from a process_exec result (cap:<call_id> or capture:<effect>)"
                },
                "cursor": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional byte offset into the retained output"
                }
            },
            "required": ["task_id"],
            "additionalProperties": false,
        }),
    }
}

#[must_use]
pub fn task_kill_manifest() -> haider_protocol::tool::ToolManifest {
    haider_protocol::tool::ToolManifest {
        name: "task_kill".into(),
        description: "Terminate a background task's whole process group \
                      (TERM, then KILL after a grace period)."
            .into(),
        effects: vec![haider_protocol::effect::EffectClass::ProcessExec],
        dispatch: haider_protocol::tool::DispatchMode::Await,
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Task id returned by the background process_exec call"
                }
            },
            "required": ["task_id"],
            "additionalProperties": false,
        }),
    }
}

#[cfg(test)]
mod toolshape_tests {
    use super::TaskOutputBuffer;

    #[test]
    fn toolshape_task_buffer_hashes_original_bytes_after_retention_cap() {
        let original = b"head\0\xffbodytail";
        let mut buffer = TaskOutputBuffer::new(4, 4);
        for chunk in original.chunks(3) {
            buffer.append(chunk);
        }
        assert_eq!(buffer.retained(), b"head");
        assert_eq!(buffer.tail_lossy(), "tail");
        assert_eq!(buffer.total_bytes(), original.len() as u64);
        assert!(buffer.truncated());
        assert_eq!(
            buffer.output_sha256(),
            "61a81f962a05782adddcf8c6b1f933791f78b95e577576cee9bf7f05e7e78d73"
        );
        let mut dropped = TaskOutputBuffer::new(0, 0);
        dropped.append(original);
        assert!(dropped.retained().is_empty());
        assert_eq!(dropped.output_sha256(), buffer.output_sha256());
        assert_eq!(
            TaskOutputBuffer::new(0, 0).output_sha256(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}

#[cfg(test)]
#[path = "task_activity_tests.rs"]
mod task_activity_tests;
