//! Request-boundary pickup of durable per-session routing changes.
#[cfg(test)]
#[path = "provider_rebind_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "quota_recovery_tests.rs"]
mod quota_recovery_tests;

#[cfg(test)]
#[path = "quota_consumer_tests.rs"]
mod quota_consumer_tests;

#[cfg(test)]
#[path = "run_route_recovery_tests.rs"]
mod run_route_recovery_tests;

#[cfg(test)]
#[path = "automatic_switch_rebind_tests.rs"]
pub(crate) mod automatic_switch_rebind_tests;

#[cfg(test)]
#[path = "automatic_switch_rebind_order_tests.rs"]
mod automatic_switch_rebind_order_tests;

#[cfg(test)]
#[path = "automatic_switch_rebind_recovery_tests.rs"]
mod automatic_switch_rebind_recovery_tests;

pub(super) async fn restore_quota_wait_choice(
    store: &HubStoreHandle,
    run_id: &RunId,
    metadata: &mut SessionMetadataV1,
) -> Result<(), HaiderError> {
    store
        .hub()
        .restore_quota_wait_choice(store.session_id(), run_id, metadata)
        .await
}

#[cfg(test)]
#[path = "quota_choice_admission_tests.rs"]
pub(crate) mod quota_choice_admission_tests;

#[cfg(test)]
#[path = "quota_wait_choice_tests.rs"]
pub(crate) mod quota_wait_choice_tests;

#[cfg(test)]
#[path = "quota_wait_admission_tests.rs"]
mod quota_wait_admission_tests;

use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(super) fn validate_resolved_provider(
    metadata: &SessionMetadataV1,
    resolved: &ResolvedTurnProvider,
) -> Result<(), HaiderError> {
    if resolved.provider_name != metadata.provider {
        return Err(HaiderError::new(
            ErrorCode::ProviderError,
            "provider rebind resolved a different provider",
            false,
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn limited_window_covers_model(window: &str, model: &str) -> bool {
    haider_accounts::limited_window_covers_model(Some(window), Some(model))
}

/// A newly admitted quota route owns the producer used to construct its adapter.
/// Ordinary explicit budgets need not have saved a catalog coordinate. A prior
/// quota admission without one remains unprovable and must refuse at dispatch.
pub(super) async fn capture_quota_catalog_coordinate(
    store: &HubStoreHandle,
    run_id: &RunId,
    metadata: &mut SessionMetadataV1,
    resolved: &ResolvedTurnProvider,
) -> Result<(), HaiderError> {
    if metadata.model_catalog_key.is_none() {
        let pair = store
            .hub()
            .run_output_pair(store.session_id(), run_id)
            .await?
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::RunNotActive,
                    "quota wait has no admitted run",
                    false,
                )
            })?;
        if !pair.quota_budget_owned {
            // An eligible rotation may serve another alias. A replacement
            // under the same name must still match the original adapter.
            if pair.provider == metadata.provider
                && pair.model_coordinate() == metadata.model_coordinate()
                && metadata.resolved_route_alias == resolved.account_alias
                && let Some(expected) = &pair.served_catalog_key
                && resolved.model_catalog_key.as_ref() != Some(expected)
            {
                return Err(crate::accounts::catalog_facts::account_changed());
            }
            metadata
                .model_catalog_key
                .clone_from(&resolved.model_catalog_key);
        }
    }
    Ok(())
}

/// A parked run keeps the trust authority that was frozen when it began.
/// Called by both the live actor and the restart path before `run_resumed`.
pub(crate) fn limit_resume_lockdown_changed(
    bound: Option<(String, crate::auto_hermetic::ProviderLockdownPolicy)>,
    provider: &str,
    current: crate::auto_hermetic::ProviderLockdownPolicy,
) -> bool {
    bound.is_some_and(|(bound_provider, frozen)| {
        frozen.binding_bits() != current.binding_bits()
            || (frozen.is_lockdown() && bound_provider != provider)
    })
}

/// A headless spec pins run tuning, while an explicit durable rebind owns the
/// provider route. Restoring only the spec provider would combine its adapter
/// with another provider's rebound endpoint and account after recovery.
pub(crate) async fn pin_headless_turn_metadata(
    metadata: &mut SessionMetadataV1,
    spec: &HeadlessRunSpecV1,
    store: &HubStoreHandle,
    run_id: &RunId,
) -> Result<(), HaiderError> {
    let pair = store
        .hub()
        .run_output_pair(store.session_id(), run_id)
        .await?
        .ok_or_else(|| {
            haider_protocol::session::run_route_history_unavailable(
                "headless run has no admission boundary",
            )
        })?;
    pair.restore_metadata(metadata)?;
    metadata.effort.clone_from(&spec.effort);
    metadata.fast = spec.fast;
    Ok(())
}

/// Recovery retains the accepted run's authority identity. An explicit Full
/// route change does not create a new lockdown binding for that same run.
#[cfg(test)]
pub(super) fn rebound_turn_lockdown_snapshot(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    explicitly_rebound: bool,
    provider: &str,
    policy: crate::auto_hermetic::ProviderLockdownPolicy,
) -> Result<Option<crate::lockdown::LockdownTurn>, HaiderError> {
    if explicitly_rebound
        && let Some((bound_provider, bound_policy)) = hub
            .bound_lockdown_run(session_id, run_id)
            .map_err(hub_error)?
    {
        if bound_policy.binding_bits() != policy.binding_bits()
            || (bound_policy.is_lockdown() && bound_provider != provider)
        {
            return Err(HaiderError::new(
                ErrorCode::Busy,
                "provider rebind would change the recovered run's frozen provider trust",
                true,
            ));
        }
        if !bound_policy.is_lockdown() {
            return Ok(None);
        }
    }
    lockdown_turn_snapshot(hub, session_id, run_id, provider, policy)
}

/// Recovery reactivates the accepted authority for a journal-proven route.
/// The caller must restore the durable pair, or durably admit a quota choice,
/// before setting `admitted_route`. Mutable next-turn metadata is not proof.
#[cfg(test)]
pub(super) fn rebound_active_turn_lockdown_snapshot(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    admitted_route: bool,
    provider: &str,
    policy: crate::auto_hermetic::ProviderLockdownPolicy,
) -> Result<Option<crate::lockdown::LockdownTurn>, HaiderError> {
    let guard = hub
        .begin_lockdown_save(session_id, run_id)
        .map_err(hub_error)?;
    rebound_active_turn_lockdown_snapshot_owned(
        hub,
        session_id,
        run_id,
        admitted_route,
        provider,
        policy,
        &guard.permit(),
    )
}

pub(super) fn rebound_active_turn_lockdown_snapshot_owned(
    hub: &SessionHub,
    session_id: &SessionId,
    run_id: &RunId,
    admitted_route: bool,
    provider: &str,
    policy: crate::auto_hermetic::ProviderLockdownPolicy,
    save: &crate::session_hub::lockdown_save::SavePermit,
) -> Result<Option<crate::lockdown::LockdownTurn>, HaiderError> {
    if admitted_route
        && let Some((bound_provider, bound_policy)) = hub
            .bound_lockdown_run(session_id, run_id)
            .map_err(hub_error)?
    {
        if bound_policy.binding_bits() != policy.binding_bits()
            || (bound_policy.is_lockdown() && bound_provider != provider)
        {
            return Err(HaiderError::new(
                ErrorCode::Busy,
                "provider rebind would change the recovered run's frozen provider trust",
                true,
            ));
        }
        if !bound_policy.is_lockdown() {
            // A recovered admitted Full transition intentionally keeps the
            // accepted run's original authority identity. Its binding is
            // already durable, so only activation remains to persist.
            hub.activate_lockdown_turn_owned(session_id, run_id, save)
                .map_err(hub_error)?;
            return Ok(None);
        }
    }
    active_lockdown_turn_snapshot(hub, session_id, run_id, provider, policy, save)
}

/// Restore an admitted quota choice and its original run ceiling. Model limits
/// validate admission here; only request construction derives an effective budget.
pub(super) async fn budget_recovered_quota_selection(
    store: &HubStoreHandle,
    run_id: &RunId,
    metadata: &mut SessionMetadataV1,
) -> Result<(u64, u64), HaiderError> {
    let pair = store
        .hub()
        .run_output_pair(store.session_id(), run_id)
        .await?
        .ok_or_else(|| {
            haider_protocol::session::run_route_history_unavailable(
                "quota recovery has no active pair",
            )
        })?;
    restore_quota_wait_choice(store, run_id, metadata).await?;
    metadata.max_tokens = pair.max_tokens;
    let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
        pair.source,
        pair.max_tokens,
    );
    metadata.max_tokens_source = Some(source);
    let ceiling = pair.budget_ceiling();
    // Check an ordinary first request's observed producer before resolving
    // again. Keep it separate from selection so a real rotation is still
    // possible and a new quota choice can supply its own catalog.
    if metadata.model_catalog_key.is_none()
        && !pair.quota_budget_owned
        && pair.provider == metadata.provider
        && pair.model_coordinate() == metadata.model_coordinate()
        && let Some(key) = pair.served_catalog_key.as_ref()
    {
        let mut served = metadata.clone();
        served.model_catalog_key = Some(key.clone());
        store
            .hub()
            .validate_quota_resolved_catalog(&served, served.resolved_route_alias.as_deref())?;
    }
    if pair.provider != metadata.provider || pair.model != metadata.model || pair.quota_budget_owned
    {
        store
            .hub()
            .validate_quota_admission(metadata, metadata.account_alias.clone().as_deref(), ceiling)
            .await?;
    }
    Ok((pair.latest_rebind_seq, ceiling))
}

#[derive(Clone)]
struct ParkedUsageAccount {
    account: haider_protocol::ids::CredentialAlias,
    limit: haider_provider::UsageLimitInfo,
    health_at_park: Option<haider_protocol::credential::CredentialStatus>,
}

struct AdmittedQuotaRoute {
    metadata: SessionMetadataV1,
    resolved: ResolvedTurnProvider,
    rebind_seq: u64,
}

pub(crate) struct DaemonProviderRebindResolver {
    store: HubStoreHandle,
    run_id: RunId,
    factory: Arc<dyn ProviderFactory>,
    metadata: std::sync::Mutex<SessionMetadataV1>,
    turn_selection: Option<Arc<tokio::sync::Mutex<SessionMetadataV1>>>,
    web_degrade: WebCapabilityDegrade,
    seen_revision: AtomicU64,
    active_no_auth: AtomicBool,
    parked_selection_pending: AtomicBool,
    parked_alternate_pending: AtomicBool,
    parked_limit: std::sync::Mutex<Option<ParkedUsageAccount>>,
    parked_resolution: tokio::sync::Mutex<Option<AdmittedQuotaRoute>>,
    initialized: AtomicBool,
    quota_budget_owned: AtomicBool,
    run_pair_reader: tokio::sync::Mutex<crate::session_hub::RunOutputPairReader>,
}

impl std::fmt::Debug for DaemonProviderRebindResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonProviderRebindResolver")
            .finish_non_exhaustive()
    }
}

impl DaemonProviderRebindResolver {
    pub(crate) fn new(
        store: HubStoreHandle,
        run_id: RunId,
        factory: Arc<dyn ProviderFactory>,
        metadata: SessionMetadataV1,
        web_degrade: WebCapabilityDegrade,
    ) -> Self {
        let run_pair_reader = crate::session_hub::RunOutputPairReader::new(
            store.session_id().clone(),
            run_id.clone(),
        );
        Self {
            store,
            run_id,
            factory,
            metadata: std::sync::Mutex::new(metadata),
            turn_selection: None,
            web_degrade,
            // The first boundary also consults durable state after a restart,
            // where the process-local revision counter starts at zero.
            seen_revision: AtomicU64::new(0),
            active_no_auth: AtomicBool::new(false),
            parked_selection_pending: AtomicBool::new(false),
            parked_alternate_pending: AtomicBool::new(false),
            parked_limit: std::sync::Mutex::new(None),
            parked_resolution: tokio::sync::Mutex::new(None),
            initialized: AtomicBool::new(false),
            quota_budget_owned: AtomicBool::new(false),
            run_pair_reader: tokio::sync::Mutex::new(run_pair_reader),
        }
    }

    pub(super) fn with_run_pair_reader(
        mut self,
        reader: crate::session_hub::RunOutputPairReader,
    ) -> Result<Self, HaiderError> {
        if !reader.belongs_to(self.store.session_id(), &self.run_id) {
            return Err(HaiderError::new(
                ErrorCode::Internal,
                "selection reader belongs to a different session or run",
                false,
            ));
        }
        *self.run_pair_reader.get_mut() = reader;
        Ok(self)
    }

    async fn dispatch_budget_with_input(
        &self,
        provider: &str,
        model: &str,
        account: Option<&haider_protocol::ids::CredentialAlias>,
        ceiling: u64,
        input_tokens: &(dyn Fn() -> u64 + Send + Sync),
    ) -> Result<u64, HaiderError> {
        let Some(pair) = self.current_run_output_pair().await? else {
            return Err(HaiderError::new(
                ErrorCode::RunNotActive,
                "quota wait dispatch has no active run",
                false,
            ));
        };
        if !pair.quota_budget_owned {
            return Ok(ceiling);
        }
        let mut metadata = self.active_metadata().await?;
        pair.restore_metadata(&mut metadata)?;
        if pair.provider != provider || pair.model_coordinate() != model {
            return Err(HaiderError::new(
                ErrorCode::RunNotActive,
                "quota wait dispatch route differs from the admitted run",
                false,
            ));
        }
        self.store
            .hub()
            .quota_dispatch_budget(
                &metadata,
                account.map(haider_protocol::ids::CredentialAlias::as_str),
                pair.budget_ceiling(),
                input_tokens(),
            )
            .await
    }

    async fn current_run_output_pair(
        &self,
    ) -> Result<Option<crate::session_hub::ActiveRunOutputPairSnapshot>, HaiderError> {
        let mut reader = self.run_pair_reader.lock().await;
        self.store
            .hub()
            .run_output_pair_with_reader(&mut reader)
            .await
    }

    async fn active_metadata(&self) -> Result<SessionMetadataV1, HaiderError> {
        // Automatic switches publish the active run's route to this shared
        // context. The resolver's last refresh may predate that switch.
        if let Some(selection) = &self.turn_selection {
            return Ok(selection.lock().await.clone());
        }
        self.metadata
            .lock()
            .map(|metadata| metadata.clone())
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "session provider binding is unavailable",
                    false,
                )
            })
    }

    pub(super) fn with_active_no_auth(self, active_no_auth: bool) -> Self {
        self.active_no_auth.store(active_no_auth, Ordering::Release);
        self
    }

    pub(super) fn with_turn_selection(
        mut self,
        selection: Arc<tokio::sync::Mutex<SessionMetadataV1>>,
    ) -> Self {
        self.turn_selection = Some(selection);
        self
    }
}

#[async_trait]
impl haider_core::ProviderRebindResolver for DaemonProviderRebindResolver {
    fn dispatch_budget_owned(&self) -> bool {
        self.quota_budget_owned.load(Ordering::Acquire)
    }

    async fn dispatch_budget(
        &self,
        provider: &str,
        model: &str,
        account: Option<&haider_protocol::ids::CredentialAlias>,
        ceiling: u64,
        input_tokens: u64,
    ) -> Result<u64, HaiderError> {
        self.dispatch_budget_with_input(provider, model, account, ceiling, &|| input_tokens)
            .await
    }

    async fn dispatch_budget_for_request(
        &self,
        provider: &str,
        model: &str,
        account: Option<&haider_protocol::ids::CredentialAlias>,
        ceiling: u64,
        input_tokens: &(dyn Fn() -> u64 + Send + Sync),
    ) -> Result<u64, HaiderError> {
        self.dispatch_budget_with_input(provider, model, account, ceiling, input_tokens)
            .await
    }

    async fn parked_selection_changed(
        &self,
        current_model: &str,
        current_account: Option<&haider_protocol::ids::CredentialAlias>,
        limited_window: &str,
    ) -> Result<bool, HaiderError> {
        let mut fresh = self.active_metadata().await?;
        restore_quota_wait_choice(&self.store, &self.run_id, &mut fresh).await?;
        let previous = self.active_metadata().await?;
        let selected_account = if let Some(alias) = fresh.account_alias.as_deref() {
            Some(alias.to_owned())
        } else {
            self.store
                .hub()
                .accounts()
                .map_err(hub_error)?
                .and_then(|facade| facade.management.read())
                .and_then(|view| {
                    view.descriptors.into_iter().find(|descriptor| {
                        descriptor.provider == fresh.provider && descriptor.active
                    })
                })
                .map(|descriptor| descriptor.alias.as_str().to_owned())
        };
        let account_changed = selected_account
            .as_deref()
            .is_some_and(|selected| Some(selected) != current_account.map(|alias| alias.as_str()));
        let provider_changed = fresh.provider != previous.provider
            || fresh.provider_rebind_id != previous.provider_rebind_id;
        let model_changed = fresh.model_coordinate() != current_model;
        if !account_changed && !provider_changed && !model_changed {
            self.parked_selection_pending
                .store(false, Ordering::Release);
            return Ok(false);
        }
        self.parked_selection_pending.store(true, Ordering::Release);
        self.parked_alternate_pending
            .store(false, Ordering::Release);
        // A selection inside the exhausted window takes effect at reset;
        // it cannot bypass the account's durable quota restriction.
        Ok(account_changed
            || provider_changed
            || (model_changed
                && !haider_accounts::limited_window_covers_model(
                    Some(limited_window),
                    Some(fresh.model_coordinate()),
                )))
    }

    async fn record_usage_park(
        &self,
        account: &haider_protocol::ids::CredentialAlias,
        limit: &haider_provider::UsageLimitInfo,
        quota_account: Option<&haider_core::UsageMeterAccount>,
    ) -> Result<(), HaiderError> {
        self.parked_alternate_pending
            .store(false, Ordering::Release);
        let health_at_park = self
            .factory
            .record_usage_park(account.as_str(), limit, quota_account)
            .await?;
        *self.parked_limit.lock().map_err(|_| {
            HaiderError::new(
                ErrorCode::Internal,
                "parked usage window is unavailable",
                false,
            )
        })? = Some(ParkedUsageAccount {
            account: account.clone(),
            limit: limit.clone(),
            health_at_park,
        });
        Ok(())
    }

    async fn parked_account_resume_cause(
        &self,
        current_account: Option<&haider_protocol::ids::CredentialAlias>,
        quota_account: Option<&haider_core::UsageMeterAccount>,
    ) -> Result<Option<haider_protocol::state::RunResumeCauseV1>, HaiderError> {
        if self.active_no_auth.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut fresh = self.active_metadata().await?;
        restore_quota_wait_choice(&self.store, &self.run_id, &mut fresh).await?;
        // Same-alias replacement and receipt reconciliation are route changes
        // even when the session's selection revision is unchanged.
        let current_quota = self.factory.quota_account_for_wait(&fresh).await?;
        if haider_core::UsageMeterAccount::context_changed(quota_account, current_quota.as_ref()) {
            self.parked_alternate_pending
                .store(false, Ordering::Release);
            self.parked_selection_pending.store(true, Ordering::Release);
            return Ok(Some(haider_protocol::state::RunResumeCauseV1::Switch));
        }
        let parked_limit = self
            .parked_limit
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "parked usage window is unavailable",
                    false,
                )
            })?
            .clone();
        let cause = match current_account {
            Some(account) => {
                self.factory
                    .parked_account_resume_cause(
                        &fresh,
                        account.as_str(),
                        parked_limit.as_ref().map(|parked| &parked.limit),
                        current_quota.as_ref(),
                        parked_limit
                            .as_ref()
                            .and_then(|parked| parked.health_at_park.as_ref()),
                    )
                    .await
            }
            None => None,
        };
        self.parked_alternate_pending.store(
            cause == Some(haider_protocol::state::RunResumeCauseV1::AccountRotated),
            Ordering::Release,
        );
        if cause.is_some() {
            self.parked_selection_pending.store(true, Ordering::Release);
        }
        Ok(cause)
    }

    async fn revalidate_resume(&self) -> Result<(), HaiderError> {
        if !self.parked_selection_pending.load(Ordering::Acquire) {
            // A deadline reset must retain the active adapter's frozen trust
            // before a fresh credential could resolve to different permissions.
            let provider = self.active_metadata().await?.provider;
            let policy = self
                .store
                .hub()
                .provider_lockdown_policy_for_active(
                    &provider,
                    self.active_no_auth.load(Ordering::Acquire),
                )
                .map_err(hub_error)?;
            if limit_resume_lockdown_changed(
                self.store
                    .hub()
                    .bound_session_lockdown_blocking(self.store.session_id())
                    .await
                    .map_err(hub_error)?,
                &provider,
                policy,
            ) {
                return Err(HaiderError::new(
                    ErrorCode::PermissionDenied,
                    "provider lockdown changed while the run waited for a usage reset",
                    false,
                ));
            }
        }
        // A deadline reset and a provider switch admit the same quota route.
        // Resolve its actual producer before saving the admission coordinate.
        self.parked_selection_pending.store(true, Ordering::Release);
        let _selection = self
            .store
            .hub()
            .lock_workflow_selection(self.store.session_id())
            .await;
        let mut fresh = self.active_metadata().await?;
        let (rebind_seq, ceiling) =
            budget_recovered_quota_selection(&self.store, &self.run_id, &mut fresh).await?;
        let parked = self
            .parked_limit
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "parked usage window is unavailable",
                    false,
                )
            })?
            .clone();
        let resolved = if self.parked_alternate_pending.load(Ordering::Acquire)
            && let Some(parked) = parked
        {
            match self
                .factory
                .resolve_for_usage_resume(
                    &fresh,
                    self.web_degrade,
                    parked.account.as_str(),
                    &parked.limit,
                )
                .await
            {
                Err(error) if error.retryable && error.code == ErrorCode::CredentialLimited => {
                    self.parked_selection_pending
                        .store(false, Ordering::Release);
                    self.parked_alternate_pending
                        .store(false, Ordering::Release);
                    *self.parked_resolution.lock().await = None;
                    return Err(error);
                }
                result => result?,
            }
        } else {
            self.factory
                .resolve_for_quota_resume(&fresh, self.web_degrade)
                .await?
        };
        validate_resolved_provider(&fresh, &resolved)?;
        capture_quota_catalog_coordinate(&self.store, &self.run_id, &mut fresh, &resolved).await?;
        self.store
            .hub()
            .validate_quota_admission(&mut fresh, resolved.account_alias.as_deref(), ceiling)
            .await?;
        let policy = self
            .store
            .hub()
            .provider_lockdown_policy_for_active(&resolved.provider_name, resolved.active_no_auth)
            .map_err(hub_error)?;
        let frozen = self
            .store
            .hub()
            .bound_session_lockdown_blocking(self.store.session_id())
            .await
            .map_err(hub_error)?;
        if frozen.is_none() {
            return Err(HaiderError::new(
                ErrorCode::Busy,
                "provider rebind would change the active run's frozen provider trust",
                true,
            ));
        }
        if limit_resume_lockdown_changed(frozen, &resolved.provider_name, policy) {
            return Err(HaiderError::new(
                ErrorCode::PermissionDenied,
                "selected provider changes frozen trust while waiting for usage reset",
                false,
            ));
        }
        let epoch = self
            .store
            .commit_quota_resolved_route(
                &self.run_id,
                &fresh,
                resolved.account_alias.as_deref(),
                rebind_seq,
                ceiling,
            )
            .await?;
        fresh.selection_epoch = Some(epoch);
        fresh
            .resolved_route_alias
            .clone_from(&resolved.account_alias);
        fresh.resolved_route_seen = true;
        self.quota_budget_owned.store(true, Ordering::Release);
        *self.parked_resolution.lock().await = Some(AdmittedQuotaRoute {
            metadata: fresh,
            resolved,
            rebind_seq,
        });
        Ok(())
    }

    async fn refresh(
        &self,
        current_model: &str,
        reasoning_settings: &str,
    ) -> Result<Option<haider_core::ProviderRebindTarget>, HaiderError> {
        let revision = self.store.hub().provider_rebind_revision();
        let parked_selection = self.parked_selection_pending.load(Ordering::Acquire);
        if !parked_selection
            && self.initialized.load(Ordering::Acquire)
            && revision == self.seen_revision.load(Ordering::Acquire)
        {
            return Ok(None);
        }
        let (mut metadata, active_pair) = {
            let _selection = self
                .store
                .hub()
                .lock_workflow_selection(self.store.session_id())
                .await;
            let pair = self.current_run_output_pair().await?;
            let metadata = if parked_selection {
                match self
                    .parked_resolution
                    .lock()
                    .await
                    .as_ref()
                    .filter(|checked| {
                        pair.as_ref()
                            .is_none_or(|pair| checked.rebind_seq == pair.latest_rebind_seq)
                    }) {
                    Some(checked) => checked.metadata.clone(),
                    None => {
                        let mut metadata = self.active_metadata().await?;
                        restore_quota_wait_choice(&self.store, &self.run_id, &mut metadata).await?;
                        metadata
                    }
                }
            } else {
                fresh_turn_metadata(&self.store).await?
            };
            (metadata, pair)
        };
        self.quota_budget_owned.store(
            parked_selection
                || active_pair
                    .as_ref()
                    .is_some_and(|pair| pair.quota_budget_owned),
            Ordering::Release,
        );
        let previous = self.active_metadata().await?;
        // Model/effort selection retains its existing next-turn contract.
        // This lever changes only the explicitly bound route coordinates.
        if !parked_selection {
            if metadata.model != current_model {
                metadata.resolved_model = None;
            }
            metadata.model = current_model.to_owned();
        }
        let reasoning: serde_json::Value =
            serde_json::from_str(reasoning_settings).unwrap_or(serde_json::Value::Null);
        let prior_effort = reasoning
            .get("effort")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let prior_fast = reasoning
            .get("fast")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if !parked_selection {
            metadata.effort = prior_effort;
            metadata.fast = prior_fast;
            // Ordinary selections configure the next turn. The running turn
            // keeps its durable route unless quota recovery selected a route.
            if let Some(pair) = active_pair.as_ref() {
                pair.restore_route(&mut metadata)?;
                metadata.provider.clone_from(&pair.provider);
                metadata
                    .model_catalog_key
                    .clone_from(&pair.model_catalog_key);
            }
        }
        if !parked_selection
            && (metadata.provider_rebind_id.is_none()
                || previous.provider_rebind_id == metadata.provider_rebind_id)
        {
            self.seen_revision.store(revision, Ordering::Release);
            self.initialized.store(true, Ordering::Release);
            return Ok(None);
        }
        let rebind_seq = active_pair
            .as_ref()
            .map_or(0, |pair| pair.latest_rebind_seq);
        let active_ceiling = active_pair.as_ref().map(|pair| pair.budget_ceiling());
        let recorded_active = active_pair
            .filter(|pair| parked_selection || pair.model_coordinate() == current_model)
            .map(
                |pair| haider_protocol::output_budget::SessionOutputBudgetV1 {
                    max_tokens: pair.max_tokens,
                    source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
                        pair.source,
                        pair.max_tokens,
                    ),
                    clamped: None,
                },
            );
        let validate_budget = recorded_active.is_none();
        if let Some(budget) = recorded_active {
            metadata.max_tokens = budget.max_tokens;
            metadata.max_tokens_source = Some(budget.source);
        }
        if validate_budget
            && !parked_selection
            && let Some(mut view) = self
                .store
                .hub()
                .accounts()
                .map_err(hub_error)?
                .and_then(|accounts| accounts.management.read())
        {
            view.scope_catalog_for_account(&metadata.provider, metadata.account_alias.as_deref());
            let selection = crate::model_select::ModelSelectionAuthority::new(
                self.store.hub().creatable_providers().map_err(hub_error)?,
                Some(view.providers),
            )
            .validate_selection_with_status(
                &previous.provider,
                Some(&metadata.provider),
                &metadata.model,
            )
            .map_err(|refusal| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "provider rebind rejected the active request model: {}",
                        refusal.message()
                    ),
                    false,
                )
            })?;
            // A pending ordinary model selection may differ from this run's
            // active model. The receipt budgets the durable next-turn pair;
            // the refreshed adapter must budget the pair it will dispatch.
            let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
                metadata.max_tokens_source,
                metadata.max_tokens,
            );
            let budget = source.apply(
                selection.max_output_tokens,
                selection.explicit_max_output_tokens,
            );
            // Ordinary rebinds retain their existing budget selection rule.
            // Quota routes carry admission and derive limits at dispatch.
            metadata.max_tokens = budget.max_tokens;
            metadata.max_tokens_source = Some(budget.source);
        }
        // Revalidation may rotate the account actor's active alias. Reuse its
        // resolved target so that the rotation fact is not lost to a second
        // resolution of the now-active alternate.
        let cached = self
            .parked_resolution
            .lock()
            .await
            .take()
            .filter(|checked| checked.rebind_seq == rebind_seq);
        let prior_rotation = cached
            .as_ref()
            .and_then(|checked| checked.resolved.initial_rotation.clone());
        let resolved = match cached {
            Some(checked) => checked.resolved,
            _ => {
                if parked_selection {
                    self.factory
                        .resolve_for_quota_resume(&metadata, self.web_degrade)
                        .await?
                } else {
                    self.factory
                        .resolve_for_turn_with_web(&metadata, self.web_degrade)
                        .await?
                }
            }
        };
        validate_resolved_provider(&metadata, &resolved)?;
        let capabilities = resolved.provider.capabilities().await;
        let frozen = self
            .store
            .hub()
            .bound_session_lockdown_blocking(self.store.session_id())
            .await
            .map_err(hub_error)?;
        if parked_selection {
            capture_quota_catalog_coordinate(&self.store, &self.run_id, &mut metadata, &resolved)
                .await?;
            self.store
                .hub()
                .validate_quota_admission(
                    &mut metadata,
                    resolved.account_alias.as_deref(),
                    active_ceiling.unwrap_or(previous.max_tokens),
                )
                .await?;
        }
        // Account/registry state can change after the RPC validated it.
        // Recheck the ACTUAL resolved adapter against the active run ceiling
        // before returning any replacement to core.
        let policy = self
            .store
            .hub()
            .provider_lockdown_policy_for_active(&resolved.provider_name, resolved.active_no_auth)
            .map_err(hub_error)?;
        if !frozen.as_ref().is_some_and(|(provider, frozen)| {
            frozen.binding_bits() == policy.binding_bits()
                && (!frozen.is_lockdown() || provider == &resolved.provider_name)
        }) {
            return Err(HaiderError::new(
                ErrorCode::Busy,
                "provider rebind would change the active run's frozen provider trust",
                true,
            ));
        }
        // Publish the actual route under the captured selection epoch before
        // returning the adapter. A diverged route remains owned by this run.
        let epoch = if parked_selection {
            self.store
                .commit_quota_resolved_route(
                    &self.run_id,
                    &metadata,
                    resolved.account_alias.as_deref(),
                    rebind_seq,
                    active_ceiling.unwrap_or(metadata.max_tokens),
                )
                .await?
        } else {
            self.store
                .commit_turn_provider_route(&self.run_id, &metadata, &resolved)
                .await?
        };
        metadata.selection_epoch = Some(epoch);
        metadata
            .resolved_route_alias
            .clone_from(&resolved.account_alias);
        metadata.resolved_route_seen = true;
        let request_state = provider_derived_request_state(
            &resolved.provider_name,
            &capabilities,
            self.web_degrade,
        );
        let auth_scope = credential_surface_name(resolved.provider.credential_surface()).to_owned();
        let route_epoch = metadata.provider_rebind_id.clone().unwrap_or_else(|| {
            format!(
                "parked-selection:{}:{}:{}",
                metadata.provider,
                metadata.model,
                resolved.account_alias.as_deref().unwrap_or("none")
            )
        });
        let preflight_usage_limit = resolved.account_alias.as_deref().and_then(|alias| {
            self.factory
                .limited_usage_limit(&resolved.provider_name, alias, &resolved.model)
        });
        if let Some(selection) = &self.turn_selection {
            // Subsequent ordinary rotations must use this admitted selection,
            // rather than the stale coordinates from initial turn setup.
            *selection.lock().await = metadata.clone();
        }
        let target = haider_core::ProviderRebindTarget {
            preflight_usage_limit,
            provider: resolved.provider,
            provider_name: resolved.provider_name,
            model: parked_selection.then(|| resolved.model.clone()),
            account: resolved
                .account_alias
                .map(haider_protocol::ids::CredentialAlias::new),
            account_incarnation: resolved.account_incarnation,
            quota_account: resolved.quota_account.clone(),
            context_window: resolved.context_window,
            max_tokens: metadata.max_tokens,
            cached_input_is_subset: cached_input_is_subset_for_provider(&metadata.provider),
            provider_request_state: request_state,
            auth_scope,
            // Preserve the factory's retry policy: default-account binding
            // may rotate, while an explicitly pinned route stays pinned.
            attempt_resolver: resolved.attempt_resolver,
            rebind_seq,
            route_epoch,
            initial_rotation: resolved.initial_rotation.or(prior_rotation),
            rotation_budget_consumed: resolved.rotation_budget_consumed,
        };
        self.active_no_auth
            .store(resolved.active_no_auth, Ordering::Release);
        *self.metadata.lock().map_err(|_| {
            HaiderError::new(
                ErrorCode::Internal,
                "session provider binding is unavailable",
                false,
            )
        })? = metadata;
        // Store the revision captured BEFORE resolution. A concurrent newer
        // commit therefore remains visible to the following request.
        self.seen_revision.store(revision, Ordering::Release);
        self.parked_selection_pending
            .store(false, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        Ok(Some(target))
    }
}
