//! Durable event journal and content-addressed artifact storage.
//!
//! [`EventStore`] is the durability boundary: an envelope is committed only
//! after [`EventStore::append`] returns successfully. Callers must publish
//! committed envelopes after that boundary. [`Cas`] provides the corresponding
//! durability boundary for opaque artifact bytes.
//!
//! Each module owns one invariant; see the module headers for the details:
//!
//! - `event_store` — per-session sequences are allocated at commit time,
//!   monotonic and gap-free; replay is byte-identical to what was appended.
//! - `cas` — artifacts are addressed `blake3:<64 lowercase hex>`, published
//!   without replacement via a hard link, and re-hashed on read.
//! - `profile_lock` — at most one process has a profile root open.
//! - `migrations` — the schema changes only through the numbered registry;
//!   profile metadata durably fences worker generations across opens.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "Test-only builds exercise raw account persistence for synthetic fixtures and fault injection."
    )
)]

mod cas;
mod event_store;
mod migrations;
mod profile_lock;
mod provider_model_cache_key;
mod provider_view_store;
mod run_output_route_history;
mod usage_ledger;

pub use cas::{CasUpload, FileCas, validate_image_block};
pub use event_store::{
    ACCOUNT_REMOVE_METHOD, ACCOUNT_SET_ACTIVE_METHOD, ACCOUNT_SET_DEFAULT_MODEL_METHOD,
    AbandonedGraph, AcceptedRunRetry, AcceptedShellExec, AcceptedTurn, AccountAddClaim,
    AccountAddReceiptResponse, AccountAddReceiptRow, AccountLifecycleChangeState,
    AccountMeterIncarnation, AccountRemoveReceiptRow, AdmittedModelChoice, AttachedChildGraph,
    AutomaticRunSelection, BranchCreateCommand, BranchCreateOutcome, CachedModels, CancelledTurn,
    CheckpointCommitCommand, CheckpointCommitOutcome, ChildGraphAttachCommand,
    ChildGraphAttachOutcome, ChildTemplateCacheEntry, ChildTemplateObservation,
    ChildTemplateObservationCommand, CommittedSeqRange, ComputerEvidenceCommand,
    ComputerEvidenceOutcome, ContextCompactionClaim, ContextCompactionReceiptResponse,
    CreatedBranch, CreatedSession, CreatedSessionFork, DelegationCreateOutcome,
    DelegationDescendant, DelegationDescendants, DelegationRecord, DelegationState, EventStore,
    GraphAbandonCommand, GraphAbandonOutcome, GraphEvidenceCommand, GraphEvidenceOutcome,
    GraphFinalizationCommand, GraphFinalizationOutcome, GraphInspectResult, GraphPinCommand,
    GraphPinOutcome, GraphRunSetOpenCommand, GraphRunSetOpenOutcome, GraphSwitchCommand,
    GraphSwitchOutcome, HookTrustChange, HookTrustCommand, JournalAppendBatch, JournalCommitBatch,
    JournalCommitOutcome, LoginClaim, LoginReceiptFailure, LoginReceiptResponse, LoginReceiptRow,
    LoomAgentTypeRegistration, LoomArchiveResult, LoomRegistryMutation, LoomRegistryWatchPage,
    ManagementClaim, ManagementReceiptRow, MenuResolutionCommand, MenuResolutionOutcome,
    MonitorControlClaim, OpenedGraphRunSet, OpenedTodoGraph, PROVIDER_CONFIGURE_METHOD,
    PROVIDER_REMOVE_METHOD, PROVIDER_SET_TRUST_METHOD, PendingHookDispatchMetadata, PinnedGraph,
    ProcessSignalCommand, ProcessSignalOutcome, ProfileLease, QueueConsumeCommand,
    QueueConsumeOutcome, QueuePromoteCommand, QueuePromoteOutcome, QueuePromotePreview,
    QueueRemoveCommand, QueueRemoveOutcome, QueueSnapshot, ReboundSessionProvider,
    RecordedGraphEvidence, RecordedProcessSignal, ReducerPage, ReducerPageCursor, RenamedSession,
    RunRetryCommand, RunRetryOutcome, SUBAGENT_LIVE_LIMIT, SeenSession, SelectedAgentType,
    SelectedEffort, SelectedFast, SelectedModel, SelectedWorkspace, SessionCreateCommand,
    SessionCreateOutcome, SessionForkCommand, SessionForkOutcome, SessionLaunchOriginCommand,
    SessionLaunchOriginOutcome, SessionLiveRunHead, SessionMetaforkCommit,
    SessionOutputPairSnapshot, SessionProjectionCheckpoint, SessionPromptForkCommand,
    SessionProviderRebindCommand, SessionProviderRebindOutcome, SessionReadSnapshot,
    SessionRecencyKey, SessionRecencyRow, SessionRenameCommand, SessionRenameOutcome,
    SessionSeenCommand, SessionSeenOutcome, SessionSelectAgentTypeCommand,
    SessionSelectAgentTypeOutcome, SessionSelectEffortCommand, SessionSelectEffortOutcome,
    SessionSelectFastCommand, SessionSelectFastOutcome, SessionSelectModelCommand,
    SessionSelectModelOutcome, SessionWorkspaceSetCommand, SessionWorkspaceSetOutcome,
    ShellExecAcceptCommand, ShellExecAcceptOutcome, StopOperationClaim, Store, SubagentStopClaim,
    SwitchedGraph, TurnAcceptCommand, TurnAcceptOutcome, TurnAdmissionDisposition,
    TurnCancelCommand, TurnCancelOutcome, TurnCancellationStatus, TurnRetractCommand,
    TurnRetractOutcome, TypedAgentInstallCancelResult, TypedAgentInstallCas,
    TypedAgentInstallItemCas, TypedAgentInstallRetryResult, TypedAgentInstallSnapshot,
    TypedAgentInstallWatchPage, TypedAgentInstallWatchResult,
};
pub use event_store::{
    ForkCacheInheritanceCandidate, fork_provider_view_prefix_digest,
    graph_finalization_state_digest,
};
pub use haider_protocol::error::{ErrorCode, HaiderError};
pub use provider_model_cache_key::ProviderModelCacheKey;
pub use run_output_route_history::{
    RunOutputRouteHistory, RunOutputSwitchOwnership, RunOutputSwitchReference,
};
pub use usage_ledger::{
    UsageLedgerCounters, UsageLedgerLane, UsageLedgerSlot, UsageLedgerWriter, UsageSlotAddress,
    read_usage_day, read_usage_range, reduce_journal_usage, slot_address,
};

#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod api;
pub use api::*;
