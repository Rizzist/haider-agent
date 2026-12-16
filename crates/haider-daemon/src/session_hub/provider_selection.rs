//! Rebuildable provider selection facts, sealed to the immutable journal.
//!
//! Keep only selection inputs, never provider request bodies. A cold reader
//! folds once; subsequent readers extend the durable cursor. The historical
//! run reducer below remains shared with legacy recovery.
use super::*;

const PROJECTION: &str = "provider-selection-v1";
// Bump when retained fields or their reduction semantics change.
const VERSION: u32 = 3;
const READER_CHECKPOINT_ROWS: u64 = 256;
// This list affects only the fast path. Every suffix row must be present;
// unknown or excluded kinds always use the complete journal replay below.
const TURN_PAYLOAD_KINDS: &[&str] = &[
    "response_started",
    "agent_metrics",
    "run_state",
    "item",
    "item_tool_call",
    "node_committed",
    "tool_result",
    "effect",
    "user_message",
    "agent_spawned",
    "agent_report",
    "agent_chip_state",
    "session_state",
    "run_resumed",
    "model_selected",
    "session_provider_rebound",
    "headless_run_configured",
    "run_parked",
];

#[derive(Default)]
pub(super) struct SelectionReaders {
    operations: tokio::sync::Mutex<HashMap<SessionId, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    pub history_reads: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub automatic_reads: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub checkpoint_reads: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub checkpoint_writes: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub boundary_reads: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub suffix_reads: std::sync::atomic::AtomicU64,
}

impl SelectionReaders {
    async fn lock(&self, session_id: &SessionId) -> tokio::sync::OwnedMutexGuard<()> {
        let mut operations = self.operations.lock().await;
        operations.retain(|_, operation| operation.strong_count() > 0);
        let operation = operations
            .get(session_id)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| {
                let operation = Arc::new(tokio::sync::Mutex::new(()));
                operations.insert(session_id.clone(), Arc::downgrade(&operation));
                operation
            });
        drop(operations);
        operation.lock_owned().await
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ProviderSelectionHistory {
    pub snapshots: HashMap<u64, Option<haider_store::SessionOutputPairSnapshot>>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ProviderSelectionFold {
    #[cfg(test)]
    #[serde(skip)]
    pub suffix_rows: usize,
    // Last durable cursor; never part of the stored projection payload.
    #[serde(skip)]
    pub checkpoint_seq: u64,
    pub version: u32,
    pub head_seq: u64,
    pub boundary: Option<EventId>,
    pub generation: Option<u64>,
    pub states: HashMap<RunId, RunState>,
    pub branches: HashMap<RunId, Option<BranchId>>,
    pub admitted: HashMap<RunId, u64>,
    pub started: HashMap<RunId, u64>,
    pub specs: HashMap<RunId, haider_protocol::headless::HeadlessRunSpecV1>,
    pub pairs: HashMap<RunId, ActiveRunOutputPairSnapshot>,
    pub pinned_at: HashMap<RunId, u64>,
    pub terminal_at: HashMap<RunId, u64>,
    pub usage_wait_at: HashMap<RunId, u64>,
    pub first_pin_at: HashMap<RunId, u64>,
    pub epoch_origins: HashMap<u64, (u64, bool)>,
    pub changes: Vec<(u64, RunOutputPairChange)>,
    pub historical: ProviderSelectionHistory,
}

impl ProviderSelectionFold {
    fn record_run_state(&mut self, event: &RawEnvelope) {
        let Some(run_id) = event.run_id.as_ref() else {
            return;
        };
        if event
            .payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            == Some("run_state")
            && let Ok(EventPayload::RunState(state)) = event.payload.decode_event()
        {
            if matches!(
                state,
                RunState::Waiting {
                    reason: haider_protocol::state::WaitReason::UsageLimit { .. }
                }
            ) {
                self.usage_wait_at.insert(run_id.clone(), event.seq);
            }
            self.branches
                .entry(run_id.clone())
                .or_insert_with(|| event.branch_id.clone());
            if matches!(state, RunState::Queued) {
                self.admitted.entry(run_id.clone()).or_insert(event.seq);
            } else {
                self.started.entry(run_id.clone()).or_insert(event.seq);
            }
            if state.is_terminal() {
                self.terminal_at.insert(run_id.clone(), event.seq);
            }
            self.states.insert(run_id.clone(), state);
        }
    }
}

fn ordinary_selection_page(page: &haider_core::ReducerPage, after: u64, through: u64) -> bool {
    // The row count and exact sequence check also detect unknown kinds,
    // incomplete indexes, byte truncation and holes in the suffix.
    let complete =
        through >= after && u64::try_from(page.envelopes.len()).ok() == Some(through - after);
    complete
        && page.envelopes.iter().enumerate().all(|(index, event)| {
            event.seq == after.saturating_add(index as u64).saturating_add(1)
                && !matches!(
                    event
                        .payload
                        .get("type")
                        .and_then(serde_json::Value::as_str),
                    Some(
                        "model_selected"
                            | "session_provider_rebound"
                            | "headless_run_configured"
                            | "run_parked"
                    )
                )
                && !selection_item(event)
        })
}

pub(super) fn selection_item(event: &RawEnvelope) -> bool {
    use haider_protocol::session::{
        RunOutputPairPinnedV1, RunOutputProviderRouteV1, RunOutputRouteSnapshotV1,
    };
    crate::payload_select::completed_extension_kind(&event.payload).is_some_and(|kind| {
        kind == RunOutputPairPinnedV1::KIND
            || kind == RunOutputProviderRouteV1::RESOLVED_KIND
            || kind == RunOutputRouteSnapshotV1::RESOLVED_KIND
            || kind == "run_worker_pickup_v1"
            || kind == "provider_pair_switch_v1"
    })
}

impl SessionHub {
    pub(super) async fn provider_selection_fold(
        &self,
        session_id: &SessionId,
    ) -> Result<ProviderSelectionFold, HaiderError> {
        let fold = self.load_provider_selection_fold(session_id).await?;
        self.refresh_provider_selection_fold(session_id, fold, true)
            .await
    }

    async fn load_provider_selection_fold(
        &self,
        session_id: &SessionId,
    ) -> Result<ProviderSelectionFold, HaiderError> {
        let store = &self.inner.store;
        #[cfg(test)]
        self.inner
            .selection_readers
            .checkpoint_reads
            .fetch_add(1, Ordering::Relaxed);
        let checkpoint = match store
            .projection_checkpoint(session_id, PROJECTION.into(), "session".into())
            .await
        {
            Ok(value) => value,
            Err(error) if error.code == ErrorCode::StoreCorrupt => None,
            Err(error) => return Err(error),
        };
        let mut fold = checkpoint
            .as_ref()
            .and_then(|checkpoint| {
                rmp_serde::from_slice::<ProviderSelectionFold>(&checkpoint.payload)
                    .ok()
                    .filter(|fold| {
                        fold.version == VERSION
                            && fold.head_seq == checkpoint.through_seq
                            && fold.boundary.as_ref() == Some(&checkpoint.boundary_event_id)
                    })
            })
            .unwrap_or_default();
        fold.checkpoint_seq = fold.head_seq;
        Ok(fold)
    }

    async fn selection_boundary_page(
        &self,
        session_id: &SessionId,
        cursor: haider_core::ReducerPageCursor,
        read_suffix: bool,
    ) -> Result<haider_core::ReducerPage, HaiderError> {
        #[cfg(test)]
        self.inner
            .selection_readers
            .boundary_reads
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .store
            .read_reducer_page_with_boundary_for(
                haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                session_id,
                cursor,
                if read_suffix { 256 } else { 1 },
                if read_suffix { 1024 * 1024 } else { 1 },
                if read_suffix {
                    TURN_PAYLOAD_KINDS
                } else {
                    &["run_state"]
                },
            )
            .await
    }

    async fn refresh_provider_selection_fold(
        &self,
        session_id: &SessionId,
        mut fold: ProviderSelectionFold,
        persist: bool,
    ) -> Result<ProviderSelectionFold, HaiderError> {
        loop {
            // A warm turn can validate its prefix and read ordinary updates
            // in the same journal transaction. Other readers need only metadata.
            let read_suffix = !persist && fold.head_seq > 0;
            let boundary = self
                .selection_boundary_page(
                    session_id,
                    haider_core::ReducerPageCursor::fenced(
                        if read_suffix {
                            fold.head_seq
                        } else {
                            i64::MAX as u64
                        },
                        fold.head_seq,
                    ),
                    read_suffix,
                )
                .await?;
            // A filtered-read fallback may lack a transactional seal. Recover
            // the authoritative metadata before using the ordinary replay.
            let boundary = if read_suffix
                && boundary.observed_head.is_none()
                && boundary.observed_mutation_generation.is_none()
            {
                self.selection_boundary_page(
                    session_id,
                    haider_core::ReducerPageCursor::fenced(i64::MAX as u64, fold.head_seq),
                    false,
                )
                .await?
            } else {
                boundary
            };
            let Some((through_seq, event_id)) = boundary.observed_head.clone() else {
                return Ok(ProviderSelectionFold::default());
            };
            if fold.head_seq > 0
                && !fold
                    .boundary
                    .as_ref()
                    .zip(fold.generation)
                    .is_some_and(|(id, generation)| {
                        boundary.confirms_fence(fold.head_seq, id, generation)
                    })
            {
                fold = ProviderSelectionFold::default();
            }
            if fold.head_seq == through_seq {
                return Ok(fold);
            }
            if read_suffix
                && fold.head_seq > 0
                && ordinary_selection_page(&boundary, fold.head_seq, through_seq)
            {
                for event in &boundary.envelopes {
                    fold.record_run_state(event);
                }
                fold.version = VERSION;
                fold.head_seq = through_seq;
                fold.boundary = Some(event_id);
                fold.generation = boundary.observed_mutation_generation;
                #[cfg(test)]
                {
                    fold.suffix_rows = boundary.envelopes.len();
                }
                return Ok(fold);
            }
            self.advance_provider_selection(session_id, &mut fold, through_seq)
                .await?;
            let final_boundary = self
                .selection_boundary_page(
                    session_id,
                    haider_core::ReducerPageCursor::fenced(i64::MAX as u64, through_seq),
                    false,
                )
                .await?;
            if !boundary
                .observed_mutation_generation
                .is_some_and(|generation| {
                    final_boundary.confirms_fence(through_seq, &event_id, generation)
                })
            {
                fold = ProviderSelectionFold::default();
                continue;
            }
            fold.version = VERSION;
            fold.boundary = Some(event_id.clone());
            fold.generation = boundary.observed_mutation_generation;
            if persist {
                self.persist_provider_selection_fold(session_id, &fold)
                    .await?;
                fold.checkpoint_seq = fold.head_seq;
            }
            return Ok(fold);
        }
    }

    #[cfg(test)]
    pub(crate) fn selection_checkpoint_io_counts(&self) -> (u64, u64) {
        (
            self.inner
                .selection_readers
                .checkpoint_reads
                .load(Ordering::Relaxed),
            self.inner
                .selection_readers
                .checkpoint_writes
                .load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn selection_journal_io_counts(&self) -> (u64, u64) {
        (
            self.inner
                .selection_readers
                .boundary_reads
                .load(Ordering::Relaxed),
            self.inner
                .selection_readers
                .suffix_reads
                .load(Ordering::Relaxed),
        )
    }

    async fn persist_provider_selection_fold(
        &self,
        session_id: &SessionId,
        fold: &ProviderSelectionFold,
    ) -> Result<(), HaiderError> {
        let payload = rmp_serde::to_vec_named(fold).map_err(|error| {
            HaiderError::new(
                ErrorCode::Internal,
                format!("provider selection checkpoint: {error}"),
                false,
            )
        })?;
        let event_id = fold.boundary.clone().ok_or_else(|| {
            HaiderError::new(
                ErrorCode::Internal,
                "provider selection checkpoint has no boundary",
                false,
            )
        })?;
        #[cfg(test)]
        self.inner
            .selection_readers
            .checkpoint_writes
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .store
            .put_projection_checkpoint(haider_core::SessionProjectionCheckpoint {
                session_id: session_id.clone(),
                projection: PROJECTION.into(),
                timeline_key: "session".into(),
                through_seq: fold.head_seq,
                boundary_event_id: event_id,
                payload,
            })
            .await
    }
}

impl SessionHub {
    /// Reads the pair fixed for this run, with its subsequent automatic
    /// switches and explicit rebinds. Ordinary selections never alter it.
    pub(crate) async fn run_output_pair(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<Option<ActiveRunOutputPairSnapshot>, HaiderError> {
        self.read_run_output_pair(session_id, Some(run_id)).await
    }

    pub(crate) async fn active_run_output_pair(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<ActiveRunOutputPairSnapshot>, HaiderError> {
        self.read_run_output_pair(session_id, None).await
    }

    async fn read_run_output_pair(
        &self,
        session_id: &SessionId,
        requested_run: Option<&RunId>,
    ) -> Result<Option<ActiveRunOutputPairSnapshot>, HaiderError> {
        self.read_run_output_pair_state(session_id, requested_run)
            .await
            .map(|(pair, _)| pair)
    }

    /// Carry the setup read into this run's resolver. Its next use still
    /// validates the journal seal and folds every newly committed event.
    pub(crate) async fn open_run_output_pair_reader(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<(Option<ActiveRunOutputPairSnapshot>, RunOutputPairReader), HaiderError> {
        let (pair, fold) = self
            .read_run_output_pair_state(session_id, Some(run_id))
            .await?;
        Ok((
            pair,
            RunOutputPairReader {
                session_id: session_id.clone(),
                run_id: run_id.clone(),
                fold: Some(fold),
            },
        ))
    }

    async fn read_run_output_pair_state(
        &self,
        session_id: &SessionId,
        requested_run: Option<&RunId>,
    ) -> Result<(Option<ActiveRunOutputPairSnapshot>, ProviderSelectionFold), HaiderError> {
        haider_platform::phase_trace::measure_active(
            haider_platform::phase_trace::Phase::ProviderSelection,
            async {
                let _reader = self.inner.selection_readers.lock(session_id).await;
                self.read_run_output_pair_fold(session_id, requested_run, None, true)
                    .await
            },
        )
        .await
    }

    pub(crate) async fn run_output_pair_with_reader(
        &self,
        reader: &mut RunOutputPairReader,
    ) -> Result<Option<ActiveRunOutputPairSnapshot>, HaiderError> {
        haider_platform::phase_trace::measure_active(
            haider_platform::phase_trace::Phase::ProviderSelection,
            async {
                let _operation = self.inner.selection_readers.lock(&reader.session_id).await;
                let (pair, mut fold) = self
                    .read_run_output_pair_fold(
                        &reader.session_id,
                        Some(&reader.run_id),
                        reader.fold.take(),
                        false,
                    )
                    .await?;
                // Long turns keep a durable cursor within one journal page.
                // Reusing a current checkpoint does not rewrite it.
                if fold.head_seq.saturating_sub(fold.checkpoint_seq) >= READER_CHECKPOINT_ROWS {
                    self.persist_provider_selection_fold(&reader.session_id, &fold)
                        .await?;
                    fold.checkpoint_seq = fold.head_seq;
                }
                reader.fold = Some(fold);
                Ok(pair)
            },
        )
        .await
    }

    async fn read_run_output_pair_fold(
        &self,
        session_id: &SessionId,
        requested_run: Option<&RunId>,
        mut cached_fold: Option<ProviderSelectionFold>,
        persist: bool,
    ) -> Result<(Option<ActiveRunOutputPairSnapshot>, ProviderSelectionFold), HaiderError> {
        loop {
            let mut fold = match cached_fold.take() {
                Some(fold) => {
                    self.refresh_provider_selection_fold(session_id, fold, persist)
                        .await?
                }
                None if persist => self.provider_selection_fold(session_id).await?,
                None => {
                    let fold = self.load_provider_selection_fold(session_id).await?;
                    self.refresh_provider_selection_fold(session_id, fold, persist)
                        .await?
                }
            };
            let cached_boundaries = fold.historical.snapshots.len();
            let result = self
                .reduce_run_output_pair(session_id, requested_run, &mut fold)
                .await;
            if fold.historical.snapshots.len() == cached_boundaries {
                return result.map(|pair| (pair, fold));
            }
            // Historical receipt witnesses are immutable under the same
            // journal seal as the suffix fold. Never retain one read
            // across a concurrent edit of that prefix.
            let boundary = self
                .selection_boundary_page(
                    session_id,
                    haider_core::ReducerPageCursor::fenced(i64::MAX as u64, fold.head_seq),
                    false,
                )
                .await?;
            if !fold
                .boundary
                .as_ref()
                .zip(fold.generation)
                .is_some_and(|(id, generation)| {
                    boundary.confirms_fence(fold.head_seq, id, generation)
                })
            {
                continue;
            }
            if persist {
                self.persist_provider_selection_fold(session_id, &fold)
                    .await?;
                fold.checkpoint_seq = fold.head_seq;
            }
            return result.map(|pair| (pair, fold));
        }
    }

    async fn selection_history_snapshot(
        &self,
        session_id: &SessionId,
        history: &mut ProviderSelectionHistory,
        through_seq: u64,
    ) -> Result<Option<haider_store::SessionOutputPairSnapshot>, HaiderError> {
        if let Some(snapshot) = history.snapshots.get(&through_seq) {
            return Ok(snapshot.clone());
        }
        #[cfg(test)]
        self.inner
            .selection_readers
            .history_reads
            .fetch_add(1, Ordering::Relaxed);
        let snapshot = self
            .inner
            .store
            .session_output_pair_at(session_id.clone(), through_seq)
            .await?;
        history.snapshots.insert(through_seq, snapshot.clone());
        Ok(snapshot)
    }

    pub(super) async fn reduce_run_output_pair(
        &self,
        session_id: &SessionId,
        requested_run: Option<&RunId>,
        fold: &mut ProviderSelectionFold,
    ) -> Result<Option<ActiveRunOutputPairSnapshot>, HaiderError> {
        let ProviderSelectionFold {
            states,
            branches,
            admitted,
            started,
            specs,
            pairs,
            pinned_at,
            terminal_at,
            usage_wait_at,
            first_pin_at,
            epoch_origins,
            changes,
            historical,
            ..
        } = fold;
        let mut pairs = pairs.clone();
        let mut pinned_at = pinned_at.clone();
        let active = started
            .iter()
            .filter(|(run_id, _)| {
                states
                    .get(*run_id)
                    .is_some_and(|state| !state.is_terminal())
            })
            .max_by_key(|(_, seq)| *seq)
            .map(|(run_id, _)| run_id);
        let Some(target) = requested_run.or(active) else {
            return Ok(None);
        };
        pairs.retain(|run_id, _| run_id == target);
        let route_boundary = if specs.contains_key(target) {
            admitted.get(target).copied()
        } else {
            match (started.get(target), first_pin_at.get(target)) {
                (Some(start), Some(pin)) => Some((*start).min(*pin)),
                (Some(start), None) => Some(*start),
                (None, pin) => pin.copied(),
            }
        };
        // Old recovery writers added their first pin after the run had
        // already started. That checkpoint cannot move the route boundary
        // past intervening next-turn selections, even if coordinates match.
        if pairs.get(target).is_some_and(|pair| !pair.complete_pin)
            && started
                .get(target)
                .zip(pinned_at.get(target))
                .is_some_and(|(start, pin)| start < pin)
        {
            pairs.remove(target);
            pinned_at.remove(target);
        }
        // Compatibility with journals written before the durable pin existed.
        // Only headless specs use admission; native legacy runs use start.
        let mut legacy_boundaries = started.clone();
        for run_id in specs.keys() {
            if let Some(seq) = admitted.get(run_id) {
                legacy_boundaries.entry(run_id.clone()).or_insert(*seq);
            }
        }
        for (run_id, seq) in &pinned_at {
            legacy_boundaries.entry(run_id.clone()).or_insert(*seq);
        }
        legacy_boundaries.retain(|run_id, _| run_id == target);
        for (run_id, start_seq) in &legacy_boundaries {
            if pairs
                .get(run_id)
                .is_some_and(|pair| pair.route_snapshot.is_complete())
            {
                continue;
            }
            let spec = specs.get(run_id);
            let seq = if let Some(pin) = pinned_at.get(run_id) {
                *pin
            } else if spec.is_some() {
                admitted.get(run_id).copied().unwrap_or(*start_seq)
            } else {
                *start_seq
            };
            if let Some(snapshot) = self
                .selection_history_snapshot(session_id, historical, seq)
                .await?
            {
                if let Some(pair) = pairs.get_mut(run_id) {
                    if snapshot.provider == pair.provider {
                        let mut history = snapshot.route;
                        history.overlay(pair.route_snapshot.clone());
                        pair.route_snapshot = history;
                    }
                    continue;
                }
                pinned_at.insert(run_id.clone(), seq);
                let route = if spec.is_some_and(|spec| spec.provider != snapshot.provider) {
                    haider_store::RunOutputRouteHistory::missing()
                } else {
                    snapshot.route
                };
                pairs.insert(
                    run_id.clone(),
                    ActiveRunOutputPairSnapshot {
                        quota_budget_owned: false,
                        quota_resume_pending: false,
                        served_catalog_key: None,
                        quota_budget_ceiling: None,
                        branch_id: branches.get(run_id).cloned().flatten(),
                        durably_pinned: false,
                        complete_pin: false,
                        latest_rebind_seq: 0,
                        run_id: run_id.clone(),
                        provider: spec.map_or(snapshot.provider, |spec| spec.provider.clone()),
                        resolved_model: spec
                            .map_or(snapshot.resolved_model, |spec| spec.resolved_model.clone()),
                        model_catalog_key: spec.map_or(snapshot.model_catalog_key, |spec| {
                            spec.model_catalog_key.clone()
                        }),
                        model: spec.map_or(snapshot.model, |spec| spec.model.clone()),
                        max_tokens: spec.map_or(snapshot.max_tokens, |spec| spec.max_output_tokens),
                        source: snapshot.source,
                        route_snapshot: route,
                    },
                );
            } else if !pairs.contains_key(run_id) {
                return Err(haider_protocol::session::run_route_history_unavailable(
                    "run has no historical creation metadata",
                ));
            }
        }
        let mut prepared = haider_store::RunOutputSwitchOwnership::default();
        let mut last_active_rebind = 0;
        let mut latest_rebind_seq = 0;
        let mut legacy_checkpoint_tainted = false;
        for (seq, change) in changes.clone() {
            match change {
                RunOutputPairChange::SwitchPrepared {
                    run_id,
                    provider,
                    model,
                    rebind_seq,
                    resolved_alias,
                    model_catalog_key,
                    output_budget,
                } => {
                    let rebind_seq = rebind_seq.unwrap_or(latest_rebind_seq);
                    // Installing the target and its served-account witness is
                    // part of the selection transaction. A subsequent rebind
                    // must validate this model and own its replacement route,
                    // even while Core is awaiting cache-transition bookkeeping.
                    if rebind_seq == latest_rebind_seq
                        && pinned_at.get(&run_id).is_some_and(|pin| *pin < seq)
                        && terminal_at.get(&run_id).is_none_or(|end| *end >= seq)
                        && let Some(pair) = pairs.get_mut(&run_id)
                    {
                        if pair.provider != provider {
                            pair.route_snapshot.clear_selectors();
                        }
                        pair.provider.clone_from(&provider);
                        pair.model.clone_from(&model);
                        pair.resolved_model = None;
                        pair.served_catalog_key = None;
                        pair.model_catalog_key = model_catalog_key;
                        if let Some(budget) = output_budget {
                            pair.max_tokens = budget.max_tokens;
                            pair.source = Some(budget.source);
                        }
                        pair.route_snapshot
                            .record_switch_observation(resolved_alias);
                    }
                    prepared.prepare(seq, &run_id, &provider, &model, rebind_seq);
                }
                RunOutputPairChange::LegacyCheckpoint {
                    run_id,
                    selection_epoch,
                } => {
                    if pinned_at.get(&run_id).is_some_and(|pin| *pin < seq)
                        && terminal_at.get(&run_id).is_none_or(|end| *end >= seq)
                        && let Some(pair) = pairs.get(&run_id)
                    {
                        // Compare at the checkpoint, after earlier owned
                        // switches/rebinds, rather than against today's route.
                        legacy_checkpoint_tainted =
                            !pair.route_snapshot.epoch_matches(Some(selection_epoch));
                    }
                }
                RunOutputPairChange::Switch {
                    run_id,
                    provider,
                    model,
                    resolved_alias,
                    selection_seq,
                    source_rebind_seq,
                    model_catalog_key,
                    output_budget,
                } => {
                    if pinned_at.get(&run_id).is_none_or(|pin| *pin >= seq)
                        || terminal_at.get(&run_id).is_some_and(|end| *end < seq)
                    {
                        continue;
                    }
                    let reference = source_rebind_seq.map_or(
                        haider_store::RunOutputSwitchReference::Selection(selection_seq),
                        haider_store::RunOutputSwitchReference::Generation,
                    );
                    let owned = prepared.allows(
                        reference,
                        &run_id,
                        &provider,
                        Some(&model),
                        latest_rebind_seq,
                        last_active_rebind != 0,
                    );
                    if !owned {
                        continue;
                    }
                    if let Some(pair) = pairs.get_mut(&run_id) {
                        // Prepared selections already install the active pair
                        // and served alias. Once quota adopts that state,
                        // completion facts cannot reinstate an older target.
                        if pair.quota_budget_owned {
                            continue;
                        }
                        if pair.provider != provider {
                            pair.route_snapshot.clear_selectors();
                        }
                        pair.provider = provider;
                        pair.model = model;
                        pair.resolved_model = None;
                        pair.served_catalog_key = None;
                        pair.model_catalog_key = model_catalog_key;
                        if let Some(budget) = output_budget {
                            pair.max_tokens = budget.max_tokens;
                            pair.source = Some(budget.source);
                        }
                        pair.route_snapshot
                            .record_switch_observation(resolved_alias);
                    }
                }
                RunOutputPairChange::Route {
                    run_id,
                    provider,
                    model,
                    route,
                    served_catalog_key,
                    quota_selection,
                } => {
                    if let Some(quota) = quota_selection {
                        // Worker lease/generation validation owns the append.
                        // A delayed quota resolution cannot undo a newer rebind.
                        if quota.source_rebind_seq == latest_rebind_seq
                            && route_boundary.is_some_and(|boundary| seq > boundary)
                            && terminal_at.get(&run_id).is_none_or(|end| *end >= seq)
                            && let (Some(pair), Some(provider), Some(model)) =
                                (pairs.get_mut(&run_id), provider, model)
                        {
                            // Replay the admitted quota transition and later
                            // rebinds when the first complete pin is a migration
                            // checkpoint. Its tuning cannot replace this owner.
                            pair.quota_budget_owned = true;
                            // A crash between adoption and RunResumed must
                            // finish this admission, rather than adopt a newer
                            // next-turn choice. A later wait starts a new cycle.
                            pair.quota_resume_pending =
                                usage_wait_at.get(&run_id).is_some_and(|wait| seq > *wait);
                            // Old quota records saved a model clamp without a
                            // ceiling. Recover admission from the preceding run
                            // pair, never promote that saved clamp to authority.
                            let ceiling = quota.ceiling.unwrap_or_else(|| pair.budget_ceiling());
                            let source = if quota.ceiling.is_none() {
                                haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(pair.source, pair.max_tokens)
                            } else {
                                quota.source
                            };
                            pair.quota_budget_ceiling = Some(ceiling);
                            if let Some(pin) = pinned_at.get_mut(&run_id)
                                && *pin >= seq
                            {
                                *pin = route_boundary.unwrap_or(*pin);
                            }
                            if pinned_at.get(&run_id).is_some_and(|pin| *pin < seq) {
                                pair.provider = provider;
                                pair.model = model;
                                pair.resolved_model = quota.resolved_model;
                                pair.served_catalog_key = None;
                                pair.model_catalog_key = quota.model_catalog_key;
                                // Legacy max_tokens is only a compatibility field.
                                // Recovery retains the admitted ceiling, never a saved clamp.
                                pair.max_tokens = ceiling;
                                pair.source = Some(source);
                                pair.route_snapshot =
                                    haider_store::RunOutputRouteHistory::known(route);
                                legacy_checkpoint_tainted = false;
                            }
                        }
                        continue;
                    }
                    if pinned_at.get(&run_id).is_none_or(|pin| *pin >= seq)
                        || terminal_at.get(&run_id).is_some_and(|end| *end < seq)
                    {
                        continue;
                    }
                    if let Some(pair) = pairs.get_mut(&run_id)
                        && provider
                            .as_ref()
                            .is_none_or(|provider| provider == &pair.provider)
                        && model.as_ref().is_none_or(|model| {
                            model == &pair.model || model == pair.model_coordinate()
                        })
                        && (pair
                            .route_snapshot
                            .matches_rebind(route.rebind_id.as_deref())
                            || (pair.route_snapshot.rebind_unknown()
                                && provider.is_some()
                                && model.is_some()))
                    {
                        let borrowed_epoch = route
                            .selection_epoch
                            .and_then(|epoch| epoch_origins.get(&epoch))
                            .is_some_and(|(origin, ordinary)| {
                                *ordinary
                                    && route_boundary.is_some_and(|boundary| *origin > boundary)
                            })
                            && !pair.route_snapshot.epoch_matches(route.selection_epoch);
                        if !borrowed_epoch {
                            let unscoped_legacy = provider.is_none() || model.is_none();
                            pair.served_catalog_key = served_catalog_key;
                            pair.route_snapshot.record_resolution(
                                route,
                                legacy_checkpoint_tainted && unscoped_legacy,
                            );
                        }
                    }
                }
                RunOutputPairChange::Rebind { rebound, route } => {
                    latest_rebind_seq = seq;
                    if route_boundary.is_some_and(|boundary| seq > boundary)
                        && terminal_at.get(target).is_none_or(|end| *end >= seq)
                    {
                        last_active_rebind = seq;
                    }
                    if !pairs.keys().any(|run_id| {
                        pinned_at.get(run_id).is_some_and(|pin| *pin < seq)
                            && terminal_at.get(run_id).is_none_or(|end| *end >= seq)
                    }) {
                        continue;
                    }
                    let route = if let Some(route) = route {
                        haider_store::RunOutputRouteHistory::known(route)
                    } else {
                        self.selection_history_snapshot(session_id, historical, seq)
                            .await?
                            .map(|snapshot| snapshot.route)
                            .unwrap_or_else(haider_store::RunOutputRouteHistory::missing)
                    };
                    for (run_id, pair) in &mut pairs {
                        if pinned_at.get(run_id).is_none_or(|pin| *pin >= seq)
                            || terminal_at.get(run_id).is_some_and(|end| *end < seq)
                        {
                            continue;
                        }
                        last_active_rebind = seq;
                        pair.served_catalog_key = None;
                        pair.provider.clone_from(&rebound.provider);
                        pair.route_snapshot = route.clone();
                        legacy_checkpoint_tainted = false;
                        if let Some(active) = rebound
                            .active_output_budget
                            .as_ref()
                            .filter(|active| active.run_id == *run_id && active.model == pair.model)
                        {
                            // The explicit rebind admits this producer. Keeping
                            // the previous quota account's key would reject the
                            // authorized replacement before dispatch. Older
                            // private facts without a key still fail closed.
                            pair.model_catalog_key.clone_from(&active.model_catalog_key);
                            let budget = if pair.quota_budget_owned {
                                // Older facts may carry a saved clamp. Neither
                                // that clamp nor a queued next-turn budget can
                                // replace this quota run's original ceiling.
                                haider_protocol::output_budget::SessionOutputBudgetV1 {
                                    max_tokens: pair.budget_ceiling(),
                                    source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(pair.source, pair.max_tokens),
                                    clamped: None,
                                }
                            } else {
                                active.budget
                            };
                            pair.max_tokens = budget.max_tokens;
                            pair.source = Some(budget.source);
                        } else if pair.durably_pinned
                            || specs.contains_key(run_id)
                            || pair.quota_budget_owned
                        {
                            if !pair.durably_pinned
                                && !pair.quota_budget_owned
                                && specs.contains_key(run_id)
                                && started.get(run_id).is_some_and(|start| *start < seq)
                            {
                                // Before admission pins, an active headless rebind
                                // replaced the spec's budget. Recover that change
                                // from its own fact or history, never today's row.
                                if let Some(budget) = rebound.output_budget {
                                    pair.max_tokens = budget.max_tokens;
                                    pair.source = Some(budget.source);
                                } else {
                                    let historical = self
                                        .selection_history_snapshot(session_id, historical, seq)
                                        .await?
                                        .ok_or_else(|| {
                                            haider_protocol::session::run_route_history_unavailable(
                                                "legacy headless rebind has no historical budget",
                                            )
                                        })?;
                                    pair.max_tokens = historical.max_tokens;
                                    pair.source = historical.source;
                                }
                            }
                            // Queued headless specs are already pinned even though
                            // they have no active record in this rebind receipt.
                            if let Some(mut view) = self
                                .accounts()
                                .map_err(|error| {
                                    HaiderError::new(ErrorCode::Internal, error.to_string(), false)
                                })?
                                .and_then(|accounts| accounts.management.read())
                            {
                                view.scope_catalog_for_account(
                                    &pair.provider,
                                    rebound.account.as_deref(),
                                );
                                let authority = crate::model_select::ModelSelectionAuthority::new(
                                    self.creatable_providers().map_err(|error| {
                                        HaiderError::new(
                                            ErrorCode::Internal,
                                            error.to_string(),
                                            false,
                                        )
                                    })?,
                                    Some(view.providers),
                                );
                                let selection = authority
                                    .validate_selection_with_status(
                                        &pair.provider,
                                        Some(&pair.provider),
                                        pair.model_coordinate(),
                                    )
                                    .map_err(|refusal| {
                                        HaiderError::new(
                                            ErrorCode::InvalidArgument,
                                            format!(
                                                "recovered provider rebind rejected the active model: {}",
                                                refusal.message()
                                            ),
                                            false,
                                        )
                                    })?;
                                let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(pair.source, pair.max_tokens);
                                let budget = if pair.quota_budget_owned {
                                    source.apply_to_active(
                                        pair.budget_ceiling(),
                                        selection.max_output_tokens,
                                        selection.explicit_max_output_tokens,
                                    )
                                } else {
                                    source.apply(
                                        selection.max_output_tokens,
                                        selection.explicit_max_output_tokens,
                                    )
                                };
                                pair.max_tokens = budget.max_tokens;
                                pair.source = Some(budget.source);
                            }
                        } else if let Some(budget) = rebound.output_budget {
                            pair.max_tokens = budget.max_tokens;
                            pair.source = Some(budget.source);
                        }
                    }
                }
            }
        }
        for pair in pairs.values_mut() {
            pair.latest_rebind_seq = latest_rebind_seq;
        }
        let pair = pairs.remove(target);
        if requested_run.is_some()
            && let Some(pair) = pair.as_ref()
        {
            pair.route_snapshot.require_snapshot()?;
        }
        Ok(pair)
    }

    pub(super) async fn advance_provider_selection(
        &self,
        session_id: &SessionId,
        fold: &mut ProviderSelectionFold,
        through_seq: u64,
    ) -> Result<(), HaiderError> {
        use haider_protocol::session::RunOutputPairPinnedV1;
        // Only old unowned model selections need their receipt to prove
        // which run switched. Ordinary turn traffic never uses that lookup.
        let legacy_after_seq = fold.head_seq;
        let mut automatic_runs = None;
        let mut cursor = fold.head_seq;
        let mut rows_read = 0;
        while cursor < through_seq {
            #[cfg(test)]
            self.inner
                .selection_readers
                .suffix_reads
                .fetch_add(1, Ordering::Relaxed);
            let page = self
                .inner
                .store
                .read_for(
                    haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                    session_id,
                    cursor,
                    usize::try_from(through_seq - cursor)
                        .unwrap_or(256)
                        .min(256),
                )
                .await?;
            let count = page.len();
            rows_read += count;
            for event in page {
                if event.seq != cursor.saturating_add(1) {
                    return Err(HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        "provider selection suffix is not contiguous",
                        false,
                    ));
                }
                cursor = event.seq;
                fold.record_run_state(&event);
                let ProviderSelectionFold {
                    started,
                    specs,
                    pairs,
                    pinned_at,
                    usage_wait_at,
                    first_pin_at,
                    epoch_origins,
                    changes,
                    ..
                } = fold;
                let payload_kind = event
                    .payload
                    .get("type")
                    .and_then(serde_json::Value::as_str);
                if payload_kind == Some("model_selected")
                    && let Some(selected) =
                        haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                    && let Some(epoch) = selected.selection_epoch
                {
                    epoch_origins
                        .entry(epoch)
                        .or_insert((event.seq, !selected.route_only));
                }
                if payload_kind == Some("session_provider_rebound")
                    && let Some(rebound) =
                        haider_protocol::session::SessionProviderRebound::from_payload_value(
                            &event.payload,
                        )
                {
                    if let Some(epoch) = rebound.selection_epoch {
                        epoch_origins.entry(epoch).or_insert((event.seq, false));
                    }
                    let route = event
                        .payload
                        .get("route_snapshot")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("invalid rebind snapshot: {error}"),
                                false,
                            )
                        })?;
                    changes.push((
                        event.seq,
                        RunOutputPairChange::Rebind {
                            rebound: Box::new(rebound),
                            route,
                        },
                    ));
                }
                // Legacy automatic receipts prove the run owner. Ordinary
                // selections with equal coordinates do not enter this map.
                if event.run_id.is_none()
                    && let Some(selected) =
                        haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                {
                    let automatic_runs = match &mut automatic_runs {
                        Some(runs) => runs,
                        empty @ None => {
                            #[cfg(test)]
                            self.inner
                                .selection_readers
                                .automatic_reads
                                .fetch_add(1, Ordering::Relaxed);
                            empty.insert(if legacy_after_seq == 0 {
                                self.inner
                                    .store
                                    .automatic_run_switches(session_id.clone())
                                    .await?
                            } else {
                                self.inner
                                    .store
                                    .automatic_run_switches_after(
                                        session_id.clone(),
                                        legacy_after_seq,
                                    )
                                    .await?
                            })
                        }
                    };
                    if let Some(run_id) = automatic_runs.get(&event.seq) {
                        changes.push((
                            event.seq,
                            RunOutputPairChange::SwitchPrepared {
                                run_id: run_id.clone(),
                                model_catalog_key: selected.model_catalog_key,
                                output_budget: None,
                                provider: selected.provider,
                                model: selected.model,
                                rebind_seq: None,
                                resolved_alias: None,
                            },
                        ));
                    }
                }
                if let Some(run_id) = event.run_id.as_ref()
                    && let Some(rebind_seq) = event
                        .payload
                        .get("automatic_rebind_seq")
                        .and_then(serde_json::Value::as_u64)
                    && let Some(selected) =
                        haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                {
                    changes.push((
                        event.seq,
                        RunOutputPairChange::SwitchPrepared {
                            run_id: run_id.clone(),
                            model_catalog_key: selected.model_catalog_key,
                            output_budget: event
                                .payload
                                .get("automatic_output_budget")
                                .cloned()
                                .map(serde_json::from_value)
                                .transpose()
                                .map_err(|error| {
                                    HaiderError::new(
                                        ErrorCode::StoreCorrupt,
                                        format!("invalid prepared output budget: {error}"),
                                        false,
                                    )
                                })?,
                            provider: selected.provider,
                            model: selected.model,
                            rebind_seq: Some(rebind_seq),
                            resolved_alias: event
                                .payload
                                .get("automatic_resolved_alias")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                        },
                    ));
                }
                let Some(run_id) = event.run_id.as_ref() else {
                    continue;
                };
                if payload_kind == Some("headless_run_configured")
                    && let Some(
                        haider_protocol::headless::HeadlessRunEventPayload::HeadlessRunConfigured(
                            spec,
                        ),
                    ) = haider_protocol::headless::HeadlessRunEventPayload::from_payload_value(
                        &event.payload,
                    )
                {
                    specs.entry(run_id.clone()).or_insert(spec);
                }
                if payload_kind == Some("run_parked")
                    && matches!(event.payload.decode_event(), Ok(EventPayload::RunParked(_)))
                {
                    usage_wait_at.insert(run_id.clone(), event.seq);
                }
                if selection_item(&event)
                    && let Ok(EventPayload::Item(ItemEvent::Completed {
                        item: TurnItem::Extension { kind, data },
                        ..
                    })) = event.payload.decode_event()
                {
                    if kind == RunOutputPairPinnedV1::KIND {
                        let pin: RunOutputPairPinnedV1 =
                            serde_json::from_value(data).map_err(|error| {
                                HaiderError::new(
                                    ErrorCode::StoreCorrupt,
                                    format!("invalid run output pair: {error}"),
                                    false,
                                )
                            })?;
                        first_pin_at.entry(run_id.clone()).or_insert(event.seq);
                        let complete_pin = pin.route_snapshot.is_some();
                        if !complete_pin
                            && started.get(run_id).is_some_and(|start| *start < event.seq)
                            && let Some(epoch) = pin
                                .provider_route
                                .as_ref()
                                .and_then(|route| route.selection_epoch)
                        {
                            changes.push((
                                event.seq,
                                RunOutputPairChange::LegacyCheckpoint {
                                    run_id: run_id.clone(),
                                    selection_epoch: epoch,
                                },
                            ));
                        }
                        // The first complete pin is authoritative. An upgrade
                        // may repair an older pin, but another checkpoint must
                        // never replace a complete run boundary.
                        if pairs
                            .get(run_id)
                            .is_none_or(|pair| !pair.complete_pin && complete_pin)
                        {
                            pinned_at.insert(run_id.clone(), event.seq);
                            pairs.insert(
                                run_id.clone(),
                                ActiveRunOutputPairSnapshot {
                                    quota_budget_owned: false,
                                    quota_resume_pending: false,
                                    served_catalog_key: None,
                                    quota_budget_ceiling: None,
                                    branch_id: event.branch_id.clone(),
                                    durably_pinned: true,
                                    complete_pin,
                                    latest_rebind_seq: 0,
                                    run_id: run_id.clone(),
                                    provider: pin.provider,
                                    resolved_model: pin.resolved_model,
                                    model_catalog_key: pin.model_catalog_key,
                                    model: pin.model,
                                    max_tokens: pin.max_tokens,
                                    source: Some(pin.source),
                                    route_snapshot: pin
                                        .route_snapshot
                                        .map(haider_store::RunOutputRouteHistory::known)
                                        .or_else(|| {
                                            pin.provider_route.map(
                                                haider_store::RunOutputRouteHistory::legacy_pin,
                                            )
                                        })
                                        .unwrap_or_else(
                                            haider_store::RunOutputRouteHistory::missing,
                                        ),
                                },
                            );
                        }
                    } else if kind
                        == haider_protocol::session::RunOutputProviderRouteV1::RESOLVED_KIND
                        || kind == haider_protocol::session::RunOutputRouteSnapshotV1::RESOLVED_KIND
                    {
                        let served_catalog_key = data
                            .get("served_catalog_key")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        let quota_selection = data
                            .get("quota_selection")
                            .cloned()
                            .map(serde_json::from_value)
                            .transpose()
                            .map_err(|error| {
                                HaiderError::new(
                                    ErrorCode::StoreCorrupt,
                                    format!("invalid quota selection: {error}"),
                                    false,
                                )
                            })?;
                        let provider = data
                            .get("provider")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        let model = data
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        let route: haider_protocol::session::RunOutputRouteSnapshotV1 = if kind
                            == haider_protocol::session::RunOutputProviderRouteV1::RESOLVED_KIND
                        {
                            serde_json::from_value::<
                                haider_protocol::session::RunOutputProviderRouteV1,
                            >(data)
                            .map(Into::into)
                        } else {
                            serde_json::from_value(data)
                        }
                        .map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("invalid run output route: {error}"),
                                false,
                            )
                        })?;
                        if let Some(epoch) = route.selection_epoch {
                            epoch_origins.entry(epoch).or_insert((event.seq, false));
                        }
                        changes.push((
                            event.seq,
                            RunOutputPairChange::Route {
                                run_id: run_id.clone(),
                                provider,
                                model,
                                route,
                                served_catalog_key,
                                quota_selection,
                            },
                        ));
                    } else if kind == "run_worker_pickup_v1" {
                        started.entry(run_id.clone()).or_insert(event.seq);
                    } else if kind == "provider_pair_switch_v1"
                        && let Some(model) =
                            data.get("to_model").and_then(serde_json::Value::as_str)
                        && let Some(provider) =
                            data.get("to_provider").and_then(serde_json::Value::as_str)
                    {
                        changes.push((
                            event.seq,
                            RunOutputPairChange::Switch {
                                run_id: run_id.clone(),
                                provider: provider.to_owned(),
                                model: model.to_owned(),
                                model_catalog_key: data
                                    .get("model_catalog_key")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned),
                                output_budget: data
                                    .get("output_budget")
                                    .cloned()
                                    .map(serde_json::from_value)
                                    .transpose()
                                    .map_err(|error| {
                                        HaiderError::new(
                                            ErrorCode::StoreCorrupt,
                                            format!("invalid automatic output budget: {error}"),
                                            false,
                                        )
                                    })?,
                                source_rebind_seq: data
                                    .get("source_rebind_seq")
                                    .and_then(serde_json::Value::as_u64),
                                selection_seq: data
                                    .get("selection_seq")
                                    .and_then(serde_json::Value::as_u64),
                                resolved_alias: data
                                    .get("resolved_alias")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned),
                            },
                        ));
                    }
                }
            }
            if count < 256 {
                break;
            }
        }
        if cursor != through_seq {
            return Err(HaiderError::new(
                ErrorCode::StoreCorrupt,
                "provider selection suffix is incomplete",
                false,
            ));
        }
        fold.head_seq = cursor;
        #[cfg(test)]
        {
            fold.suffix_rows = rows_read;
        }
        #[cfg(not(test))]
        let _ = rows_read;
        Ok(())
    }
}
