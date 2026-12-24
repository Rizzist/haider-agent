//! Permissioned tool execution for the Haider Code harness.
//!
//! [`EffectBroker`] is the only route from a normalized operation to dispatch:
//! it binds approvals to canonical argument digests and journals the protocol's
//! four effect phases. Filesystem write attribution is retained in
//! [`ChangeLedger`] for the later verification gate.

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod broker;
mod checkpoint;
#[cfg(test)]
#[path = "checkpoint_tests.rs"]
mod checkpoint_tests;
mod computer;
pub mod credential_context;
pub mod edit_spans;
mod error;
mod file_preview;
mod file_review;
mod filesystem;
mod filesystem_aliases;
mod filesystem_edit_diagnostic;
mod graph_evidence;
mod ledger;
mod list_models;
mod message_subagent;
mod mobile;
mod monitor;
mod output_redactor;
mod output_source;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod output_source_test_support;
mod output_text;
pub use output_source::{
    OutputRepetition, OutputSegment, OutputSource, OutputSourceSpan, RenderedOutput,
};
mod plan;
pub mod presence;
mod process;
#[cfg(all(test, unix))]
#[path = "process_receipt_tests.rs"]
mod process_receipt_tests;
pub use output_redactor::{
    OutputRedactor, redact_process_output, redact_process_output_with_redaction,
};
mod redact;
mod repo;
mod request_input;
mod rust_compact;
mod rust_diagnostic_group;
mod rust_diagnostic_numbers;
mod rust_output;
mod session_transcript;
mod shell;
mod spawn_subagent;
mod task_outcome;
mod tasks;
mod test_summary;
mod todo_write;
mod usage_reset;
mod webfetch;
mod workflow_author;
mod workspace_receipt;

/// Default byte ceiling for a complete tool result to remain inline. A result
/// that crosses this boundary is frozen in CAS and represented by a bounded
/// preview plus its artifact reference.
pub const TOOL_RESULT_INLINE_MAX_BYTES: usize = 8 * 1024;

/// Provider-bound inline budget for a readable web fetch. Larger fetches keep
/// their complete reduced result in the session capture store and project a
/// symmetric head/tail view to the model.
pub const WEB_FETCH_MODEL_PREVIEW_MAX_BYTES: usize = 16 * 1024;

/// A 1 MiB orchestration capture fits in 16 reads: provider requests are
/// unbounded by default, and this stays within half of the explicit opt-in
/// 32-request soft tranche (a quarter of its 64-request hard cap).
/// Share this allowance across file pages, shell previews and capture pages.
pub const ORCHESTRATION_PREVIEW_MAX_BYTES: usize = 1024 * 1024 / 16;
pub const FILE_PREVIEW_MAX_LINES: usize = 2_000;

pub use broker::{
    ALLOW_SCREEN_CONTROL_SESSION_GRANT, ALLOW_SCREEN_SESSION_GRANT, AlwaysAllowRule, EffectBroker,
    EffectBrokerCloseError, EffectBrokerCloseReport, EffectOperation, FileReviewEdit,
    FileReviewRecipe, JournalSink, PermissionPolicy, PolicyDecision, RefusalPage, RefusalPages,
    SessionGrant, SessionGrantScope,
};
#[cfg(unix)]
pub use checkpoint::restore_checkpoint_plan_anchored;
pub use checkpoint::{
    CheckpointCapture, CheckpointCapturePath, CheckpointRestoreError, CheckpointRestorePlan,
    CheckpointRestoreTarget, FreezeCheckpointInput, capture_paths_redacted, freeze_checkpoint,
    restore_checkpoint_plan, verify_checkpoint_restore_plan,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use computer::ExcludeRegionScreenshotRedaction;
pub use computer::{
    ComputerBackend, ComputerCancelToken, ComputerError, ComputerInspection,
    ComputerInspectionBounds, ComputerOperation, ComputerOutput, ComputerPermissionPoll,
    ComputerResult, ComputerScreenshotCrop, ComputerScreenshotRegion,
    PassthroughScreenshotRedaction, ScreenshotRedactionPolicy, ScreenshotRedactionRegion,
    UnavailableComputerBackend, bound_computer_screenshot_png, computer_manifest,
    configured_screenshot_redaction_policy, crop_screenshot_png, open_system_permission_settings,
    platform_computer_backend, presence_action_point,
};
pub use error::{FsEditAnchorMismatch, ToolError, ToolResult};
pub use filesystem::apply_fs_edit_text;
pub use filesystem::{
    CasSink, FsCaseMode, FsEdit, FsEditChange, FsFileGlob, FsGlob, FsPath, FsPathOperation, FsRead,
    FsSearch, FsSearchContext, FsSearchMode, FsWrite, GLOB_ENTRY_LIMIT, GLOB_MAX_FILES_SCANNED,
    GLOB_PATTERN_MAX_BYTES, ResultBounds, SEARCH_BINARY_SNIFF_BYTES, SEARCH_MAX_ENUMERATED_FILES,
    SEARCH_MAX_FILES, SEARCH_MAX_LINE_BYTES, SEARCH_MAX_RESULT_BYTES, SEARCH_MAX_SCANNED_BYTES,
    SEARCH_PATTERN_MAX_BYTES, SEARCH_PREVIEW_MATCHES, SEARCH_REGEX_DFA_SIZE_LIMIT,
    SEARCH_REGEX_NEST_LIMIT, SEARCH_REGEX_PATTERN_MAX_BYTES, SEARCH_REGEX_SIZE_LIMIT,
    SEARCH_RESULT_ACCOUNTING_OVERHEAD, SEARCH_SIMPLE_PATTERN_MAX_BYTES,
    SEARCH_STRUCTURED_LINE_BYTES, SEARCH_WALL_TIME_BUDGET, TurnAttribution, fs_edit_manifest,
    fs_glob_manifest, fs_path_manifest, fs_read_manifest, fs_search_manifest, fs_write_manifest,
};
pub use filesystem_aliases::{edit_manifest, write_manifest};
pub use graph_evidence::{GraphEvidence, graph_evidence_manifest};
pub use haider_protocol::computer::{ComputerAction, ScreenPoint, ScrollDirection};
pub use haider_protocol::context::{
    ElidedText, elide_text_head_tail, mark_text_elision, mark_text_elision_with_items,
    provider_request_text_projection_bytes,
};
pub use haider_protocol::mobile::{
    A11yNode, AppEntry, MobileAction, MobileKey, MobileOutput, MobilePermission, Point, Point4,
    SmsMessage,
};
pub use ledger::{ChangeLedger, ChangeLedgerSink, FsWriteRecord, TurnChanges};
pub use session_transcript::{parse_session_transcript, session_transcript_manifest};

pub use list_models::{
    LIST_MODELS_FILTER_MAX_BYTES, LIST_MODELS_ROW_CAP, ListModels, list_models_manifest,
};
pub use message_subagent::{MessageSubagent, message_subagent_manifest};
pub use mobile::{
    FakeMobileBackend, MobileBackend, MobileCancelToken, MobileError, MobileOperation,
    MobileResult, UnavailableMobileBackend, mobile_manifest, platform_mobile_backend,
};
pub use monitor::{
    CompletionControl, MAX_MONITOR_FILTER_CHARS, MAX_MONITOR_FOLLOW_UP_CHARS, MAX_MONITOR_ID_CHARS,
    MonitorAction, MonitorApproval, MonitorCliPreset, MonitorCommandApproval, MonitorFilter,
    MonitorFilterField, MonitorFilterOperator, MonitorLifetime, MonitorOccurrence,
    MonitorPollUntil, MonitorProcessRestart, MonitorRequest, MonitorSource, MonitorSourceKind,
    cli_preset_argv, monitor_manifest,
};
pub use plan::{
    PLAN_BODY_MAX_BYTES, PLAN_DECISION_ACCEPT, PLAN_ORIGIN, PLAN_TITLE_MAX_BYTES, Plan, PlanResult,
};
pub use process::{
    CommandOutputSink, NoopCommandOutputSink, PROCESS_ADAPTER_INPUT_BYTES,
    PROCESS_MAX_OUTPUT_BYTES, PROCESS_OUTPUT_CHUNK_BYTES, PreparedMonitorProcess, ProcessBounds,
    ProcessCancelHandle, ProcessControl, ProcessControlAction, ProcessControlResult, ProcessExec,
    ProcessExecution, ProcessLifecycleEvent, ProcessLimit, ProcessOutputChunk, ProcessResult,
    ProcessSignal, android_shell_available, capture_paging_hint, monitor_process_command,
    task_paging_hint,
};
pub use redact::{
    content_redaction_affected, frames, has_basic_credential_shape, is_english_word,
    is_public_versioned_path, is_redaction_marker, legacy_marker_column, redact_known_credentials,
    redact_lockdown_read, redact_lockdown_text, redact_output_text, redact_provider_diagnostic,
    redact_unstable_identifier, workspace_receipt_path_sensitive,
};
pub use request_input::{RequestInput, RequestInputAnswer, RequestInputKind, RequestInputOption};
pub use shell::{
    BuiltinResult, ComposerSubmission, EnvViewEntry, OutputAdapter, PROCESS_INLINE_RETENTION_BYTES,
    REDACTED_ENV_VALUE, REDUCED_TOOL_OUTPUT_MAX_BYTES, ReducedToolOutput, ShellSession,
    UserProcessExec, estimated_text_tokens, estimated_tokens,
    mark_text_elision_with_provider_budget, reduce_command_output,
    reduce_command_output_with_source, reduce_tool_output, reduce_tool_output_with_budget,
};
pub use spawn_subagent::{SpawnSubagent, spawn_subagent_manifest};
pub use task_outcome::{TASK_OUTCOME_REASON_MAX_BYTES, parse_task_outcome, task_outcome_manifest};
pub use tasks::{
    BACKGROUND_KILL_GRACE, BackgroundExec, BackgroundExitStatus, BackgroundSpawn,
    EvidencePidLiveness, MAX_TASK_NAME_CHARS, OrphanReap, PidLiveness, SharedTaskOutput,
    TaskKillHandle, TaskOutputBuffer, default_task_name, lock_task_output, probe_group_liveness,
    probe_group_liveness_evidence, reap_orphan_group, shared_task_output, supervise_background,
    task_completion_digest, task_completion_digest_for_command,
    task_completion_digest_with_segments, task_completion_digest_with_source, task_kill_channel,
    task_kill_manifest, task_output_manifest,
};
pub use test_summary::{
    TEST_RUN_FAILURE_DETAIL_MAX_BYTES, TEST_RUN_MAX_LISTED_FAILURES, TEST_RUN_MAX_OUTPUT_BYTES,
    TEST_RUN_UNKNOWN_TAIL_MAX_BYTES, TEST_RUN_WALL_TIMEOUT_SECS, TestCounts, TestFailure,
    TestOutputFormat, TestRunRenderContext, TestRunSummary, render_test_run_output,
    render_test_run_output_with_budget, render_test_run_output_with_segments,
    summarize_test_output, test_run_process_bounds,
};
pub use todo_write::{MAX_TODO_ITEMS, MAX_TODO_TEXT_CHARS, TodoWrite, todo_write_manifest};
pub use usage_reset::{UsageResetApply, usage_reset_apply_manifest};
pub use webfetch::{
    WEB_FETCH_TOOL_OUTPUT_CAP_BYTES, WebFetch, web_fetch_manifest, web_search_manifest,
};
pub use workflow_author::{WorkflowAuthor, workflow_author_manifest};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use workspace_receipt::TEST_RECEIPT_WALL_TIME;
pub use workspace_receipt::{
    WorkspaceReceiptCoverage, WorkspaceReceiptStrategy, WorkspaceReceiptUnknownReason,
    WorkspaceStateReceipt, workspace_state_digest, workspace_state_receipt,
};

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-tools";
