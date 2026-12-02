//! Async adapter for the synchronous SQLite journal and filesystem CAS.
//!
//! Every potentially blocking profile, SQLite, mutex, and filesystem operation
//! runs on Tokio's blocking pool. The wrapped [`Store`] owns one connection and
//! the profile lock until [`SqliteStoreHandle::close`] or final fallback drop.

use crate::{
    ArtifactReader, CommittedRange, ProviderViewAppendOutcome, ProviderViewAppendRequest,
    ReducerPage, ReducerPageCursor, StoreHandle,
};
use async_trait::async_trait;
use haider_protocol::agent::ChildReport;
use haider_protocol::branch::BranchDescriptor;
use haider_protocol::cache::{ProviderViewBlobV1, ProviderViewBlockRefV1, ProviderViewLedgerV1};
use haider_protocol::checkpoint::{CheckpointCursor, CheckpointListPage, CheckpointRecorded};
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::error::{ErrorAction, ErrorCode, ErrorPresentation, ErrorScope, HaiderError};
use haider_protocol::ids::{
    AgentId, ArtifactRef, BranchId, CheckpointId, CredentialAlias, GraphId, RunId, SessionId,
};
use haider_protocol::session::SessionMetadataV1;
use haider_store::{
    AcceptedRunRetry, AcceptedShellExec, AcceptedTurn, BranchCreateCommand, BranchCreateOutcome,
    CancelledTurn, Cas, CheckpointCommitCommand, CheckpointCommitOutcome, ChildGraphAttachCommand,
    ChildGraphAttachOutcome, ChildTemplateCacheEntry, ChildTemplateObservation,
    ChildTemplateObservationCommand, ComputerEvidenceCommand, ComputerEvidenceOutcome,
    ContextCompactionClaim, ContextCompactionReceiptResponse, DelegationCreateOutcome,
    DelegationRecord, EventStore, GraphAbandonCommand, GraphAbandonOutcome, GraphEvidenceCommand,
    GraphEvidenceOutcome, GraphFinalizationCommand, GraphFinalizationOutcome, GraphInspectResult,
    GraphPinCommand, GraphPinOutcome, GraphRunSetOpenCommand, GraphRunSetOpenOutcome,
    GraphSwitchCommand, GraphSwitchOutcome, HookTrustChange, HookTrustCommand, JournalAppendBatch,
    JournalCommitBatch, JournalCommitOutcome, MenuResolutionCommand, MenuResolutionOutcome,
    MonitorControlClaim, ProcessSignalCommand, ProcessSignalOutcome, ProfileLease,
    QueueConsumeCommand, QueueConsumeOutcome, QueuePromoteCommand, QueuePromoteOutcome,
    QueuePromotePreview, QueueRemoveCommand, QueueRemoveOutcome, QueueSnapshot, RunRetryCommand,
    RunRetryOutcome, SessionCreateCommand, SessionCreateOutcome, SessionForkCommand,
    SessionForkOutcome, SessionLaunchOriginCommand, SessionLaunchOriginOutcome, SessionLiveRunHead,
    SessionProjectionCheckpoint, SessionPromptForkCommand, SessionRecencyKey, SessionRecencyRow,
    SessionRenameCommand, SessionRenameOutcome, SessionSeenCommand, SessionSeenOutcome,
    SessionSelectModelCommand, SessionSelectModelOutcome, ShellExecAcceptCommand,
    ShellExecAcceptOutcome, StopOperationClaim, Store, SubagentStopClaim, TurnAcceptCommand,
    TurnAcceptOutcome, TurnCancelCommand, TurnCancelOutcome, TypedAgentInstallCas,
};
use haider_tools::{CasSink, ToolResult};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Async, cloneable owner of one locked, persistent SQLite profile.
///
/// Call [`close`](Self::close) on the owning path to move connection teardown,
/// WAL cleanup, and profile-lock release onto Tokio's blocking pool. If callers
/// omit it, dropping the final clone still closes the store synchronously as a
/// best-effort fallback.
#[derive(Clone)]
pub struct SqliteStoreHandle {
    owner: Arc<StoreOwner>,
}

struct StoreOwner {
    root: PathBuf,
    schema_bootstrapped_from_zero: bool,
    worker_generation: u64,
    profile_installation_id: String,
    cache_diagnostic_key: crate::CacheDiagnosticKey,
    store: Mutex<Option<Store>>,
    fault: tokio::sync::watch::Sender<Option<ProfileStoreFault>>,
    hook_dispatch_decode_count: AtomicU64,
    account_revision_epoch: AtomicU64,
    #[cfg(test)]
    injected_append_error: Mutex<Option<HaiderError>>,
    #[cfg(test)]
    injected_profile_write_error: Mutex<Option<HaiderError>>,
}

/// One logical session-actor append submitted to the profile group committer.
pub struct AppendGroupBatch {
    pub envelopes: Vec<RawEnvelope>,
    pub validate_worker_transitions: bool,
}

/// One profile-global mutation admitted to the daemon's shared committer.
pub enum CommitGroupBatch {
    Append(AppendGroupBatch),
    CreateSession {
        command: SessionCreateCommand,
        interaction_mode: haider_protocol::session::SessionInteractionModeV1,
        account_alias: Option<String>,
        workspace_allocation: Option<haider_protocol::session::WorkspaceAllocationV1>,
        inherited_route: Option<haider_protocol::session::SessionMetadataV1>,
    },
    AcceptTurn {
        command: TurnAcceptCommand,
        peer_message: Option<haider_protocol::peer::PeerMessage>,
        auto_title: Option<String>,
        validate_headless: bool,
    },
    HookAcks(Vec<(SessionId, u64)>),
}

/// Arrival-ordered result for one [`CommitGroupBatch`].
pub enum CommitGroupOutcome {
    Append(Vec<RawEnvelope>),
    CreateSession(SessionCreateOutcome),
    AcceptTurn(TurnAcceptOutcome),
    HookAcks,
}

/// Out-of-band durable-store health. This deliberately does not use the
/// journal: the journal is the component reporting that it cannot write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileStoreFault {
    pub presentation: ErrorPresentation,
    /// Stable event/command ids whose durable write did not commit.
    pub failed_write_ids: Vec<String>,
}

impl SqliteStoreHandle {
    /// Acquires the profile lifetime lock before any SQLite open.
    ///
    /// W3b1 daemon seam (additive): `haider-daemon` needs the lock — the
    /// singleton authority — held *before* it inspects or cleans the stale
    /// rendezvous socket, which is earlier than it wants a store. Pairs with
    /// [`Self::open_locked`]; dropping the unconsumed lease releases the lock.
    pub async fn acquire_profile(root: impl AsRef<Path>) -> Result<ProfileLease, HaiderError> {
        let root = root.as_ref().to_path_buf();
        run_blocking(move || Store::acquire_profile(root)).await
    }

    /// Opens a store beneath an already-held profile lifetime lock.
    ///
    /// Second half of the [`Self::acquire_profile`] seam. [`Self::open`]
    /// stays the one-step acquire-and-open for standalone and tests; both
    /// paths consume one worker generation per successful open.
    pub async fn open_locked(lease: ProfileLease) -> Result<Self, HaiderError> {
        run_blocking(move || Store::open_locked(lease).and_then(Self::from_store)).await
    }

    /// Opens an embedded store with no process-wide synchronous override.
    pub async fn open_locked_with_synchronous(
        lease: ProfileLease,
        synchronous: haider_protocol::runtime::StoreSynchronous,
    ) -> Result<Self, HaiderError> {
        run_blocking(move || {
            Store::open_locked_with_synchronous(lease, synchronous).and_then(Self::from_store)
        })
        .await
    }

    /// Opens or creates `root` without blocking the calling runtime worker.
    pub async fn open(root: impl AsRef<Path>) -> Result<Self, HaiderError> {
        let root = root.as_ref().to_path_buf();
        run_blocking(move || Store::open(root).and_then(Self::from_store)).await
    }

    fn from_store(store: Store) -> Result<Self, HaiderError> {
        let root = store.root().to_path_buf();
        let schema_bootstrapped_from_zero = store.schema_bootstrapped_from_zero();
        let worker_generation = store.worker_generation();
        let profile_installation_id = store.profile_installation_id()?;
        let cache_diagnostic_key =
            crate::CacheDiagnosticKey::from_bytes(store.cache_diagnostic_key_bytes());
        let (fault, _) = tokio::sync::watch::channel(None);
        Ok(Self {
            owner: Arc::new(StoreOwner {
                root,
                schema_bootstrapped_from_zero,
                worker_generation,
                profile_installation_id,
                cache_diagnostic_key,
                store: Mutex::new(Some(store)),
                fault,
                hook_dispatch_decode_count: AtomicU64::new(0),
                account_revision_epoch: AtomicU64::new(0),
                #[cfg(test)]
                injected_append_error: Mutex::new(None),
                #[cfg(test)]
                injected_profile_write_error: Mutex::new(None),
            }),
        })
    }

    /// Subscribes to the profile-wide store health latch. Every clone shares
    /// this channel, so journal, account, hook, task, and CAS failures meet at
    /// one daemon-visible seam.
    pub fn subscribe_profile_fault(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<ProfileStoreFault>> {
        self.owner.fault.subscribe()
    }

    /// Current latched store fault, if writes are fenced.
    pub fn profile_fault(&self) -> Option<ProfileStoreFault> {
        self.owner.fault.borrow().clone()
    }

    /// Performs a harmless real SQLite write and clears the profile fault
    /// only after it commits. A flush is insufficient: a read-only database
    /// can flush successfully while mutations remain impossible.
    pub async fn probe_writable(&self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            let result = owner.with_store(Store::probe_writable);
            if result.is_ok() {
                owner.fault.send_replace(None);
            }
            result
        })
        .await
    }

    /// Profile-owned fencing generation allocated by this store open.
    pub fn worker_generation(&self) -> u64 {
        self.owner.worker_generation
    }

    /// Positive store-issued proof that this locked open committed a complete
    /// 0-to-latest schema bootstrap. Existing stores return false even when
    /// every recovery table is empty.
    #[must_use]
    pub fn schema_bootstrapped_from_zero(&self) -> bool {
        self.owner.schema_bootstrapped_from_zero
    }

    /// Profile root containing the journal and daemon-maintained native
    /// artifacts.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.owner.root
    }

    /// Advances and returns the daemon-process generation.
    ///
    /// W3b1 daemon seam: called once per daemon start, inside the R16 ready
    /// gate, before any listener exists. Deliberately distinct from
    /// [`Self::worker_generation`] — see `Store::advance_daemon_generation`.
    pub async fn advance_daemon_generation(&self) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::advance_daemon_generation)).await
    }

    /// Returns the durable per-profile installation id captured during the
    /// blocking store-open operation.
    pub async fn profile_installation_id(&self) -> Result<String, HaiderError> {
        Ok(self.owner.profile_installation_id.clone())
    }

    /// Already-validated installation identity captured while the store was
    /// opened. Synchronous daemon policy paths use this cached coordinate and
    /// never block a runtime worker on SQLite.
    #[must_use]
    pub fn cached_profile_installation_id(&self) -> &str {
        &self.owner.profile_installation_id
    }

    /// Profile-scoped key captured behind the store's boot publication barrier.
    #[must_use]
    pub fn cache_diagnostic_key(&self) -> crate::CacheDiagnosticKey {
        self.owner.cache_diagnostic_key.clone()
    }

    /// Completes the one-time journal backfill and reconciles closed slots
    /// before the daemon advertises the usage-history read door.
    pub async fn initialize_usage_history(&self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::initialize_usage_history)).await
    }

    /// Reconciles newly closed journal slots into append-only day files.
    pub async fn reconcile_usage_history(&self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::reconcile_usage_history)).await
    }

    pub async fn usage_history_day(
        &self,
        date: String,
    ) -> Result<Option<haider_protocol::usage::UsageHistoryDayV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.usage_history_day(&date))).await
    }

    pub async fn usage_history_range(
        &self,
        through_date: String,
        days: u16,
    ) -> Result<Vec<haider_protocol::usage::UsageHistoryRangeDayV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.usage_history_range(&through_date, days))
        })
        .await
    }

    pub async fn usage_meter_samples_range(
        &self,
        through_date: String,
        days: u16,
    ) -> Result<Vec<haider_protocol::usage::UsageHistoryMeterSampleV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.usage_meter_samples_range(&through_date, days))
        })
        .await
    }

    pub async fn append_usage_meter_sample(
        &self,
        sample: haider_protocol::usage::UsageHistoryMeterSampleV1,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.append_usage_meter_sample(&sample)))
            .await
    }

    /// Lists every durable session in stable order.
    ///
    /// W3b1 daemon seam: drives the startup recovery scan
    /// (`reconcile_dispatched_effects`), which must visit every session.
    pub async fn session_ids(&self) -> Result<Vec<SessionId>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::session_ids)).await
    }

    pub async fn headless_run_events(
        &self,
        run_id: &haider_protocol::ids::RunId,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let run_id = run_id.clone();
        run_blocking(move || owner.with_store(|store| store.headless_run_events(&run_id))).await
    }

    pub async fn run_budget_events(
        &self,
        session_id: &SessionId,
        run_id: &haider_protocol::ids::RunId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        run_blocking(move || {
            owner
                .with_store(|store| store.run_budget_events(&session_id, &run_id, since_seq, limit))
        })
        .await
    }

    pub async fn run_effect_events(
        &self,
        session_id: &SessionId,
        run_id: &haider_protocol::ids::RunId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        run_blocking(move || {
            owner
                .with_store(|store| store.run_effect_events(&session_id, &run_id, since_seq, limit))
        })
        .await
    }

    pub async fn run_user_command_events(
        &self,
        session_id: &SessionId,
        run_id: &haider_protocol::ids::RunId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.run_user_command_events(&session_id, &run_id, since_seq, limit)
            })
        })
        .await
    }

    pub async fn run_queue_events(
        &self,
        session_id: &SessionId,
        run_id: &haider_protocol::ids::RunId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.run_queue_events(&session_id, &run_id, since_seq, limit))
        })
        .await
    }

    pub async fn task_adoption_facts(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.task_adoption_facts(&session_id))).await
    }

    pub async fn task_started_fact(
        &self,
        session_id: &SessionId,
        task: &haider_protocol::ids::TaskId,
    ) -> Result<Option<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let task = task.clone();
        run_blocking(move || owner.with_store(|store| store.task_started_fact(&session_id, &task)))
            .await
    }

    pub async fn task_terminal_facts(
        &self,
        session_id: &SessionId,
        task: &haider_protocol::ids::TaskId,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let task = task.clone();
        run_blocking(move || {
            owner.with_store(|store| store.task_terminal_facts(&session_id, &task))
        })
        .await
    }

    pub async fn task_active_run(
        &self,
        session_id: &SessionId,
    ) -> Result<
        Option<(
            haider_protocol::ids::RunId,
            Option<haider_protocol::ids::BranchId>,
        )>,
        HaiderError,
    > {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.task_active_run(&session_id))).await
    }

    pub async fn delegation_active_run(
        &self,
        session: &SessionId,
    ) -> Result<
        Option<(
            haider_protocol::ids::RunId,
            haider_protocol::state::RunState,
        )>,
        HaiderError,
    > {
        let owner = Arc::clone(&self.owner);
        let session = session.clone();
        run_blocking(move || owner.with_store(|store| store.delegation_active_run(&session))).await
    }

    pub async fn delegation_events_by_ids(
        &self,
        session: &SessionId,
        event_ids: Vec<haider_protocol::ids::EventId>,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session = session.clone();
        run_blocking(move || {
            owner.with_store(|store| store.delegation_events_by_ids(&session, &event_ids))
        })
        .await
    }

    pub async fn delegation_headless_configurations(
        &self,
        session: &SessionId,
        run: &haider_protocol::ids::RunId,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session = session.clone();
        let run = run.clone();
        run_blocking(move || {
            owner.with_store(|store| store.delegation_headless_configurations(&session, &run))
        })
        .await
    }

    pub async fn delegation_parent_start_ms(
        &self,
        session: &SessionId,
        run: &haider_protocol::ids::RunId,
    ) -> Result<Option<u64>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session = session.clone();
        let run = run.clone();
        run_blocking(move || {
            owner.with_store(|store| store.delegation_parent_start_ms(&session, &run))
        })
        .await
    }

    pub async fn delegation_run_events(
        &self,
        session: &SessionId,
        run: &haider_protocol::ids::RunId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session = session.clone();
        let run = run.clone();
        run_blocking(move || {
            owner.with_store(|store| store.delegation_run_events(&session, &run, since_seq, limit))
        })
        .await
    }

    /// Reads head-fenced attach facts without an observe-cache replay.
    pub async fn session_read_snapshot(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<haider_store::SessionReadSnapshot>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.session_read_snapshot(&session_id)))
            .await
    }

    /// Returns one durable most-recent-first page using the store's indexed
    /// head lookup. Summary hydration happens only for these bounded rows.
    pub async fn session_recency_page(
        &self,
        after: Option<SessionRecencyKey>,
        limit: usize,
    ) -> Result<Vec<SessionRecencyRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.session_recency_page(after.as_ref(), limit))
        })
        .await
    }

    /// Returns durable recency for an already-selected bounded id page in one
    /// blocking-store operation.
    pub async fn session_recencies(
        &self,
        session_ids: Vec<SessionId>,
    ) -> Result<Vec<SessionRecencyRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.session_recencies(&session_ids))).await
    }

    /// Counts durable sessions without allocating their identifiers.
    pub async fn session_count(&self) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::session_count)).await
    }

    /// Deletes a session after the daemon has fenced new admission and
    /// stopped its actor.
    pub async fn delete_session(&self, session_id: SessionId) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.delete_session(&session_id))).await
    }

    /// Loads typed live-session configuration; legacy `{}` rows return `None`.
    pub async fn session_metadata(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionMetadataV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.session_metadata(&session_id))).await
    }

    pub async fn commit_resolved_route(
        &self,
        session_id: &SessionId,
        expected_provider: &str,
        expected_model: &str,
        expected_epoch: u64,
        resolved_alias: Option<&str>,
        device_id: &haider_protocol::ids::DeviceId,
    ) -> Result<u64, HaiderError> {
        self.commit_resolved_route_fact(
            session_id,
            expected_provider,
            expected_model,
            expected_epoch,
            resolved_alias,
            device_id,
        )
        .await
        .map(|(epoch, _)| epoch.unwrap_or(expected_epoch))
    }

    /// Commit route provenance and return only durable facts for publication.
    pub async fn commit_resolved_route_fact(
        &self,
        session_id: &SessionId,
        expected_provider: &str,
        expected_model: &str,
        expected_epoch: u64,
        resolved_alias: Option<&str>,
        device_id: &haider_protocol::ids::DeviceId,
    ) -> Result<(Option<u64>, Vec<haider_protocol::envelope::RawEnvelope>), HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let expected_provider = expected_provider.to_owned();
        let expected_model = expected_model.to_owned();
        let resolved_alias = resolved_alias.map(str::to_owned);
        let device_id = device_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.commit_resolved_route_fact(
                    &session_id,
                    &expected_provider,
                    &expected_model,
                    expected_epoch,
                    resolved_alias.as_deref(),
                    &device_id,
                )
            })
        })
        .await
    }

    pub async fn persist_context_economy(
        &self,
        session_id: SessionId,
        economy: haider_protocol::context::ContextEconomy,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.persist_context_economy(&session_id, &economy))
        })
        .await
    }

    /// Loads only checked nonterminal run heads for a live supervisor.
    pub async fn live_run_heads(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<SessionLiveRunHead>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.session_live_run_heads(&session_id)))
            .await
    }

    /// Captures the explicit run identities of an operator's stop intent.
    pub async fn stop_run_ids(&self, session_id: &SessionId) -> Result<Vec<RunId>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.session_stop_run_ids(&session_id)))
            .await
    }

    /// Loads one named durable run state without decoding terminal history.
    pub async fn run_state(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<Option<haider_protocol::state::RunState>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.session_run_state(&session_id, &run_id))
        })
        .await
    }

    /// Loads one opaque, rebuildable session projection checkpoint.
    pub async fn projection_checkpoint(
        &self,
        session_id: &SessionId,
        projection: String,
        timeline_key: String,
    ) -> Result<Option<SessionProjectionCheckpoint>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_projection_checkpoint(&session_id, &projection, &timeline_key)
            })
        })
        .await
    }

    /// Persists one opaque checkpoint without changing journal rows.
    pub async fn put_projection_checkpoint(
        &self,
        checkpoint: SessionProjectionCheckpoint,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.put_session_projection_checkpoint(&checkpoint))
        })
        .await
    }

    pub async fn graph_status(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<haider_protocol::graph::GraphStatus>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.graph_status(&session_id))).await
    }

    pub async fn workflow_graph_state(
        &self,
        session_id: &SessionId,
        graph_id: Option<GraphId>,
    ) -> Result<Option<haider_protocol::graph::WorkflowGraphState>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.workflow_graph_state(&session_id, graph_id.as_ref()))
        })
        .await
    }

    pub async fn workflow_graph_watch(
        &self,
        session_id: &SessionId,
        after_cursor: u64,
        limit: u32,
    ) -> Result<haider_protocol::graph::WorkflowGraphWatchPage, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.workflow_graph_watch(&session_id, after_cursor, limit))
        })
        .await
    }

    pub async fn graph_status_by_id(
        &self,
        session_id: &SessionId,
        graph_id: &haider_protocol::ids::GraphId,
    ) -> Result<Option<haider_protocol::graph::GraphStatus>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let graph_id = graph_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.graph_status_by_id(&session_id, &graph_id))
        })
        .await
    }

    pub async fn graph_reduction_by_id(
        &self,
        session_id: &SessionId,
        graph_id: &haider_protocol::ids::GraphId,
    ) -> Result<Option<haider_protocol::graph::GraphReduction>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let graph_id = graph_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.graph_reduction_by_id(&session_id, &graph_id))
        })
        .await
    }

    pub async fn graph_runs(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<haider_protocol::graph::GraphRunRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.graph_runs(&session_id))).await
    }

    pub async fn graph_node_attempts(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<haider_protocol::graph::GraphNodeAttemptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.graph_node_attempts(&session_id))).await
    }

    pub async fn graph_template_rollups(
        &self,
    ) -> Result<Vec<haider_protocol::graph::GraphTemplateRollup>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::graph_template_rollups)).await
    }

    pub async fn graph_inspect(
        &self,
        session_id: &SessionId,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<GraphInspectResult, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.graph_inspect(&session_id, cursor.as_deref(), limit))
        })
        .await
    }

    pub async fn guard_graph_finalization(
        &self,
        command: GraphFinalizationCommand,
    ) -> Result<GraphFinalizationOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.guard_graph_finalization(&command)))
            .await
    }

    pub async fn graph_pin_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::PinnedGraph>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.graph_pin_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn pin_graph(
        &self,
        command: GraphPinCommand,
    ) -> Result<GraphPinOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.pin_graph(&command))).await
    }

    pub async fn pin_graph_matching_digest(
        &self,
        command: GraphPinCommand,
        expected_digest: String,
    ) -> Result<GraphPinOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.pin_graph_matching_digest(&command, &expected_digest))
        })
        .await
    }

    pub async fn attach_child_graph(
        &self,
        command: ChildGraphAttachCommand,
    ) -> Result<ChildGraphAttachOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.attach_child_graph(&command))).await
    }

    pub async fn observe_child_template_success(
        &self,
        command: ChildTemplateObservationCommand,
    ) -> Result<ChildTemplateObservation, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.observe_child_template_success(&command))
        })
        .await
    }

    pub async fn child_template_cache_lookup(
        &self,
        key: haider_protocol::graph::ChildTemplateCacheKey,
    ) -> Result<Option<ChildTemplateCacheEntry>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.child_template_cache_lookup(&key)))
            .await
    }

    pub async fn graph_run_set_open_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::OpenedGraphRunSet>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.graph_run_set_open_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn open_graph_run_set(
        &self,
        command: GraphRunSetOpenCommand,
    ) -> Result<GraphRunSetOpenOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.open_graph_run_set(&command))).await
    }

    pub async fn graph_switch_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SwitchedGraph>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.graph_switch_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn switch_graph(
        &self,
        command: GraphSwitchCommand,
    ) -> Result<GraphSwitchOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.switch_graph(&command))).await
    }

    pub async fn switch_graph_matching_digest(
        &self,
        command: GraphSwitchCommand,
        expected_digest: String,
    ) -> Result<GraphSwitchOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.switch_graph_matching_digest(&command, &expected_digest))
        })
        .await
    }

    pub async fn graph_abandon_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::AbandonedGraph>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.graph_abandon_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn abandon_graph(
        &self,
        command: GraphAbandonCommand,
    ) -> Result<GraphAbandonOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.abandon_graph(&command))).await
    }

    pub async fn record_graph_evidence(
        &self,
        command: GraphEvidenceCommand,
    ) -> Result<GraphEvidenceOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.record_graph_evidence(&command))).await
    }

    pub async fn record_computer_evidence(
        &self,
        command: ComputerEvidenceCommand,
    ) -> Result<ComputerEvidenceOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.record_computer_evidence(&command)))
            .await
    }

    pub async fn record_process_signal(
        &self,
        command: ProcessSignalCommand,
    ) -> Result<ProcessSignalOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.record_process_signal(&command))).await
    }

    /// Publishes task evidence and optional completion steer in one transaction.
    pub async fn record_task_completion(
        &self,
        completion: RawEnvelope,
        process: Option<ProcessSignalCommand>,
        steer: Option<TurnAcceptCommand>,
    ) -> Result<haider_protocol::task::TaskCompletionCommit, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.record_task_completion(&completion, process.as_ref(), steer.as_ref())
            })
        })
        .await
    }

    /// Commits a transferred task's completion and process signal together.
    pub async fn record_task_process_completion(
        &self,
        command: ProcessSignalCommand,
        completion: RawEnvelope,
    ) -> Result<ProcessSignalOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.record_task_process_completion(&command, &completion))
        })
        .await
    }

    /// Preflights a durable session-create receipt before workspace I/O.
    pub async fn session_create_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::CreatedSession>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_create_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn child_create_admission(
        &self,
        command_id: String,
        session_id: SessionId,
        parent_session_id: SessionId,
    ) -> Result<Option<(String, SessionMetadataV1)>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.child_create_admission(&command_id, &session_id, &parent_session_id)
            })
        })
        .await
    }

    pub async fn child_turn_admission(
        &self,
        command_id: String,
        session_id: SessionId,
    ) -> Result<Option<String>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.child_turn_admission(&command_id, &session_id))
        })
        .await
    }

    pub async fn automatic_run_switches(
        &self,
        session_id: SessionId,
    ) -> Result<std::collections::BTreeMap<u64, RunId>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.automatic_run_switches(&session_id)))
            .await
    }

    pub async fn automatic_run_switches_after(
        &self,
        session_id: SessionId,
        after_seq: u64,
    ) -> Result<std::collections::BTreeMap<u64, RunId>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.automatic_run_switches_after(&session_id, after_seq))
        })
        .await
    }

    pub async fn session_output_pair_at(
        &self,
        session_id: SessionId,
        through_seq: u64,
    ) -> Result<Option<haider_store::SessionOutputPairSnapshot>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.session_output_pair_at(&session_id, through_seq))
        })
        .await
    }

    /// Atomically creates session metadata, `Created`, and its command receipt.
    pub async fn create_session(
        &self,
        command: SessionCreateCommand,
    ) -> Result<SessionCreateOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.create_session(&command))).await
    }

    /// Atomically creates a session with an explicit durable interaction mode.
    pub async fn create_session_with_interaction_mode(
        &self,
        command: SessionCreateCommand,
        interaction_mode: haider_protocol::session::SessionInteractionModeV1,
    ) -> Result<SessionCreateOutcome, HaiderError> {
        self.create_session_with_configuration(command, interaction_mode, None)
            .await
    }

    pub async fn create_session_with_configuration(
        &self,
        command: SessionCreateCommand,
        interaction_mode: haider_protocol::session::SessionInteractionModeV1,
        account_alias: Option<String>,
    ) -> Result<SessionCreateOutcome, HaiderError> {
        self.create_session_with_workspace_configuration(
            command,
            interaction_mode,
            account_alias,
            None,
            None,
        )
        .await
    }

    pub async fn create_session_with_workspace_configuration(
        &self,
        command: SessionCreateCommand,
        interaction_mode: haider_protocol::session::SessionInteractionModeV1,
        account_alias: Option<String>,
        workspace_allocation: Option<haider_protocol::session::WorkspaceAllocationV1>,
        inherited_route: Option<haider_protocol::session::SessionMetadataV1>,
    ) -> Result<SessionCreateOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.create_session_with_workspace_configuration(
                    &command,
                    interaction_mode,
                    account_alias,
                    workspace_allocation,
                    inherited_route,
                )
            })
        })
        .await
    }

    pub async fn session_fork_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::CreatedSessionFork>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_fork_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Loads prompt-fork provenance for the roster projection on the blocking
    /// store owner.
    pub async fn session_fork_provenance(
        &self,
        session_id: SessionId,
    ) -> Result<Option<haider_protocol::session_fork::SessionForkProvenance>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.session_fork_provenance(&session_id)))
            .await
    }

    pub async fn session_metafork_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::CreatedSessionFork>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_metafork_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn validate_session_fork_source(
        &self,
        worker_generation: u64,
        source_session_id: SessionId,
        source_branch_id: Option<haider_protocol::ids::BranchId>,
        fork_node_id: haider_protocol::ids::NodeId,
        fork_seq: u64,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.validate_session_fork_source(
                    worker_generation,
                    &source_session_id,
                    source_branch_id.as_ref(),
                    &fork_node_id,
                    fork_seq,
                )
            })
        })
        .await
    }

    pub async fn fork_session(
        &self,
        command: SessionForkCommand,
    ) -> Result<SessionForkOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.fork_session_with_durable_cache_candidate(&command))
        })
        .await
    }

    /// Resolves and physically copies the stable prefix before one committed
    /// user prompt on the blocking store owner.
    pub async fn fork_session_from_prompt(
        &self,
        command: SessionPromptForkCommand,
    ) -> Result<SessionForkOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.fork_session_from_prompt_with_durable_cache_candidate(&command)
            })
        })
        .await
    }

    pub async fn branch_create_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::CreatedBranch>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.branch_create_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn create_branch(
        &self,
        command: BranchCreateCommand,
    ) -> Result<BranchCreateOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.create_branch(&command))).await
    }

    /// Reads only the generation coordinate of an existing method-fenced
    /// command receipt.
    pub async fn command_receipt_worker_generation(
        &self,
        command_id: String,
        expected_method: String,
    ) -> Result<Option<u64>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.command_receipt_worker_generation(&command_id, &expected_method)
            })
        })
        .await
    }

    /// Recover an admitted provider command without deriving a new default.
    pub async fn provider_command_selection(
        &self,
        command_id: String,
        session_id: SessionId,
        provider: String,
        confirm_new_epoch: bool,
    ) -> Result<Option<haider_store::AdmittedModelChoice>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.provider_command_selection(
                    &command_id,
                    &session_id,
                    &provider,
                    confirm_new_epoch,
                )
            })
        })
        .await
    }

    /// Preflights a durable `session.select_model` receipt (R2 replay).
    pub async fn session_select_model_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SelectedModel>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_select_model_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Persists the first admission before asynchronous model validation.
    pub async fn admit_session_model_choice(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
        session_id: SessionId,
        worker_generation: u64,
        quota_wait: Option<haider_protocol::session::QuotaWaitChoiceV1>,
    ) -> Result<Option<haider_protocol::session::QuotaWaitChoiceV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.admit_session_model_choice(
                    &command_id,
                    &request_digest,
                    &request_json,
                    &session_id,
                    worker_generation,
                    quota_wait,
                )
            })
        })
        .await
    }

    /// Atomically applies one resolved live-session model selection.
    pub async fn select_session_model(
        &self,
        command: SessionSelectModelCommand,
    ) -> Result<SessionSelectModelOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.select_session_model(&command))).await
    }

    /// Preflights a durable `session.rename` receipt (R2 replay).
    pub async fn session_rename_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::RenamedSession>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_rename_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically applies one normalized live-session rename (G2).
    pub async fn rename_session(
        &self,
        command: SessionRenameCommand,
    ) -> Result<SessionRenameOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.rename_session(&command))).await
    }

    pub async fn session_workspace_set_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SelectedWorkspace>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_workspace_set_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn set_session_workspace(
        &self,
        command: haider_store::SessionWorkspaceSetCommand,
    ) -> Result<haider_store::SessionWorkspaceSetOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.set_session_workspace(&command))).await
    }

    /// Looks up a committed launch-origin registration response.
    pub async fn session_launch_origin_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_protocol::session::LaunchOriginV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_launch_origin_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// The session's current launch-origin snapshot (typed projection or
    /// event reconstruction for legacy rows).
    pub async fn latest_launch_origin(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<haider_protocol::session::LaunchOriginV1>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.latest_launch_origin(&session_id)))
            .await
    }

    /// Atomically applies one launch-origin registration (projection,
    /// additive config event, and receipt in one transaction).
    pub async fn register_session_launch_origin(
        &self,
        command: SessionLaunchOriginCommand,
    ) -> Result<SessionLaunchOriginOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.register_session_launch_origin(&command))
        })
        .await
    }

    /// Reads the durable shared attention acknowledgement for one session.
    pub async fn session_seen_at(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<u64>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.session_seen_at(&session_id))).await
    }

    /// Preflights a durable `session.seen` receipt (attention replay).
    pub async fn session_seen_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SeenSession>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_seen_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically advances one session's durable attention acknowledgement.
    pub async fn mark_session_seen(
        &self,
        command: SessionSeenCommand,
    ) -> Result<SessionSeenOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.mark_session_seen(&command))).await
    }

    /// Preflights a durable `session.select_effort` receipt (R2 replay).
    pub async fn session_select_effort_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SelectedEffort>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_select_effort_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically applies one resolved live-session effort selection (G3).
    pub async fn select_session_effort(
        &self,
        command: haider_store::SessionSelectEffortCommand,
    ) -> Result<haider_store::SessionSelectEffortOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.select_session_effort(&command))).await
    }

    /// Preflights a durable `session.select_agent_type` receipt (R2 replay).
    pub async fn session_select_agent_type_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SelectedAgentType>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_select_agent_type_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically applies one live-session agent-type binding (W-flow).
    pub async fn select_session_agent_type(
        &self,
        command: haider_store::SessionSelectAgentTypeCommand,
    ) -> Result<haider_store::SessionSelectAgentTypeOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.select_session_agent_type(&command)))
            .await
    }

    /// Preflights a durable `session.select_fast` receipt (R2 replay).
    pub async fn session_select_fast_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::SelectedFast>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_select_fast_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically applies one validated live-session fast-mode toggle (G3).
    pub async fn select_session_fast(
        &self,
        command: haider_store::SessionSelectFastCommand,
    ) -> Result<haider_store::SessionSelectFastOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.select_session_fast(&command))).await
    }

    /// Read the durable rebind receipt before mutable registry validation.
    pub async fn session_provider_rebind_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::ReboundSessionProvider>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.session_provider_rebind_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Atomically commit one validated per-session provider route.
    pub async fn rebind_session_provider(
        &self,
        command: haider_store::SessionProviderRebindCommand,
    ) -> Result<haider_store::SessionProviderRebindOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.rebind_session_provider(&command)))
            .await
    }

    pub async fn create_delegation(
        &self,
        record: DelegationRecord,
    ) -> Result<DelegationCreateOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.create_delegation(&record))).await
    }

    pub async fn delegation(
        &self,
        agent: AgentId,
    ) -> Result<Option<DelegationRecord>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.delegation(&agent))).await
    }

    pub async fn delegation_for_child_session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<DelegationRecord>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.delegation_for_child_session(&session_id))
        })
        .await
    }

    pub async fn delegations_for_parent_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Vec<DelegationRecord>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.delegations_for_parent_run(&session_id, &run_id))
        })
        .await
    }

    pub async fn delegations_for_parent_session(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<DelegationRecord>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.delegations_for_parent_session(&session_id))
        })
        .await
    }

    pub async fn delegation_descendants(
        &self,
        session_id: SessionId,
        max_nodes: usize,
        max_depth: u32,
    ) -> Result<haider_store::DelegationDescendants, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner
                .with_store(|store| store.delegation_descendants(&session_id, max_nodes, max_depth))
        })
        .await
    }

    pub async fn mark_delegation_running(
        &self,
        agent: AgentId,
    ) -> Result<DelegationRecord, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.mark_delegation_running(&agent))).await
    }

    pub async fn record_delegation_report(
        &self,
        agent: AgentId,
        report: ChildReport,
    ) -> Result<DelegationRecord, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.record_delegation_report(&agent, &report))
        })
        .await
    }

    pub async fn mark_delegation_collected(
        &self,
        agent: AgentId,
    ) -> Result<DelegationRecord, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.mark_delegation_collected(&agent)))
            .await
    }

    /// Blocking-pool adapter for `Store::turn_accept_receipt` (R2 replay
    /// lookup; unfenced by design — see the store doc).
    pub async fn turn_accept_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<AcceptedTurn>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.turn_accept_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn turn_ordinal(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Option<u64>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.turn_ordinal(&session_id, &run_id)))
            .await
    }

    /// Blocking-pool adapter for `Store::accept_turn` (R3 atomic
    /// acceptance; see its caller contract on fence-vs-replay order).
    pub async fn accept_turn(
        &self,
        command: TurnAcceptCommand,
    ) -> Result<TurnAcceptOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.accept_turn(&command))).await
    }

    pub async fn accept_turn_with_auto_title(
        &self,
        command: TurnAcceptCommand,
        auto_title: String,
    ) -> Result<TurnAcceptOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.accept_turn_with_auto_title(&command, &auto_title))
        })
        .await
    }

    /// Blocking-pool adapter for the typed peer-origin acceptance path.
    pub async fn accept_peer_turn(
        &self,
        command: TurnAcceptCommand,
        message: haider_protocol::peer::PeerMessage,
    ) -> Result<TurnAcceptOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.accept_peer_turn(&command, &message)))
            .await
    }

    pub async fn queue_snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<QueueSnapshot, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.queue_snapshot(&session_id))).await
    }

    pub async fn queue_remove(
        &self,
        command: QueueRemoveCommand,
    ) -> Result<QueueRemoveOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.queue_remove(&command))).await
    }

    pub async fn queue_promote_steer(
        &self,
        command: QueuePromoteCommand,
    ) -> Result<QueuePromoteOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.queue_promote_steer(&command))).await
    }

    pub async fn queue_promote_preview(
        &self,
        command: QueuePromoteCommand,
    ) -> Result<QueuePromotePreview, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.queue_promote_preview(&command))).await
    }

    pub async fn queue_consume(
        &self,
        command: QueueConsumeCommand,
    ) -> Result<Option<QueueConsumeOutcome>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.queue_consume(&command))).await
    }

    /// Unfenced `run.retry` receipt lookup for response-loss recovery.
    pub async fn run_retry_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<AcceptedRunRetry>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.run_retry_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Blocking-pool adapter for atomic terminal-failure retry acceptance.
    pub async fn accept_run_retry(
        &self,
        command: RunRetryCommand,
    ) -> Result<RunRetryOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.accept_run_retry(&command))).await
    }

    /// Unfenced direct-shell receipt lookup for response-loss recovery.
    pub async fn shell_exec_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<AcceptedShellExec>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.shell_exec_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Blocking-pool adapter for atomic direct-shell acceptance.
    pub async fn accept_shell_exec(
        &self,
        command: ShellExecAcceptCommand,
    ) -> Result<ShellExecAcceptOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.accept_shell_exec(&command))).await
    }

    /// Blocking-pool adapter for `Store::turn_cancel_receipt` (R2 replay
    /// lookup; unfenced by design — see the store doc).
    pub async fn turn_cancel_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<CancelledTurn>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.turn_cancel_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Blocking-pool adapter for `Store::cancel_turn` (R5 durable
    /// cancellation intent; see its caller contract).
    pub async fn cancel_turn(
        &self,
        command: TurnCancelCommand,
    ) -> Result<TurnCancelOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.cancel_turn(&command))).await
    }

    pub async fn turn_retract_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_protocol::retraction::RetractedTurn>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.turn_retract_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn retract_turn(
        &self,
        command: haider_store::TurnRetractCommand,
    ) -> Result<haider_store::TurnRetractOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.retract_turn(&command))).await
    }

    /// Blocking-pool adapter for `Store::login_claim_receipt` (transaction A
    /// of the R10 two-transaction login shape).
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn login_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::LoginClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.login_claim_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    /// Blocking-pool adapter for `Store::finalize_login_receipt`
    /// (transaction B: committed).
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_login_receipt(
        &self,
        command_id: String,
        response: haider_store::LoginReceiptResponse,
    ) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.finalize_login_receipt(&command_id, &response)
            })
        })
        .await
    }

    /// Blocking-pool adapter for `Store::fail_login_receipt` (definitive
    /// 401/403 outcomes).
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn fail_login_receipt(
        &self,
        command_id: String,
        failure: haider_store::LoginReceiptFailure,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.fail_login_receipt(&command_id, &failure)
            })
        })
        .await
    }

    /// Blocking-pool adapter for `Store::login_receipts` (startup
    /// reconciliation scan).
    pub async fn login_receipts(&self) -> Result<Vec<haider_store::LoginReceiptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.login_receipts())).await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn account_add_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::AccountAddClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.account_add_claim_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn prepare_account_add_target(
        &self,
        command_id: String,
        alias: String,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.prepare_account_add_target(&command_id, &alias))
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_account_add_receipt(
        &self,
        command_id: String,
        response: haider_store::AccountAddReceiptResponse,
    ) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.finalize_account_add_receipt(&command_id, &response)
            })
        })
        .await
    }

    pub async fn account_incarnation_revision(
        &self,
        alias: &CredentialAlias,
    ) -> Result<Option<u64>, HaiderError> {
        self.read_account_incarnation(alias, Store::account_incarnation_revision)
            .await
    }

    /// Pending external intakes have no usable meter incarnation. The same
    /// completed-read fence covers claim, failure and finalization boundaries.
    pub async fn account_meter_incarnation(
        &self,
        alias: &CredentialAlias,
    ) -> Result<Option<haider_store::AccountMeterIncarnation>, HaiderError> {
        self.read_account_incarnation(alias, Store::account_meter_incarnation)
            .await
    }

    async fn read_account_incarnation<T: Send + 'static>(
        &self,
        alias: &CredentialAlias,
        read: fn(&Store, &CredentialAlias) -> Result<T, HaiderError>,
    ) -> Result<T, HaiderError> {
        let owner = self.owner.clone();
        let alias = alias.clone();
        loop {
            let owner = owner.clone();
            let alias = alias.clone();
            let (revision, epoch) = run_blocking(move || {
                owner.with_store(|store| {
                    let revision = read(store, &alias)?;
                    Ok((
                        revision,
                        owner.account_revision_epoch.load(Ordering::Relaxed),
                    ))
                })
            })
            .await?;
            // An account revision may change after the blocking read completes but
            // before this future is polled. Repeat that retired read without
            // taking a SQLite lock on the runtime thread.
            if self.owner.account_revision_epoch.load(Ordering::Acquire) == epoch {
                return Ok(revision);
            }
        }
    }

    pub async fn account_add_receipts(
        &self,
    ) -> Result<Vec<haider_store::AccountAddReceiptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.account_add_receipts())).await
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn management_claim_receipt<T>(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
        recovery_json: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.management_claim_receipt(
                    &command_id,
                    &method,
                    &request_digest,
                    &request_json,
                    recovery_json.as_deref(),
                    expected_revision,
                )
            })
        })
        .await
    }

    pub async fn management_receipt_preflight<T>(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_store::ManagementClaim<T>>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.management_receipt_preflight(
                    &command_id,
                    &method,
                    &request_digest,
                    &request_json,
                )
            })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn account_remove_claim_receipt<T>(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
        recovery_json: String,
        expected_revision: Option<u64>,
        alias: String,
        provider: String,
        was_active: bool,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.account_remove_claim_receipt(
                    &command_id,
                    &request_digest,
                    &request_json,
                    &recovery_json,
                    expected_revision,
                    &alias,
                    &provider,
                    was_active,
                )
            })
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_management_receipt<T>(
        &self,
        command_id: String,
        method: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_management_receipt(&command_id, &method, &response)
            })
        })
        .await
    }

    /// Commit provider trust and all of its session journal entries together.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_provider_trust_receipt<T>(
        &self,
        command_id: String,
        response: T,
        expected_revision: u64,
        request: (String, String),
        envelopes: Vec<RawEnvelope>,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_provider_trust_receipt(
                    &command_id,
                    &response,
                    expected_revision,
                    (&request.0, &request.1),
                    envelopes,
                )
            })
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_account_remove_receipt<T>(
        &self,
        command_id: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.finalize_account_remove_receipt(&command_id, &response))
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn finalize_provider_remove_receipt<T>(
        &self,
        command_id: String,
        provider: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_provider_remove_receipt(&command_id, &provider, &response)
            })
        })
        .await
    }

    pub async fn management_receipts(
        &self,
        method: String,
    ) -> Result<Vec<haider_store::ManagementReceiptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.management_receipts(&method))).await
    }

    pub async fn provider_management_receipts(
        &self,
    ) -> Result<Vec<haider_store::ManagementReceiptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::provider_management_receipts)).await
    }

    pub async fn account_remove_receipts(
        &self,
    ) -> Result<Vec<haider_store::AccountRemoveReceiptRow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::account_remove_receipts)).await
    }

    pub async fn reserved_account_aliases(&self) -> Result<Vec<String>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::reserved_account_aliases)).await
    }

    /// Blocking-pool adapter for the coherent account/provider revision.
    pub async fn management_revision(&self) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::management_revision)).await
    }

    /// Advances the revision for an actor-owned transition without a command
    /// receipt. Durable management commands use their atomic finalizers.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn advance_management_revision(&self) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store_write(
                vec!["profile:management-revision".into()],
                Store::advance_management_revision,
            )
        })
        .await
    }

    /// Reads a provider's durable last-known model catalog.
    /// B1 — Loom registry reads/writes (table-backed, run on the blocking pool).
    pub async fn loom_agent_types(
        &self,
    ) -> Result<Vec<haider_protocol::loom::LoomAgentType>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_agent_types())).await
    }

    pub async fn loom_agent_types_including_archived(
        &self,
    ) -> Result<Vec<haider_protocol::loom::LoomAgentType>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::loom_agent_types_including_archived)).await
    }

    pub async fn loom_workflows(
        &self,
    ) -> Result<Vec<haider_protocol::loom::LoomWorkflow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_workflows())).await
    }

    pub async fn loom_workflows_including_archived(
        &self,
    ) -> Result<Vec<haider_protocol::loom::LoomWorkflow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::loom_workflows_including_archived)).await
    }

    pub async fn loom_archived_entries(
        &self,
    ) -> Result<Vec<haider_protocol::loom::LoomRegistryEntryRef>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::loom_archived_entries)).await
    }

    pub async fn loom_workflow(
        &self,
        id: String,
    ) -> Result<Option<haider_protocol::loom::LoomWorkflow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_workflow(&id))).await
    }

    pub async fn loom_workflow_revision(
        &self,
        id: String,
        template_digest: String,
    ) -> Result<Option<haider_protocol::loom::LoomWorkflow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_workflow_revision(&id, &template_digest))
        })
        .await
    }

    pub async fn loom_workflow_registered_revision(
        &self,
        id: String,
        rev: u32,
        digest: String,
    ) -> Result<Option<haider_protocol::loom::LoomWorkflow>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_workflow_registered_revision(&id, rev, &digest))
        })
        .await
    }

    pub async fn loom_agent_type(
        &self,
        id: String,
    ) -> Result<Option<haider_protocol::loom::LoomAgentType>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_agent_type(&id))).await
    }

    pub async fn loom_agent_type_revision(
        &self,
        id: String,
        rev: u32,
        digest: String,
    ) -> Result<Option<haider_protocol::loom::LoomAgentType>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_agent_type_revision(&id, rev, &digest))
        })
        .await
    }

    /// Compatibility create/idempotency helper. Existing changed content is
    /// refused; revisions must use the CAS variant.
    pub async fn loom_register_agent_type(
        &self,
        record: haider_protocol::loom::LoomAgentType,
    ) -> Result<haider_protocol::loom::LoomRegistration, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_register_agent_type(&record)))
            .await
    }

    /// Compatibility create/idempotency helper. Existing changed content is
    /// refused; revisions must use the CAS variant.
    pub async fn loom_register_agent_type_with_install(
        &self,
        record: haider_protocol::loom::LoomAgentType,
    ) -> Result<haider_store::LoomAgentTypeRegistration, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_register_agent_type_with_install(&record))
        })
        .await
    }

    pub async fn loom_register_agent_type_with_install_cas(
        &self,
        record: haider_protocol::loom::LoomAgentType,
        expected: haider_protocol::loom::LoomRevisionExpectation,
    ) -> Result<
        haider_store::LoomRegistryMutation<haider_store::LoomAgentTypeRegistration>,
        HaiderError,
    > {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.loom_register_agent_type_with_install_cas(&record, &expected)
            })
        })
        .await
    }

    pub async fn typed_agent_install_jobs(
        &self,
        job_id: Option<String>,
        agent_type_id: Option<String>,
    ) -> Result<Vec<haider_protocol::typed_agent::TypedAgentInstallJob>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.typed_agent_install_jobs(job_id.as_deref(), agent_type_id.as_deref())
            })
        })
        .await
    }

    pub async fn typed_agent_install_items(
        &self,
        job_id: Option<String>,
        agent_type_id: Option<String>,
    ) -> Result<Vec<haider_protocol::typed_agent::TypedAgentInstallItem>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.typed_agent_install_items(job_id.as_deref(), agent_type_id.as_deref())
            })
        })
        .await
    }

    pub async fn typed_agent_install_status(
        &self,
        job_id: Option<String>,
        agent_type_id: Option<String>,
    ) -> Result<haider_store::TypedAgentInstallSnapshot, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.typed_agent_install_status(job_id.as_deref(), agent_type_id.as_deref())
            })
        })
        .await
    }

    pub async fn typed_agent_install_retry(
        &self,
        job_id: String,
    ) -> Result<haider_store::TypedAgentInstallRetryResult, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.typed_agent_install_retry(&job_id)))
            .await
    }

    pub async fn typed_agent_install_cancel(
        &self,
        install_job_id: String,
    ) -> Result<haider_store::TypedAgentInstallCancelResult, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.typed_agent_install_cancel(&install_job_id))
        })
        .await
    }

    pub async fn typed_agent_install_watch(
        &self,
        job_id: String,
        after_cursor: u64,
    ) -> Result<haider_store::TypedAgentInstallWatchResult, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.typed_agent_install_watch(&job_id, after_cursor))
        })
        .await
    }

    pub async fn typed_agent_install_compare_and_swap(
        &self,
        update: TypedAgentInstallCas,
    ) -> Result<haider_protocol::typed_agent::TypedAgentInstallJob, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.typed_agent_install_compare_and_swap(&update))
        })
        .await
    }

    /// Compatibility create/idempotency helper. Existing changed content is
    /// refused; revisions must use the CAS variant.
    pub async fn loom_register_workflow(
        &self,
        source: String,
    ) -> Result<haider_protocol::loom::LoomRegistration, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.loom_register_workflow(&source))).await
    }

    pub async fn loom_register_workflow_cas(
        &self,
        source: String,
        expected: haider_protocol::loom::LoomRevisionExpectation,
    ) -> Result<
        haider_store::LoomRegistryMutation<haider_protocol::loom::LoomRegistration>,
        HaiderError,
    > {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_register_workflow_cas(&source, &expected))
        })
        .await
    }

    pub async fn loom_set_archived(
        &self,
        kind: haider_protocol::loom::LoomRegistryEntryKind,
        id: String,
        archived: bool,
        expected: haider_protocol::loom::LoomRevisionExpectation,
    ) -> Result<haider_store::LoomArchiveResult, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_set_archived(kind, &id, archived, &expected))
        })
        .await
    }

    pub async fn loom_registry_snapshot(
        &self,
    ) -> Result<haider_protocol::loom::LoomRegistrySnapshot, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::loom_registry_snapshot)).await
    }

    pub async fn loom_registry_head(&self) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::loom_registry_head)).await
    }

    pub async fn loom_registry_watch_page(
        &self,
        after_cursor: u64,
        through_cursor: u64,
    ) -> Result<haider_store::LoomRegistryWatchPage, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.loom_registry_watch_page(after_cursor, through_cursor))
        })
        .await
    }

    pub async fn pending_account_catalog_updates(&self) -> Result<Vec<String>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::pending_account_catalog_updates)).await
    }

    pub async fn pending_account_catalog_refreshes(&self) -> Result<Vec<String>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::pending_account_catalog_refreshes)).await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn set_account_catalog_update_pending(
        &self,
        scope: String,
        pending: bool,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.set_account_catalog_update_pending(&scope, pending))
        })
        .await
    }

    /// Synchronous persistence port for the account actor's synchronous
    /// descriptor/registry stores. The fence commits before either file changes.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub fn begin_account_lifecycle_change_blocking(&self, scope: &str) -> Result<(), HaiderError> {
        self.owner
            .with_store(|store| store.begin_account_lifecycle_change(scope))
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub fn begin_account_lifecycle_change_with_state_blocking(
        &self,
        scope: &str,
        account_state: Option<&str>,
        provider_state: Option<&str>,
    ) -> Result<(), HaiderError> {
        self.owner.with_store(|store| {
            store.begin_account_lifecycle_change_with_state(scope, account_state, provider_state)
        })
    }

    /// Synchronous account persistence port for an explicit intake retry.
    pub fn pending_account_lifecycle_change_states_blocking(
        &self,
    ) -> Result<Vec<haider_store::AccountLifecycleChangeState>, HaiderError> {
        self.owner
            .with_store(Store::pending_account_lifecycle_change_states)
    }

    pub async fn pending_account_lifecycle_change_states(
        &self,
    ) -> Result<Vec<haider_store::AccountLifecycleChangeState>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::pending_account_lifecycle_change_states)).await
    }

    pub async fn pending_account_lifecycle_changes(
        &self,
    ) -> Result<Vec<(String, u64)>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::pending_account_lifecycle_changes)).await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn complete_account_lifecycle_change(
        &self,
        scope: String,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.complete_account_lifecycle_change(&scope))
        })
        .await
    }

    pub async fn provider_models(
        &self,
        provider: String,
    ) -> Result<Option<haider_store::CachedModels>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.provider_models(&provider))).await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn prune_provider_model_caches(
        &self,
        keep_account_keys: Vec<String>,
        authenticated_providers: Vec<String>,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.prune_provider_model_caches(&keep_account_keys, &authenticated_providers)
            })
        })
        .await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn delete_provider_models(&self, provider: String) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.delete_provider_models(&provider)))
            .await
    }

    /// Replaces a provider's durable last-known model catalog.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn put_provider_models(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.put_provider_models(&provider, &models_json, etag.as_deref(), fetched_at_ms)
            })
        })
        .await
    }

    /// Atomically replaces a provider catalog and advances the management
    /// revision for publication.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn put_provider_models_and_advance_management_revision(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.put_provider_models_and_advance_management_revision(
                    &provider,
                    &models_json,
                    etag.as_deref(),
                    fetched_at_ms,
                )
            })
        })
        .await
    }

    /// Idempotently repairs a committed pre-v6 management receipt that has no
    /// final revision yet.
    #[allow(
        clippy::disallowed_methods,
        reason = "Blocking-pool adapter delegates to its defining SQLite store; daemon callers use the lifecycle wrapper."
    )]
    pub async fn ensure_committed_management_revision(
        &self,
        command_id: String,
        method: String,
    ) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_account_revision_write(|store| {
                store.ensure_committed_management_revision(&command_id, &method)
            })
        })
        .await
    }

    /// Conditionally commits aggregate `Idle` after a transactional durable
    /// quiescence check.
    pub async fn settle_session_idle(
        &self,
        envelope: RawEnvelope,
    ) -> Result<Option<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                let mut envelope = envelope;
                if store.settle_session_idle(&mut envelope)? {
                    Ok(Some(envelope))
                } else {
                    Ok(None)
                }
            })
        })
        .await
    }

    /// Blocking-pool adapter for the live-worker transition gate. Unlike the
    /// general startup/test append seam, this validates terminal/Cancelling
    /// truth in the same SQLite transaction that appends the batch.
    pub async fn append_worker(
        &self,
        envelopes: Vec<RawEnvelope>,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                let mut envelopes = envelopes;
                store.append_worker_owned(&mut envelopes)?;
                Ok(envelopes)
            })
        })
        .await
    }

    /// Commits multiple logical actor appends with one SQLite durability flush.
    ///
    /// The nested results preserve each request's semantic success or failure;
    /// no successful result is returned until the shared outer transaction has
    /// committed.
    pub async fn append_group(
        &self,
        batches: Vec<AppendGroupBatch>,
    ) -> Result<Vec<Result<Vec<RawEnvelope>, HaiderError>>, HaiderError> {
        self.commit_group(batches.into_iter().map(CommitGroupBatch::Append).collect())
            .await
            .map(|outcomes| {
                outcomes
                    .into_iter()
                    .map(|outcome| {
                        outcome.and_then(|outcome| match outcome {
                            CommitGroupOutcome::Append(envelopes) => Ok(envelopes),
                            CommitGroupOutcome::CreateSession(_)
                            | CommitGroupOutcome::AcceptTurn(_)
                            | CommitGroupOutcome::HookAcks => Err(commit_group_shape_error()),
                        })
                    })
                    .collect()
            })
    }

    /// Commits a mixed profile-global group while preserving each logical
    /// request's original atomicity and result boundary.
    pub async fn commit_group(
        &self,
        batches: Vec<CommitGroupBatch>,
    ) -> Result<Vec<Result<CommitGroupOutcome, HaiderError>>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let mut failed_write_ids = Vec::new();
        let trace_transactions = if crate::turn_trace_enabled() {
            batches
                .iter()
                .filter_map(|batch| match batch {
                    CommitGroupBatch::Append(batch) => {
                        let trace = crate::turn_trace_for_envelopes(&batch.envelopes)?;
                        let event = batch.envelopes.first()?;
                        let txn_ordinal = trace.txn_ordinal_for(event.event_id.as_str());
                        let started = trace.now_us_from_accept();
                        Some((trace, txn_ordinal, started))
                    }
                    CommitGroupBatch::CreateSession { .. }
                    | CommitGroupBatch::AcceptTurn { .. }
                    | CommitGroupBatch::HookAcks(_) => None,
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for batch in &batches {
            match batch {
                CommitGroupBatch::Append(batch) => failed_write_ids.extend(
                    batch
                        .envelopes
                        .iter()
                        .map(|envelope| envelope.event_id.as_str().to_owned()),
                ),
                CommitGroupBatch::CreateSession { command, .. } => {
                    failed_write_ids.push(command.command_id.clone());
                }
                CommitGroupBatch::AcceptTurn { command, .. } => {
                    failed_write_ids.push(command.command_id.clone());
                }
                CommitGroupBatch::HookAcks(_) => {}
            }
        }
        let result = run_blocking(move || {
            #[cfg(test)]
            if batches.iter().any(|batch| {
                matches!(
                    batch,
                    CommitGroupBatch::Append(batch) if !batch.validate_worker_transitions
                )
            }) && let Some(error) = owner
                .injected_append_error
                .lock()
                .map_err(|_| owner_lock_error())?
                .take()
            {
                return Err(error);
            }
            owner.with_store(|store| {
                let mut batches = batches
                    .into_iter()
                    .map(|batch| match batch {
                        CommitGroupBatch::Append(batch) => {
                            JournalCommitBatch::Append(JournalAppendBatch {
                                envelopes: batch.envelopes,
                                validate_worker_transitions: batch.validate_worker_transitions,
                            })
                        }
                        CommitGroupBatch::CreateSession {
                            command,
                            interaction_mode,
                            account_alias,
                            workspace_allocation,
                            inherited_route,
                        } => JournalCommitBatch::CreateSession {
                            command,
                            interaction_mode,
                            account_alias,
                            workspace_allocation,
                            inherited_route,
                        },
                        CommitGroupBatch::AcceptTurn {
                            command,
                            peer_message,
                            auto_title,
                            validate_headless,
                        } => JournalCommitBatch::AcceptTurn {
                            command,
                            peer_message,
                            auto_title,
                            validate_headless,
                        },
                        CommitGroupBatch::HookAcks(acks) => JournalCommitBatch::HookAcks(acks),
                    })
                    .collect::<Vec<_>>();
                let outcomes = store.commit_group(&mut batches)?;
                for (trace, txn_ordinal, started) in &trace_transactions {
                    trace.emit(
                        "journal_transaction",
                        0,
                        *txn_ordinal,
                        *started,
                        trace.now_us_from_accept(),
                    );
                }
                Ok(batches
                    .into_iter()
                    .zip(outcomes)
                    .map(|(batch, outcome)| {
                        outcome.and_then(|outcome| match (batch, outcome) {
                            (
                                JournalCommitBatch::Append(batch),
                                JournalCommitOutcome::Append(_),
                            ) => Ok(CommitGroupOutcome::Append(batch.envelopes)),
                            (
                                JournalCommitBatch::CreateSession { .. },
                                JournalCommitOutcome::CreateSession(outcome),
                            ) => Ok(CommitGroupOutcome::CreateSession(outcome)),
                            (
                                JournalCommitBatch::AcceptTurn { .. },
                                JournalCommitOutcome::AcceptTurn(outcome),
                            ) => Ok(CommitGroupOutcome::AcceptTurn(outcome)),
                            (JournalCommitBatch::HookAcks(_), JournalCommitOutcome::HookAcks) => {
                                Ok(CommitGroupOutcome::HookAcks)
                            }
                            _ => Err(commit_group_shape_error()),
                        })
                    })
                    .collect())
            })
        })
        .await;
        if let Err(error) = &result {
            self.owner.note_failed_write(error, failed_write_ids);
        }
        result
    }

    pub async fn claim_context_compaction_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<ContextCompactionClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.claim_context_compaction_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn finalize_context_compaction_receipt(
        &self,
        command_id: String,
        response: ContextCompactionReceiptResponse,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_context_compaction_receipt(&command_id, &response)
            })
        })
        .await
    }

    pub async fn monitor_control_receipt(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<serde_json::Value>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.monitor_control_receipt(&command_id, &method, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn claim_monitor_control_receipt(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
    ) -> Result<MonitorControlClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.claim_monitor_control_receipt(
                    &command_id,
                    &method,
                    &request_digest,
                    &request_json,
                )
            })
        })
        .await
    }

    pub async fn finalize_monitor_control_receipt(
        &self,
        command_id: String,
        session_id: SessionId,
        accepted_seq: u64,
        response: serde_json::Value,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_monitor_control_receipt(
                    &command_id,
                    &session_id,
                    accepted_seq,
                    &response,
                )
            })
        })
        .await
    }

    pub async fn subagent_stop_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<serde_json::Value>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.subagent_stop_receipt(&command_id, &request_digest, &request_json)
            })
        })
        .await
    }

    pub async fn claim_subagent_stop_receipt(
        &self,
        command_id: String,
        worker_generation: u64,
        request_digest: String,
        request_json: String,
    ) -> Result<SubagentStopClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.claim_subagent_stop_receipt(
                    &command_id,
                    worker_generation,
                    &request_digest,
                    &request_json,
                )
            })
        })
        .await
    }

    pub async fn finalize_subagent_stop_receipt(
        &self,
        command_id: String,
        session_id: SessionId,
        request_digest: String,
        request_json: String,
        response: serde_json::Value,
    ) -> Result<serde_json::Value, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_subagent_stop_receipt(
                    &command_id,
                    &session_id,
                    &request_digest,
                    &request_json,
                    &response,
                )
            })
        })
        .await
    }

    pub async fn stop_operation_receipt(
        &self,
        command_id: String,
        digest: String,
        json: String,
    ) -> Result<Option<serde_json::Value>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.stop_operation_receipt(&command_id, &digest, &json))
        })
        .await
    }

    pub async fn claim_stop_operation(
        &self,
        command_id: String,
        generation: u64,
        digest: String,
        json: String,
        intent: serde_json::Value,
    ) -> Result<StopOperationClaim, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.claim_stop_operation(&command_id, generation, &digest, &json, &intent)
            })
        })
        .await
    }

    pub async fn finalize_stop_operation(
        &self,
        command_id: String,
        session: SessionId,
        digest: String,
        json: String,
        response: serde_json::Value,
    ) -> Result<serde_json::Value, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.finalize_stop_operation(&command_id, &session, &digest, &json, &response)
            })
        })
        .await
    }

    /// Reads one true-weight-budgeted replay page (`Store::read_page` law:
    /// retained rows stop at the budget, but a non-empty result always
    /// contains at least one envelope).
    ///
    /// Additive daemon seam rather than part of [`StoreHandle`]: only the
    /// session hub's replay pipeline pages by transient bytes.
    pub async fn read_page(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        max_envelopes: usize,
        byte_budget: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        self.read_page_for(
            haider_platform::phase_trace::StoreReadCaller::Unattributed,
            session_id,
            since_seq,
            max_envelopes,
            byte_budget,
        )
        .await
    }

    pub async fn read_page_for(
        &self,
        caller: haider_platform::phase_trace::StoreReadCaller,
        session_id: &SessionId,
        since_seq: u64,
        max_envelopes: usize,
        byte_budget: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_page_for(caller, &session_id, since_seq, max_envelopes, byte_budget)
            })
        })
        .await
    }

    /// Atomically resolves a durable menu and appends its authoritative event.
    ///
    /// This is an additive daemon seam rather than part of [`StoreHandle`]:
    /// ordinary harness appends do not carry compare-and-set coordinates.
    pub async fn resolve_menu(
        &self,
        command: MenuResolutionCommand,
    ) -> Result<MenuResolutionOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.resolve_menu(&command))).await
    }

    /// Applies one receipt-backed hook trust mutation on the blocking pool.
    pub async fn apply_hook_trust_command(
        &self,
        command: HookTrustCommand,
    ) -> Result<HookTrustChange, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.apply_hook_trust_command(&command)))
            .await
    }

    /// Reads committed hook trust mutations in durable commit order.
    pub async fn hook_trust_changes(&self) -> Result<Vec<HookTrustChange>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::hook_trust_changes)).await
    }

    /// Loads durable hook-dispatch work left by committed journal appends.
    pub async fn pending_hook_dispatches(
        &self,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            let envelopes = owner.with_store(|store| store.pending_hook_dispatches(limit))?;
            owner
                .hook_dispatch_decode_count
                .fetch_add(envelopes.len() as u64, Ordering::Relaxed);
            Ok(envelopes)
        })
        .await
    }

    /// Loads one count- and true-weight-bounded page of durable hook work.
    pub async fn pending_hook_dispatches_bounded(
        &self,
        limit: usize,
        byte_budget: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            let envelopes = owner
                .with_store(|store| store.pending_hook_dispatches_bounded(limit, byte_budget))?;
            owner
                .hook_dispatch_decode_count
                .fetch_add(envelopes.len() as u64, Ordering::Relaxed);
            Ok(envelopes)
        })
        .await
    }

    /// Loads a session's metadata-only hook-outbox page after one sequence.
    pub async fn pending_hook_dispatch_metadata_bounded(
        &self,
        session_id: &SessionId,
        after_seq: u64,
        limit: usize,
        byte_budget: usize,
    ) -> Result<Vec<haider_store::PendingHookDispatchMetadata>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.pending_hook_dispatch_metadata_bounded(
                    &session_id,
                    after_seq,
                    limit,
                    byte_budget,
                )
            })
        })
        .await
    }

    /// Lists sessions with durable hook-dispatch work without reading event
    /// envelope bytes.
    pub async fn pending_hook_dispatch_session_ids(&self) -> Result<Vec<SessionId>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.pending_hook_dispatch_session_ids()))
            .await
    }

    /// Decodes one exact envelope only while its hook-outbox row is pending.
    pub async fn pending_hook_dispatch_envelope(
        &self,
        session_id: &SessionId,
        seq: u64,
    ) -> Result<Option<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            let envelope =
                owner.with_store(|store| store.pending_hook_dispatch_envelope(&session_id, seq))?;
            if envelope.is_some() {
                owner
                    .hook_dispatch_decode_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            Ok(envelope)
        })
        .await
    }

    /// Number of hook-outbox envelopes decoded through this store handle.
    /// This is intentionally an observation seam for regression and peak-RSS
    /// verification; it does not affect dispatch behavior.
    pub fn hook_dispatch_decode_count(&self) -> u64 {
        self.owner
            .hook_dispatch_decode_count
            .load(Ordering::Relaxed)
    }

    /// Reports whether one session still has committed hook work in its
    /// durable outbox.
    pub async fn has_pending_hook_dispatches(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.has_pending_hook_dispatches(&session_id))
        })
        .await
    }

    /// Reports whether any committed hook work remains in the durable
    /// outbox, without loading an envelope body.
    pub async fn has_any_pending_hook_dispatches(&self) -> Result<bool, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.has_any_pending_hook_dispatches()))
            .await
    }

    /// Idempotently acknowledges one committed hook-dispatch outbox row.
    pub async fn complete_hook_dispatch(
        &self,
        session_id: &SessionId,
        seq: u64,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.complete_hook_dispatch(&session_id, seq))
        })
        .await
    }

    /// Idempotently acknowledges one drain cycle's hook-dispatch outbox rows
    /// in a single durable transaction.
    pub async fn complete_hook_dispatches(
        &self,
        acks: Vec<(SessionId, u64)>,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.complete_hook_dispatches(&acks))).await
    }

    /// Releases SQLite heap retained by boot scans without lowering the
    /// connection's cache-size ceiling or flushing prepared statements.
    ///
    /// `with_store` holds the shared owner mutex for the complete operation;
    /// [`Store::release_memory`] then holds the connection mutex. No store
    /// operation, transaction, or statement can overlap the release.
    pub async fn release_memory(&self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::release_memory)).await
    }

    /// Checkpoints committed WAL pages before orderly close.
    ///
    /// W3b1 daemon seam: the R17 drain barrier flushes before removing the
    /// socket and closing the store. Under the default `NORMAL` policy an OS
    /// crash can lose the most recent checkpoint window; this orderly flush
    /// persists committed WAL pages and shrinks the successor's replay.
    pub async fn flush(&self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(Store::flush)).await
    }

    /// Closes the SQLite connection and releases the profile lock off runtime
    /// workers. All clones share the close state; calls after close fail.
    pub async fn close(self) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner
                .take_store()?
                .map_or(Ok(()), haider_store::Store::close)
        })
        .await
    }

    /// Durably stores artifact bytes on the blocking pool.
    pub async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.put(&bytes))).await
    }

    /// Durably stores a sensitive artifact allocation and scrubs the reused
    /// decoder storage as soon as the blocking write finishes.
    pub async fn put_zeroizing(
        &self,
        bytes: zeroize::Zeroizing<Vec<u8>>,
    ) -> Result<ArtifactRef, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.put(&bytes))).await
    }

    /// Durably stores one artifact-reference group with a single trailing
    /// full device-cache flush on platforms that distinguish it.
    pub async fn put_batch(&self, blobs: Vec<Vec<u8>>) -> Result<Vec<ArtifactRef>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.put_batch(&blobs))).await
    }

    /// Durably streams an artifact file on the blocking pool.
    pub async fn put_file(&self, path: std::path::PathBuf) -> Result<ArtifactRef, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.put_file(&path))).await
    }

    /// Streaming CAS disk work owns no SQLite lock, but failures must still
    /// update the same write-health latch as ordinary artifact puts.
    pub fn note_cas_write_error(&self, error: &HaiderError) {
        self.owner.note_failed_write(error, Vec::new());
    }

    /// Creates an unpublished streaming sink; chunk writes own no store lock.
    pub async fn begin_cas_put(
        &self,
        expected_len: u64,
    ) -> Result<haider_store::CasUpload, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.cas().begin_put(expected_len))).await
    }

    /// Opens a verified seekable CAS reader without retaining the blob in RAM.
    /// Verification and subsequent reads do not hold the SQLite store lock.
    pub async fn open_cas_reader(
        &self,
        artifact: &ArtifactRef,
    ) -> Result<std::fs::File, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let artifact = artifact.clone();
        run_blocking(move || {
            let cas = owner.with_store(|store| Ok(store.cas().clone()))?;
            cas.open_verified(&artifact)
        })
        .await
    }

    /// Validates, bounds, and durably stores one PNG/JPEG on the blocking
    /// pool, returning only ref metadata to the caller.
    pub async fn put_image(
        &self,
        bytes: Vec<u8>,
        media_type: String,
    ) -> Result<haider_protocol::tool::ImageBlockRef, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| haider_store::Cas::put_image(store, bytes, &media_type))
        })
        .await
    }

    /// Reads and verifies an artifact on the blocking pool.
    pub async fn get(&self, artifact: &ArtifactRef) -> Result<Vec<u8>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let artifact = artifact.clone();
        run_blocking(move || owner.with_store(|store| store.get(&artifact))).await
    }

    /// Reads and verifies an artifact while enforcing the bound before a
    /// file-backed CAS allocates its result buffer.
    pub async fn get_bounded(
        &self,
        artifact: &ArtifactRef,
        max_bytes: u64,
    ) -> Result<Vec<u8>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let artifact = artifact.clone();
        run_blocking(move || owner.with_store(|store| store.get_bounded(&artifact, max_bytes)))
            .await
    }

    /// Verifies an artifact on the blocking pool.
    pub async fn verify(&self, artifact: &ArtifactRef) -> Result<bool, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let artifact = artifact.clone();
        run_blocking(move || owner.with_store(|store| Ok(store.verify(&artifact)))).await
    }

    pub async fn list_checkpoints(
        &self,
        session_id: SessionId,
        branch_id: Option<BranchId>,
        cursor: Option<CheckpointCursor>,
        limit: u16,
    ) -> Result<CheckpointListPage, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.list_checkpoints(&session_id, branch_id.as_ref(), cursor.as_ref(), limit)
            })
        })
        .await
    }

    pub async fn checkpoint(
        &self,
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    ) -> Result<Option<CheckpointRecorded>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.checkpoint(&session_id, &checkpoint_id))
        })
        .await
    }

    pub async fn checkpoints_for_run(
        &self,
        session_id: SessionId,
        branch_id: Option<BranchId>,
        run_id: RunId,
    ) -> Result<Vec<CheckpointRecorded>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.checkpoints_for_run(&session_id, branch_id.as_ref(), &run_id)
            })
        })
        .await
    }

    pub async fn checkpoint_command_receipt(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
    ) -> Result<Option<haider_protocol::checkpoint::CheckpointMutationReceipt>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| {
                store.checkpoint_command_receipt(
                    &command_id,
                    &method,
                    &request_digest,
                    &request_json,
                )
            })
        })
        .await
    }

    pub async fn commit_checkpoint_command(
        &self,
        command: CheckpointCommitCommand,
    ) -> Result<CheckpointCommitOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store_write(vec![command.command_id.clone()], |store| {
                store.commit_checkpoint_command(command)
            })
        })
        .await
    }

    pub async fn persist_provider_view(
        &self,
        session_id: SessionId,
        ledger: ProviderViewLedgerV1,
        blobs: Vec<ProviderViewBlobV1>,
    ) -> Result<ProviderViewLedgerV1, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.persist_provider_view(&session_id, ledger, blobs))
        })
        .await
    }

    pub async fn persist_provider_view_and_append_owned(
        &self,
        request: ProviderViewAppendRequest,
    ) -> Result<ProviderViewAppendOutcome, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let trace_transaction = if crate::turn_trace_enabled() {
            request.envelopes.first().and_then(|event| {
                let trace = crate::turn_trace_for_envelopes(&request.envelopes)?;
                let txn_ordinal = trace.txn_ordinal_for(event.event_id.as_str());
                let started = trace.now_us_from_accept();
                Some((trace, txn_ordinal, started))
            })
        } else {
            None
        };
        let failed_write_ids = request
            .envelopes
            .iter()
            .map(|envelope| envelope.event_id.as_str().to_owned())
            .collect::<Vec<_>>();
        let result = run_blocking(move || {
            let ProviderViewAppendRequest {
                session_id,
                ledger,
                blobs,
                attempt_ordinal,
                mut envelopes,
            } = request;
            let outcome = owner.with_store(|store| {
                let ledger = store.persist_provider_view_and_append_owned(
                    &session_id,
                    ledger,
                    blobs,
                    attempt_ordinal,
                    &mut envelopes,
                )?;
                Ok(ProviderViewAppendOutcome {
                    ledger,
                    envelopes: envelopes.into(),
                })
            });
            if outcome.is_ok()
                && let Some((trace, txn_ordinal, started)) = &trace_transaction
            {
                trace.emit(
                    "journal_transaction",
                    0,
                    *txn_ordinal,
                    *started,
                    trace.now_us_from_accept(),
                );
            }
            outcome
        })
        .await;
        match result {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                self.owner.note_failed_write(&error, failed_write_ids);
                Err(error)
            }
        }
    }

    pub async fn verify_provider_view(
        &self,
        ledger: ProviderViewLedgerV1,
    ) -> Result<(), HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || owner.with_store(|store| store.verify_provider_view(&ledger))).await
    }

    pub async fn read_provider_view_block(
        &self,
        ledger: ProviderViewLedgerV1,
        block: ProviderViewBlockRefV1,
    ) -> Result<Vec<u8>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.read_provider_view_block(&ledger, &block))
        })
        .await
    }

    pub async fn sweep_expired_provider_views(
        &self,
        through_ms: u64,
    ) -> Result<usize, HaiderError> {
        let owner = Arc::clone(&self.owner);
        run_blocking(move || {
            owner.with_store(|store| store.sweep_expired_provider_views(through_ms))
        })
        .await
    }
}

#[async_trait]
impl StoreHandle for SqliteStoreHandle {
    async fn append(&self, envelopes: &mut [RawEnvelope]) -> Result<CommittedRange, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let failed_write_ids = envelopes
            .iter()
            .map(|envelope| envelope.event_id.as_str().to_owned())
            .collect::<Vec<_>>();
        let mut owned = envelopes.to_vec();
        let result = run_blocking(move || {
            #[cfg(test)]
            if let Some(error) = owner
                .injected_append_error
                .lock()
                .map_err(|_| owner_lock_error())?
                .take()
            {
                return Err(error);
            }
            owner.with_store(|store| {
                let range = store.append(&mut owned)?;
                Ok((range, owned))
            })
        })
        .await;
        let (range, committed) = match result {
            Ok(committed) => committed,
            Err(error) => {
                self.owner.note_failed_write(&error, failed_write_ids);
                return Err(error);
            }
        };

        envelopes.clone_from_slice(&committed);
        Ok(CommittedRange {
            first_seq: range.first_seq,
            last_seq: range.last_seq,
        })
    }

    async fn append_owned(
        &self,
        mut envelopes: Vec<RawEnvelope>,
    ) -> Result<Arc<[RawEnvelope]>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let failed_write_ids = envelopes
            .iter()
            .map(|envelope| envelope.event_id.as_str().to_owned())
            .collect::<Vec<_>>();
        let result = run_blocking(move || {
            #[cfg(test)]
            if let Some(error) = owner
                .injected_append_error
                .lock()
                .map_err(|_| owner_lock_error())?
                .take()
            {
                return Err(error);
            }
            owner.with_store(|store| {
                store.append_owned(&mut envelopes)?;
                Ok(envelopes)
            })
        })
        .await;
        match result {
            Ok(envelopes) => Ok(envelopes.into()),
            Err(error) => {
                self.owner.note_failed_write(&error, failed_write_ids);
                Err(error)
            }
        }
    }

    async fn persist_context_economy(
        &self,
        session_id: &SessionId,
        economy: &haider_protocol::context::ContextEconomy,
    ) -> Result<(), HaiderError> {
        self.persist_context_economy(session_id.clone(), economy.clone())
            .await
    }

    async fn read(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.read(&session_id, since_seq, limit)))
            .await
    }

    async fn read_for(
        &self,
        caller: haider_platform::phase_trace::StoreReadCaller,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| store.read_for(caller, &session_id, since_seq, limit))
        })
        .await
    }

    async fn read_reducer_page(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_reducer_page(&session_id, since_seq, limit, byte_budget, payload_kinds)
            })
        })
        .await
    }

    async fn read_reducer_page_for(
        &self,
        caller: haider_platform::phase_trace::StoreReadCaller,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_reducer_page_for(
                    caller,
                    &session_id,
                    since_seq,
                    limit,
                    byte_budget,
                    payload_kinds,
                )
            })
        })
        .await
    }

    async fn read_reducer_page_through_for(
        &self,
        caller: haider_platform::phase_trace::StoreReadCaller,
        session_id: &SessionId,
        since_seq: u64,
        through_seq: u64,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_reducer_page_through_for(
                    caller,
                    &session_id,
                    since_seq,
                    through_seq,
                    limit,
                    byte_budget,
                    payload_kinds,
                )
            })
        })
        .await
    }

    async fn read_reducer_page_with_boundary(
        &self,
        session_id: &SessionId,
        cursor: ReducerPageCursor,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<ReducerPage, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_reducer_page_with_boundary(
                    &session_id,
                    cursor,
                    limit,
                    byte_budget,
                    payload_kinds,
                )
            })
        })
        .await
    }

    async fn read_reducer_page_with_boundary_for(
        &self,
        caller: haider_platform::phase_trace::StoreReadCaller,
        session_id: &SessionId,
        cursor: ReducerPageCursor,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<ReducerPage, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || {
            owner.with_store(|store| {
                store.read_reducer_page_with_boundary_for(
                    caller,
                    &session_id,
                    cursor,
                    limit,
                    byte_budget,
                    payload_kinds,
                )
            })
        })
        .await
    }

    async fn latest_seq(&self, session_id: &SessionId) -> Result<u64, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        run_blocking(move || owner.with_store(|store| store.latest_seq(&session_id))).await
    }

    async fn projection_checkpoint(
        &self,
        session_id: &SessionId,
        projection: &str,
        timeline_key: &str,
    ) -> Result<Option<SessionProjectionCheckpoint>, HaiderError> {
        SqliteStoreHandle::projection_checkpoint(
            self,
            session_id,
            projection.to_owned(),
            timeline_key.to_owned(),
        )
        .await
    }

    async fn put_projection_checkpoint(
        &self,
        checkpoint: SessionProjectionCheckpoint,
    ) -> Result<(), HaiderError> {
        SqliteStoreHandle::put_projection_checkpoint(self, checkpoint).await
    }

    async fn persist_provider_view(
        &self,
        session_id: &SessionId,
        ledger: ProviderViewLedgerV1,
        blobs: Vec<ProviderViewBlobV1>,
    ) -> Result<ProviderViewLedgerV1, HaiderError> {
        SqliteStoreHandle::persist_provider_view(self, session_id.clone(), ledger, blobs).await
    }

    async fn persist_provider_view_and_append_owned(
        &self,
        request: ProviderViewAppendRequest,
    ) -> Result<ProviderViewAppendOutcome, HaiderError> {
        SqliteStoreHandle::persist_provider_view_and_append_owned(self, request).await
    }

    async fn verify_provider_view(&self, ledger: &ProviderViewLedgerV1) -> Result<(), HaiderError> {
        SqliteStoreHandle::verify_provider_view(self, ledger.clone()).await
    }

    async fn read_provider_view_block(
        &self,
        ledger: &ProviderViewLedgerV1,
        block: &ProviderViewBlockRefV1,
    ) -> Result<Vec<u8>, HaiderError> {
        SqliteStoreHandle::read_provider_view_block(self, ledger.clone(), block.clone()).await
    }

    async fn branch_lineage(
        &self,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
    ) -> Result<Vec<BranchDescriptor>, HaiderError> {
        let owner = Arc::clone(&self.owner);
        let session_id = session_id.clone();
        let branch_id = branch_id.cloned();
        run_blocking(move || {
            owner.with_store(|store| store.branch_lineage(&session_id, branch_id.as_ref()))
        })
        .await
    }
}

#[async_trait]
impl ArtifactReader for SqliteStoreHandle {
    async fn read_artifact(&self, artifact: &ArtifactRef) -> Result<Vec<u8>, HaiderError> {
        self.get(artifact).await
    }
}

/// The durable profile CAS is the production overflow sink for bounded tool
/// results. This bridge keeps `haider-tools` independent of the runtime crate.
#[async_trait]
impl CasSink for SqliteStoreHandle {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        SqliteStoreHandle::put(self, bytes.to_vec())
            .await
            .map_err(|error| haider_tools::ToolError::cas(error.message))
    }

    async fn put_owned(&mut self, bytes: Vec<u8>) -> ToolResult<ArtifactRef> {
        SqliteStoreHandle::put(self, bytes)
            .await
            .map_err(|error| haider_tools::ToolError::cas(error.message))
    }

    async fn put_batch(&mut self, blobs: &[Vec<u8>]) -> ToolResult<Vec<ArtifactRef>> {
        SqliteStoreHandle::put_batch(self, blobs.to_vec())
            .await
            .map_err(|error| haider_tools::ToolError::cas(error.message))
    }

    async fn put_file(&mut self, path: &std::path::Path) -> ToolResult<ArtifactRef> {
        SqliteStoreHandle::put_file(self, path.to_path_buf())
            .await
            .map_err(|error| haider_tools::ToolError::cas(error.message))
    }

    async fn put_image(
        &mut self,
        bytes: Vec<u8>,
        media_type: &str,
    ) -> ToolResult<haider_protocol::tool::ImageBlockRef> {
        SqliteStoreHandle::put_image(self, bytes, media_type.to_owned())
            .await
            .map_err(|error| haider_tools::ToolError::cas(error.message))
    }
}

impl StoreOwner {
    fn with_account_revision_write<T>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T, HaiderError>,
    ) -> Result<T, HaiderError> {
        self.with_store(|store| {
            // Advance under the same lock as revision reads, before the
            // operation, so failed attempts also refresh completed reads.
            self.account_revision_epoch.fetch_add(1, Ordering::Release);
            operation(store)
        })
    }

    fn with_store<T>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T, HaiderError>,
    ) -> Result<T, HaiderError> {
        let _phase =
            haider_platform::phase_trace::scope(haider_platform::phase_trace::Phase::StoreAccess);
        let lock_phase = haider_platform::phase_trace::store_wait_scope(
            haider_platform::phase_trace::Phase::StoreOwnerLockWait,
        );
        let store = self.store.lock().map_err(|_| owner_lock_error())?;
        drop(lock_phase);
        let store = store.as_ref().ok_or_else(closed_error)?;
        let _other = haider_platform::phase_trace::store_scope(
            haider_platform::phase_trace::Phase::StoreOther,
        );
        let result = operation(store);
        if let Err(error) = &result {
            self.note_failed_write(error, Vec::new());
        }
        result
    }

    /// Executes a profile mutation with a stable identifier that can be
    /// shown even when the direct caller drops its returned error. Journal
    /// append has its own batch-aware variant; profile mutations use this
    /// seam whenever the operation has no event envelope to name it.
    fn with_store_write<T>(
        &self,
        failed_write_ids: Vec<String>,
        operation: impl FnOnce(&Store) -> Result<T, HaiderError>,
    ) -> Result<T, HaiderError> {
        let _phase =
            haider_platform::phase_trace::scope(haider_platform::phase_trace::Phase::StoreJournal);
        #[cfg(test)]
        if let Some(error) = self
            .injected_profile_write_error
            .lock()
            .map_err(|_| owner_lock_error())?
            .take()
        {
            self.note_failed_write(&error, failed_write_ids);
            return Err(error);
        }
        let store = self.store.lock().map_err(|_| owner_lock_error())?;
        let store = store.as_ref().ok_or_else(closed_error)?;
        let result = operation(store);
        if let Err(error) = &result {
            self.note_failed_write(error, failed_write_ids);
        }
        result
    }

    fn note_failed_write(&self, error: &HaiderError, failed_write_ids: Vec<String>) {
        if !matches!(
            error.code,
            ErrorCode::StoreFull | ErrorCode::StoreReadOnly | ErrorCode::StoreUnavailable
        ) {
            return;
        }
        let reason = match error.code {
            ErrorCode::StoreFull => "profile disk is full",
            ErrorCode::StoreReadOnly => "profile filesystem is read-only",
            ErrorCode::StoreUnavailable => "profile storage is unavailable",
            _ => unreachable!(),
        };
        self.fault.send_modify(move |current| {
            let fault = current.get_or_insert_with(|| ProfileStoreFault {
                presentation: ErrorPresentation::new(
                    error.code.as_subcode(),
                    "Store unwritable",
                    format!(
                        "Store unwritable — {reason}. Free space or restore write access, then retry."
                    ),
                    ErrorScope::Profile,
                    [ErrorAction::Retry],
                ),
                failed_write_ids: Vec::new(),
            });
            for id in failed_write_ids {
                if fault.failed_write_ids.len() < 32 && !fault.failed_write_ids.contains(&id) {
                    fault.failed_write_ids.push(id);
                }
            }
            let detail = if fault.failed_write_ids.is_empty() {
                format!(
                    "Store unwritable — {reason}. Free space or restore write access, then retry."
                )
            } else {
                format!(
                    "Store unwritable — {reason}. Not committed: {}. Free space or restore write access, then retry.",
                    fault.failed_write_ids.join(", ")
                )
            };
            fault.presentation = ErrorPresentation::new(
                error.code.as_subcode(),
                "Store unwritable",
                detail,
                ErrorScope::Profile,
                [ErrorAction::Retry],
            );
        });
    }

    fn take_store(&self) -> Result<Option<Store>, HaiderError> {
        self.store
            .lock()
            .map(|mut store| store.take())
            .map_err(|_| owner_lock_error())
    }
}

fn owner_lock_error() -> HaiderError {
    HaiderError::new(
        ErrorCode::Internal,
        "SQLite store owner lock is poisoned",
        false,
    )
}

fn commit_group_shape_error() -> HaiderError {
    HaiderError::new(
        ErrorCode::Internal,
        "SQLite commit group returned a mismatched request outcome",
        false,
    )
}

fn closed_error() -> HaiderError {
    HaiderError::new(ErrorCode::Internal, "SQLite store handle is closed", false)
}

async fn run_blocking<T, F>(operation: F) -> Result<T, HaiderError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, HaiderError> + Send + 'static,
{
    let queued_at = Instant::now();
    tokio::task::spawn_blocking(move || {
        let queue_wait = queued_at.elapsed();
        let started_at = Instant::now();
        let result = operation();
        tracing::trace!(
            target: "haider.store",
            queue_wait_micros = queue_wait.as_micros(),
            operation_micros = started_at.elapsed().as_micros(),
            "store blocking operation completed"
        );
        result
    })
    .await
    .map_err(|error| {
        HaiderError::new(
            ErrorCode::Internal,
            format!("SQLite store blocking task failed: {error}"),
            false,
        )
    })?
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod error_wave_tests {
    use super::*;

    /// MUTATION CHECK: derive the startup bypass from table emptiness or lose
    /// either generation advance. Expected runtime failure: the reopened empty
    /// store reports a fresh proof, or one generation does not reach two.
    #[tokio::test]
    async fn schema_zero_proof_is_open_scoped_and_generations_still_advance() {
        let root = tempfile::tempdir().expect("profile");
        let first = SqliteStoreHandle::open(root.path())
            .await
            .expect("fresh store");
        assert!(first.schema_bootstrapped_from_zero());
        assert_eq!(first.worker_generation(), 1);
        assert_eq!(
            first
                .advance_daemon_generation()
                .await
                .expect("daemon generation"),
            1
        );
        first.close().await.expect("close fresh store");

        let reopened = SqliteStoreHandle::open(root.path())
            .await
            .expect("reopen empty store");
        assert!(
            !reopened.schema_bootstrapped_from_zero(),
            "an empty existing store must retain the complete recovery path"
        );
        assert_eq!(reopened.worker_generation(), 2);
        assert_eq!(
            reopened
                .advance_daemon_generation()
                .await
                .expect("second daemon generation"),
            2
        );
        reopened.close().await.expect("close reopened store");
    }

    /// E5a profile-level pin: this operation has no journal envelope, but a
    /// swallowed write error must still identify the durable write that was
    /// lost. Replacing `with_store_write` with `with_store` makes this fail.
    #[tokio::test]
    async fn e5a_swallowed_profile_write_surfaces_stable_lost_id() {
        let root = tempfile::tempdir().expect("profile");
        let handle = SqliteStoreHandle::open(root.path()).await.expect("store");
        let mut faults = handle.subscribe_profile_fault();
        *handle
            .owner
            .injected_profile_write_error
            .lock()
            .expect("inject lock") = Some(HaiderError::new(
            ErrorCode::StoreReadOnly,
            "injected SQLITE_READONLY outside the journal",
            true,
        ));

        // Simulates a profile-level `let _ = mutation(...)` call site.
        let _ = handle.advance_management_revision().await;
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, faults.changed())
            .await
            .expect("profile write fault must surface promptly")
            .expect("fault edge");
        let fault = faults.borrow().clone().expect("latched fault");
        assert_eq!(fault.presentation.subcode.as_str(), "store-read-only");
        assert_eq!(
            fault.failed_write_ids,
            vec!["profile:management-revision".to_owned()]
        );
        assert!(
            fault
                .presentation
                .detail
                .contains("profile:management-revision")
        );

        handle.probe_writable().await.expect("same store recovers");
        assert!(handle.profile_fault().is_none());
        handle.close().await.expect("close");
    }

    /// E5a mutation law: deleting `note_failed_write` from `with_store` or
    /// append makes the watch stay empty even though the caller deliberately
    /// swallows the returned mutation error.
    #[tokio::test]
    async fn e5a_swallowed_store_write_still_surfaces_and_names_failed_id() {
        let root = tempfile::tempdir().expect("profile");
        let handle = SqliteStoreHandle::open(root.path()).await.expect("store");
        let mut faults = handle.subscribe_profile_fault();
        *handle
            .owner
            .injected_append_error
            .lock()
            .expect("inject lock") = Some(HaiderError::new(
            ErrorCode::StoreFull,
            "injected SQLITE_FULL during append",
            true,
        ));
        let mut failed = [haider_protocol::envelope::EventEnvelope {
            schema_version: haider_protocol::envelope::SCHEMA_VERSION,
            event_id: haider_protocol::ids::EventId::new("event-e5a-not-committed"),
            seq: 0,
            session_id: SessionId::new("e5a-session"),
            branch_id: None,
            run_id: None,
            agent_id: None,
            device_id: haider_protocol::ids::DeviceId::new("e5a-device"),
            authority_epoch: 0,
            worker_generation: handle.worker_generation(),
            causation_id: None,
            correlation_id: None,
            committed_at_ms: 0,
            render: haider_protocol::envelope::RenderTargets {
                ui: true,
                durable: true,
                prompt: haider_protocol::envelope::PromptRender::Omit,
            },
            payload: serde_json::to_value(haider_protocol::EventPayload::IdleDecayed)
                .expect("payload")
                .into(),
        }];
        // Simulates the historical `let _ = append(...)` hole. Publication
        // must happen inside the shared store owner before the caller drops
        // the typed mutation error.
        let _ = StoreHandle::append(&handle, &mut failed).await;
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, faults.changed())
            .await
            .expect("journal write fault must surface promptly")
            .expect("fault edge");
        let fault = faults.borrow().clone().expect("latched fault");
        assert_eq!(fault.presentation.subcode.as_str(), "store-full");
        assert_eq!(
            fault.failed_write_ids,
            vec!["event-e5a-not-committed".to_owned()]
        );
        assert!(fault.presentation.detail.starts_with("Store unwritable"));

        handle.probe_writable().await.expect("same store recovers");
        assert!(
            handle.profile_fault().is_none(),
            "healthy write clears latch"
        );
        handle.close().await.expect("close");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod account_read_completion_tests {
    use super::*;
    use std::future::Future;
    use std::sync::Condvar;
    use std::task::{Context, Waker};

    #[derive(Clone, Copy)]
    enum Change {
        AddReplacement,
        LoginReplacement,
        AddReplay,
        LoginReplay,
        OtherAlias,
        RejectedIntake,
        Unchanged,
        LegacyAddRepair,
        LegacyLoginRepair,
        OtherAliasRepair,
        RepairReplay,
        RejectedRepair,
    }

    struct ReleaseWorker(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for ReleaseWorker {
        fn drop(&mut self) {
            let mut release = self.0.0.lock().unwrap_or_else(|error| error.into_inner());
            *release = true;
            self.0.1.notify_one();
        }
    }

    fn completed_meter_read_observes_intake(login: bool, other_alias: bool, reject: bool) {
        let root = tempfile::tempdir().expect("profile");
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let store = SqliteStoreHandle::open(root.path()).await.expect("store");
                let alias = CredentialAlias::new("completed-read-alias");
                let first = add(&store, "original", alias.as_str()).await;
                if reject {
                    store
                        .login_claim_receipt(
                            "pending".into(),
                            "pending".into(),
                            serde_json::json!({"physical_alias": alias}).to_string(),
                        )
                        .await
                        .expect("claim before pending read");
                }
                let gate = Arc::new((Mutex::new(false), Condvar::new()));
                let release = ReleaseWorker(gate.clone());
                let (entered, occupying) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    entered.send(()).expect("worker entered");
                    let mut ready = gate.0.lock().expect("gate");
                    while !*ready {
                        ready = gate.1.wait(ready).expect("wait");
                    }
                });
                occupying.await.expect("occupied");
                let mut read = Box::pin(store.account_meter_incarnation(&alias));
                let mut context = Context::from_waker(Waker::noop());
                assert!(read.as_mut().poll(&mut context).is_pending());
                let sentinel = tokio::task::spawn_blocking(|| ());
                drop(release);
                sentinel.await.expect("read completed");
                worker.await.expect("released");
                let target = if other_alias {
                    "other-alias"
                } else {
                    alias.as_str()
                };
                let request = if login {
                    serde_json::json!({"physical_alias": target})
                } else {
                    serde_json::json!({"alias": target})
                }
                .to_string();
                if login && !reject {
                    store
                        .login_claim_receipt("pending".into(), "pending".into(), request)
                        .await
                        .expect("claim login");
                } else if !reject {
                    store
                        .account_add_claim_receipt("pending".into(), "pending".into(), request)
                        .await
                        .expect("claim OAuth");
                }
                if reject {
                    store
                        .fail_login_receipt(
                            "pending".into(),
                            haider_store::LoginReceiptFailure {
                                code: "UNAUTHORIZED".into(),
                                message: "synthetic rejection".into(),
                            },
                        )
                        .await
                        .expect("reject");
                }
                let current = read.await.expect("completed read");
                if other_alias || reject {
                    assert_eq!(
                        current.expect("original incarnation remains").revision,
                        Some(first)
                    );
                } else {
                    assert!(
                        current.is_none(),
                        "completed stable read must observe the new pending intake"
                    );
                }
                store.close().await.expect("close");
            });
    }

    #[test]
    fn intake_meter_completed_read_observes_api_claim() {
        completed_meter_read_observes_intake(true, false, false);
    }

    #[test]
    fn intake_meter_completed_read_observes_oauth_claim() {
        completed_meter_read_observes_intake(false, false, false);
    }

    #[test]
    fn intake_meter_completed_read_preserves_other_alias() {
        completed_meter_read_observes_intake(false, true, false);
    }

    #[test]
    fn intake_meter_completed_read_preserves_rejected_login() {
        completed_meter_read_observes_intake(true, false, true);
    }

    fn descriptor(alias: &str) -> haider_protocol::credential::CredentialDescriptor {
        use haider_protocol::credential::{AuthMethod, CredentialDescriptor, CredentialStatus};
        CredentialDescriptor {
            credential_digest: None,
            incarnation: 0,
            alias: CredentialAlias::new(alias),
            provider: "fake-provider".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "synthetic@example.invalid".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        }
    }

    async fn add(store: &SqliteStoreHandle, command: &str, alias: &str) -> u64 {
        store
            .account_add_claim_receipt(command.into(), command.into(), "{}".into())
            .await
            .expect("claim synthetic add");
        store
            .finalize_account_add_receipt(
                command.into(),
                haider_store::AccountAddReceiptResponse {
                    descriptor: descriptor(alias),
                },
            )
            .await
            .expect("commit synthetic add")
    }

    async fn login(store: &SqliteStoreHandle, command: &str, alias: &str) -> u64 {
        store
            .login_claim_receipt(command.into(), command.into(), "{}".into())
            .await
            .expect("claim synthetic login");
        store
            .finalize_login_receipt(
                command.into(),
                haider_store::LoginReceiptResponse {
                    descriptor: descriptor(alias),
                },
            )
            .await
            .expect("commit synthetic login")
    }

    fn seed_legacy_profile(root: &Path, change: Change) -> u64 {
        let store = Store::open(root).expect("seed legacy fixture");
        let mut first = 0;
        if matches!(change, Change::OtherAliasRepair) {
            store
                .account_add_claim_receipt("original", "original", "{}")
                .expect("claim original");
            first = store
                .finalize_account_add_receipt(
                    "original",
                    &haider_store::AccountAddReceiptResponse {
                        descriptor: descriptor("completed-read-alias"),
                    },
                )
                .expect("commit original");
        }
        let alias = if matches!(change, Change::OtherAliasRepair) {
            "other-alias"
        } else {
            "completed-read-alias"
        };
        if matches!(change, Change::LegacyLoginRepair) {
            store
                .login_claim_receipt("legacy", "legacy", "{}")
                .expect("claim legacy login");
            store
                .finalize_login_receipt(
                    "legacy",
                    &haider_store::LoginReceiptResponse {
                        descriptor: descriptor(alias),
                    },
                )
                .expect("commit legacy login");
        } else {
            store
                .account_add_claim_receipt("legacy", "legacy", "{}")
                .expect("claim legacy add");
            store
                .finalize_account_add_receipt(
                    "legacy",
                    &haider_store::AccountAddReceiptResponse {
                        descriptor: descriptor(alias),
                    },
                )
                .expect("commit legacy add");
        }
        // Seed the documented pre-v6 receipt shape before opening the async
        // owner. Only this isolated synthetic profile is modified.
        let connection =
            rusqlite::Connection::open(store.database_path()).expect("fixture database");
        assert_eq!(
            connection
                .execute(
                    "UPDATE command_receipts SET final_revision = NULL WHERE command_id = 'legacy'",
                    [],
                )
                .expect("seed missing revision"),
            1
        );
        first
    }

    fn completed_read_observes(change: Change) {
        let root = tempfile::tempdir().expect("profile");
        let legacy = matches!(
            change,
            Change::LegacyAddRepair | Change::LegacyLoginRepair | Change::OtherAliasRepair
        );
        let seeded = legacy.then(|| seed_legacy_profile(root.path(), change));
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let store = SqliteStoreHandle::open(root.path()).await.expect("store");
                let alias = CredentialAlias::new("completed-read-alias");
                let first = if let Some(revision) = seeded {
                    revision
                } else if matches!(change, Change::LoginReplay) {
                    login(&store, "initial-login", alias.as_str()).await
                } else {
                    add(&store, "initial-add", alias.as_str()).await
                };
                let initial =
                    if matches!(change, Change::LegacyAddRepair | Change::LegacyLoginRepair) {
                        None
                    } else {
                        Some(first)
                    };
                assert_eq!(
                    store
                        .account_incarnation_revision(&alias)
                        .await
                        .expect("initial revision"),
                    initial
                );

                // A single blocking worker and a FIFO sentinel complete the
                // real SQLite read without polling its waiting caller.
                let gate = Arc::new((Mutex::new(false), Condvar::new()));
                let release = ReleaseWorker(gate.clone());
                let (entered, occupying) = tokio::sync::oneshot::channel();
                let worker_gate = gate.clone();
                let worker = tokio::task::spawn_blocking(move || {
                    entered.send(()).expect("worker entered");
                    let mut release = worker_gate.0.lock().expect("gate");
                    while !*release {
                        release = worker_gate.1.wait(release).expect("wait");
                    }
                });
                occupying.await.expect("worker occupied");
                let mut read = Box::pin(store.account_incarnation_revision(&alias));
                let mut context = Context::from_waker(Waker::noop());
                assert!(read.as_mut().poll(&mut context).is_pending());
                let sentinel = tokio::task::spawn_blocking(|| ());
                drop(release);
                sentinel.await.expect("read completed before sentinel");
                worker.await.expect("worker released");

                let expected = match change {
                    Change::AddReplacement => add(&store, "replacement-add", alias.as_str()).await,
                    Change::LoginReplacement => {
                        login(&store, "replacement-login", alias.as_str()).await
                    }
                    Change::AddReplay => {
                        let replay = store
                            .account_add_claim_receipt(
                                "initial-add".into(),
                                "initial-add".into(),
                                "{}".into(),
                            )
                            .await
                            .expect("replay add");
                        assert_eq!(
                            replay,
                            haider_store::AccountAddClaim::Committed(Box::new(
                                haider_store::AccountAddReceiptResponse {
                                    descriptor: descriptor(alias.as_str())
                                }
                            ),)
                        );
                        first
                    }
                    Change::LoginReplay => {
                        let replay = store
                            .login_claim_receipt(
                                "initial-login".into(),
                                "initial-login".into(),
                                "{}".into(),
                            )
                            .await
                            .expect("replay login");
                        assert_eq!(
                            replay,
                            haider_store::LoginClaim::Committed(Box::new(
                                haider_store::LoginReceiptResponse {
                                    descriptor: descriptor(alias.as_str())
                                }
                            ),)
                        );
                        first
                    }
                    Change::OtherAlias => {
                        assert!(add(&store, "other-alias-add", "other-alias").await > first);
                        first
                    }
                    Change::RejectedIntake => {
                        assert!(
                            store
                                .finalize_account_add_receipt(
                                    "unclaimed-add".into(),
                                    haider_store::AccountAddReceiptResponse {
                                        descriptor: descriptor(alias.as_str())
                                    },
                                )
                                .await
                                .is_err()
                        );
                        first
                    }
                    Change::Unchanged => first,
                    Change::LegacyAddRepair | Change::LegacyLoginRepair => {
                        let method = if matches!(change, Change::LegacyLoginRepair) {
                            "account.login_api"
                        } else {
                            "account.add"
                        };
                        store
                            .ensure_committed_management_revision("legacy".into(), method.into())
                            .await
                            .expect("repair legacy revision")
                    }
                    Change::OtherAliasRepair => {
                        assert!(
                            store
                                .ensure_committed_management_revision(
                                    "legacy".into(),
                                    "account.add".into()
                                )
                                .await
                                .expect("repair other alias")
                                > first
                        );
                        first
                    }
                    Change::RepairReplay => {
                        assert_eq!(
                            store
                                .ensure_committed_management_revision(
                                    "initial-add".into(),
                                    "account.add".into()
                                )
                                .await
                                .expect("replay existing revision"),
                            first
                        );
                        first
                    }
                    Change::RejectedRepair => {
                        assert!(
                            store
                                .ensure_committed_management_revision(
                                    "unclaimed".into(),
                                    "account.add".into()
                                )
                                .await
                                .is_err()
                        );
                        first
                    }
                };
                assert_eq!(read.await.expect("completed public read"), Some(expected));
                assert_eq!(
                    store
                        .account_incarnation_revision(&alias)
                        .await
                        .expect("fresh read"),
                    Some(expected)
                );
                store.close().await.expect("close");
            });
    }

    #[test]
    fn completed_account_read_observes_identical_add_replacement() {
        completed_read_observes(Change::AddReplacement);
    }

    #[test]
    fn completed_account_read_observes_identical_login_replacement() {
        completed_read_observes(Change::LoginReplacement);
    }

    #[test]
    fn completed_account_read_retains_add_receipt_replay() {
        completed_read_observes(Change::AddReplay);
    }

    #[test]
    fn completed_account_read_retains_login_receipt_replay() {
        completed_read_observes(Change::LoginReplay);
    }

    #[test]
    fn completed_account_read_retains_other_alias_intake() {
        completed_read_observes(Change::OtherAlias);
    }

    #[test]
    fn completed_account_read_retains_rejected_intake() {
        completed_read_observes(Change::RejectedIntake);
    }

    #[test]
    fn completed_account_read_retains_unchanged_account() {
        completed_read_observes(Change::Unchanged);
    }

    #[test]
    fn completed_account_read_observes_legacy_add_revision_repair() {
        completed_read_observes(Change::LegacyAddRepair);
    }

    #[test]
    fn completed_account_read_observes_legacy_login_revision_repair() {
        completed_read_observes(Change::LegacyLoginRepair);
    }

    #[test]
    fn completed_account_read_retains_other_alias_revision_repair() {
        completed_read_observes(Change::OtherAliasRepair);
    }

    #[test]
    fn completed_account_read_retains_repaired_receipt_replay() {
        completed_read_observes(Change::RepairReplay);
    }

    #[test]
    fn completed_account_read_retains_rejected_revision_repair() {
        completed_read_observes(Change::RejectedRepair);
    }
}
