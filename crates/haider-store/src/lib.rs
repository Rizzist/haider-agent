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
    SessionLaunchOriginOutcome, SessionMetaforkCommit, SessionOutputPairSnapshot,
    SessionProjectionCheckpoint, SessionPromptForkCommand, SessionProviderRebindCommand,
    SessionProviderRebindOutcome, SessionRecencyKey, SessionRecencyRow, SessionRenameCommand,
    SessionRenameOutcome, SessionSeenCommand, SessionSeenOutcome, SessionSelectAgentTypeCommand,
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

use haider_protocol::ids::ArtifactRef;
use haider_protocol::tool::ImageBlockRef;

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-store";

/// Result type used by both durability ports.
pub type StoreResult<T> = Result<T, HaiderError>;

/// Content-addressed storage for immutable artifact bytes.
pub trait Cas: Send + Sync {
    /// Durably writes bytes and returns their BLAKE3 content address.
    fn put(&self, bytes: &[u8]) -> StoreResult<ArtifactRef>;

    /// Durably writes one reference group. Implementations may coalesce the
    /// final device-cache flush while preserving a plain file+directory sync
    /// for every newly published object.
    fn put_batch(&self, blobs: &[Vec<u8>]) -> StoreResult<Vec<ArtifactRef>> {
        blobs.iter().map(|bytes| self.put(bytes)).collect()
    }

    /// Durably streams a file into the CAS without loading it as one buffer.
    fn put_file(&self, path: &std::path::Path) -> StoreResult<ArtifactRef>;

    /// Validates, bounds, and durably stores one PNG/JPEG image.
    fn put_image(&self, _bytes: Vec<u8>, _media_type: &str) -> StoreResult<ImageBlockRef> {
        Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            "this CAS implementation does not admit tool images",
            false,
        ))
    }

    /// Reads and verifies bytes. Hash mismatch is reported as store corruption.
    fn get(&self, artifact: &ArtifactRef) -> StoreResult<Vec<u8>>;

    /// Reads and verifies bytes without allocating beyond a caller-owned cap.
    /// Implementations backed by files should reject from metadata before
    /// allocating the result buffer. The default preserves compatibility for
    /// small in-memory/test stores while still enforcing the returned bound.
    fn get_bounded(&self, artifact: &ArtifactRef, max_bytes: u64) -> StoreResult<Vec<u8>> {
        let bytes = self.get(artifact)?;
        if bytes.len() as u64 > max_bytes {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("CAS object exceeds the {max_bytes}-byte read limit"),
                false,
            ));
        }
        Ok(bytes)
    }

    /// Returns whether the artifact exists and its bytes match its address.
    fn verify(&self, artifact: &ArtifactRef) -> bool;
}

/// Crate-local shorthand for building a [`HaiderError`].
pub(crate) fn store_error(
    code: ErrorCode,
    message: impl Into<String>,
    retryable: bool,
) -> HaiderError {
    HaiderError::new(code, message, retryable)
}

/// `details.durable_run_state` value on the refusal the journal returns when
/// a worker appends anything but `Cancelled` to a run that is durably
/// `cancelling` (the user's cancellation won the race to the journal).
pub const DURABLY_CANCELLING_DETAIL: &str = "cancelling";

/// Whether `error` is the journal's "run is durably cancelling; only
/// Cancelled may follow" refusal. A worker that receives it lost a race with
/// a committed cancellation and must settle the turn as cancelled.
#[must_use]
pub fn is_durably_cancelling_refusal(error: &HaiderError) -> bool {
    error.code == ErrorCode::RunNotActive
        && error
            .details
            .as_ref()
            .and_then(|details| details.get("durable_run_state"))
            .and_then(serde_json::Value::as_str)
            == Some(DURABLY_CANCELLING_DETAIL)
}

/// Current wall-clock time as Unix milliseconds.
pub(crate) fn now_ms() -> StoreResult<u64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            store_error(
                ErrorCode::Internal,
                format!("system clock is before Unix epoch: {error}"),
                false,
            )
        })?;
    u64::try_from(duration.as_millis()).map_err(|_| {
        store_error(
            ErrorCode::Internal,
            "current timestamp does not fit u64",
            false,
        )
    })
}

/// Narrows a u64 to SQLite's signed 64-bit INTEGER column type.
pub(crate) fn to_sqlite_integer(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| {
        store_error(
            ErrorCode::InvalidArgument,
            format!("value {value} does not fit SQLite INTEGER"),
            false,
        )
    })
}
