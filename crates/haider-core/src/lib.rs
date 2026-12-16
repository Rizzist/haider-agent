//! Session runtime for the Haider harness.
//!
//! [`actor::HarnessActor`] drives one session's turns: provider stream events
//! become committed protocol envelopes. This crate also owns the runtime side
//! of the W1 store seam: [`StoreHandle`] mirrors haider-store's `EventStore`
//! surface, with [`SqliteStoreHandle`] adapting the synchronous durable store
//! without blocking a Tokio runtime worker.
//!
//! Seam contract (`StoreHandle`, kept in lockstep with B1):
//! - `append` assigns `seq` and `committed_at_ms` in place; `seq` is
//!   contiguous per session starting at 1, and one batch never spans sessions.
//! - The runtime may publish an envelope only after `append` has returned
//!   success — durable-before-visible.
//! - `event_id` uniqueness is minted by the runtime (see
//!   `HarnessActor::next_event_id`), not the store.
//! - [`SqliteStoreHandle`] also adapts the durable profile CAS to
//!   `haider_tools::CasSink`; bounded tool-result overflow therefore uses the
//!   same verified content-addressed store without coupling tools back to core.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "Test-only builds exercise raw account persistence for synthetic fixtures and fault injection."
    )
)]

mod actor;
mod continuation_fingerprint;
mod fake_store;
mod prompt_history;
mod recovery;
mod sqlite_store;
mod turn_workspace;

pub use actor::REFUSAL_PAGE;
pub use actor::{
    COMPACTION_MIN_FREED_PERCENT, CacheDiagnosticKey, CancelToken, ChildWaitCheckpoint,
    ContextCompactionError, ContextCompactionOutcome, ContextCompactionRequest, ContextCompactor,
    DeferredTicket, DeferredToolCheckpoint, DeferredToolResult, EventIdGenerator,
    FinalizationGuard, FinalizationGuardDecision, HarnessActor, HarnessConfig, HarnessHandle,
    PartialStreamCheckpoint, PlannedContextCompaction, PreparedToolCatalog, PreviousCacheRequest,
    PromotedSteerReservation, ProviderAttemptDecision, ProviderAttemptResolver,
    ProviderBudgetGuard, ProviderBudgetGuardError, ProviderBudgetPermit, ProviderDeadlineGuard,
    ProviderDerivedRequestState, ProviderPairSwitch, ProviderPairSwitchCause,
    ProviderPairSwitchCommitter, ProviderPairSwitchTarget, ProviderRebindResolver,
    ProviderRebindTarget, ProviderRouteCommitter, ROUTE_REPLAY_ATTEMPT_EXTENSION_KIND,
    ROUTE_REPLAY_EVENT_EXTENSION_KIND, RealRetrySleeper, RequestInputCheckpoint,
    ResolvedProviderAttempt, RetrySleeper, RouteWaitCheckpoint, RouteWaitCompletedToolCheckpoint,
    RouteWaitTextCheckpoint, RouteWaitToolCheckpoint, STREAM_DELTA_COALESCE_WINDOW,
    SharedToolPacks, SubmitCheckpointTurn, SubmitChildWaitTurn, SubmitCommittedTurn,
    SubmitPartialStreamTurn, SubmitRouteWaitTurn, SubmitTurn, ToolCapabilityProfile,
    ToolCatalogProjection, ToolCatalogSnapshot, ToolDispatchResult, ToolDispatcher, TurnHandle,
    TurnOutcome, UsageLimitMeter, UsageMeterAccount, VISION_IMAGE_ESTIMATE_TOKENS,
    append_peer_message_to_provider_tail, build_cache_request_diagnostic, build_context_accounting,
    classify_cache_request, compaction_guard_tripped, context_soft_threshold_tokens,
    context_tier_threshold_tokens, envelopes_contain_terminal,
    estimate_provider_request_bytes_div_four, estimate_provider_request_input_tokens,
    peer_message_for_provider, presentation_for_haider_error, provider_error_to_haider,
    register_turn_trace, registered_turn_trace, retry_backoff_ms, retry_jittered_backoff_ms,
    sanitized_failure_message, tool_arguments_display_json, turn_trace_for_envelopes,
    turn_trace_ordinal, unregister_turn_trace_for_envelopes,
};
pub use fake_store::MemoryStore;
pub use haider_protocol::interaction::{
    InteractionGate, InteractionResolution, InteractionResolutionPolicy,
};
pub use haider_provider::{TurnTraceContext, turn_trace_enabled};
pub use haider_store::{
    ACCOUNT_REMOVE_METHOD, ACCOUNT_SET_ACTIVE_METHOD, ACCOUNT_SET_DEFAULT_MODEL_METHOD,
    AbandonedGraph, AcceptedRunRetry, AcceptedShellExec, AcceptedTurn, AccountAddClaim,
    AccountAddReceiptResponse, AccountAddReceiptRow, AccountRemoveReceiptRow, AttachedChildGraph,
    BranchCreateCommand, BranchCreateOutcome, CachedModels, CancelledTurn, CheckpointCommitCommand,
    CheckpointCommitOutcome, ChildGraphAttachCommand, ChildGraphAttachOutcome,
    ChildTemplateCacheEntry, ChildTemplateObservation, ChildTemplateObservationCommand,
    ComputerEvidenceCommand, ComputerEvidenceOutcome, ContextCompactionClaim,
    ContextCompactionReceiptResponse, CreatedBranch, CreatedSession, CreatedSessionFork,
    DelegationCreateOutcome, DelegationDescendant, DelegationDescendants, DelegationRecord,
    DelegationState, GraphAbandonCommand, GraphAbandonOutcome, GraphEvidenceCommand,
    GraphEvidenceOutcome, GraphFinalizationCommand, GraphFinalizationOutcome, GraphInspectResult,
    GraphPinCommand, GraphPinOutcome, GraphRunSetOpenCommand, GraphRunSetOpenOutcome,
    GraphSwitchCommand, GraphSwitchOutcome, HookTrustChange, HookTrustCommand, LoginClaim,
    LoginReceiptFailure, LoginReceiptResponse, LoginReceiptRow, LoomAgentTypeRegistration,
    LoomArchiveResult, LoomRegistryMutation, LoomRegistryWatchPage, ManagementClaim,
    ManagementReceiptRow, MenuResolutionCommand, MenuResolutionOutcome, MonitorControlClaim,
    OpenedGraphRunSet, OpenedTodoGraph, PROVIDER_CONFIGURE_METHOD, PROVIDER_REMOVE_METHOD,
    PROVIDER_SET_TRUST_METHOD, PinnedGraph, ProcessSignalCommand, ProcessSignalOutcome,
    QueueConsumeCommand, QueueConsumeOutcome, QueuePromoteCommand, QueuePromoteOutcome,
    QueueRemoveCommand, QueueRemoveOutcome, QueueSnapshot, RecordedGraphEvidence,
    RecordedProcessSignal, ReducerPage, ReducerPageCursor, RenamedSession, RunRetryCommand,
    RunRetryOutcome, SUBAGENT_LIVE_LIMIT, SeenSession, SelectedAgentType, SelectedEffort,
    SelectedFast, SelectedModel, SelectedWorkspace, SessionCreateCommand, SessionCreateOutcome,
    SessionForkCommand, SessionForkOutcome, SessionLaunchOriginCommand, SessionLaunchOriginOutcome,
    SessionMetaforkCommit, SessionProjectionCheckpoint, SessionPromptForkCommand,
    SessionRenameCommand, SessionRenameOutcome, SessionSeenCommand, SessionSeenOutcome,
    SessionSelectAgentTypeCommand, SessionSelectAgentTypeOutcome, SessionSelectEffortCommand,
    SessionSelectEffortOutcome, SessionSelectFastCommand, SessionSelectFastOutcome,
    SessionSelectModelCommand, SessionSelectModelOutcome, SessionWorkspaceSetCommand,
    SessionWorkspaceSetOutcome, ShellExecAcceptCommand, ShellExecAcceptOutcome, StopOperationClaim,
    SubagentStopClaim, SwitchedGraph, TurnAcceptCommand, TurnAcceptOutcome,
    TurnAdmissionDisposition, TurnCancelCommand, TurnCancelOutcome, TurnCancellationStatus,
    TurnRetractCommand, TurnRetractOutcome, TypedAgentInstallCancelResult, TypedAgentInstallCas,
    TypedAgentInstallItemCas, TypedAgentInstallRetryResult, TypedAgentInstallSnapshot,
    TypedAgentInstallWatchPage, TypedAgentInstallWatchResult,
};
pub use prompt_history::{
    ArtifactReader, CompiledPromptProjection, PromptCompactionPlanRequest, PromptHistoryCache,
    PromptHistoryCompiler, PromptHistoryRetentionStats, USER_COMMAND_OUTPUT_PREVIEW_BYTES,
    UserCommandOutput, UserCommandOutputProjection, task_event_notice,
};
pub use recovery::{RecoveryReport, effect_recovery_evidence, reconcile_dispatched_effects};
pub use sqlite_store::{
    AppendGroupBatch, CommitGroupBatch, CommitGroupOutcome, ProfileStoreFault, SqliteStoreHandle,
};

#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod api;
pub use api::*;
