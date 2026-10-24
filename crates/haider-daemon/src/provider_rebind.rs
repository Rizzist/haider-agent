//! Request-boundary pickup of durable per-session routing changes.
#[cfg(test)]
#[path = "provider_rebind_tests.rs"]
mod tests;

use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(test)]
pub(crate) fn limited_window_covers_model(window: &str, model: &str) -> bool {
    haider_accounts::limited_window_covers_model(Some(window), Some(model))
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
pub(super) async fn pin_headless_turn_metadata(
    metadata: &mut SessionMetadataV1,
    spec: &HeadlessRunSpecV1,
    store: &HubStoreHandle,
    run_id: &RunId,
) -> Result<(), HaiderError> {
    metadata.model.clone_from(&spec.model);
    metadata.max_tokens = spec.max_output_tokens;
    metadata.effort.clone_from(&spec.effort);
    metadata.fast = spec.fast;
    if metadata.provider_rebind_id.is_none() {
        if metadata.provider != spec.provider {
            metadata.provider_base_url = None;
        }
        metadata.provider.clone_from(&spec.provider);
        return Ok(());
    }
    // An automatic promotion belongs to this run; a mutable session model
    // selection may instead be queued for the next turn. Scan only explicitly
    // rebound runs, leaving ordinary turn startup's reads unchanged.
    let mut cursor = 0;
    loop {
        let page = store
            .read_for(
                haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                store.session_id(),
                cursor,
                256,
            )
            .await?;
        let page_len = page.len();
        for envelope in page {
            cursor = envelope.seq;
            if envelope.run_id.as_ref() != Some(run_id) {
                continue;
            }
            let Ok(EventPayload::Item(ItemEvent::Completed {
                item: TurnItem::Extension { kind, data },
                ..
            })) = envelope.payload.decode_event()
            else {
                continue;
            };
            if kind == "provider_pair_switch_v1"
                && data
                    .get("to_provider")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|provider| !provider.is_empty())
                && let Some(model) = data
                    .get("to_model")
                    .and_then(serde_json::Value::as_str)
                    .filter(|model| !model.is_empty())
            {
                metadata.model = model.to_owned();
            }
        }
        if page_len < 256 {
            return Ok(());
        }
    }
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

/// Recovery performs the same frozen-policy check, then publishes the binding
/// and active boundary with one durable replacement before the turn proceeds.
pub(super) fn rebound_active_turn_lockdown_snapshot(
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
            // A recovered explicit Full rebind intentionally keeps the
            // accepted run's original authority identity. Its binding is
            // already durable, so only activation remains to persist.
            hub.activate_lockdown_turn(session_id, run_id)
                .map_err(hub_error)?;
            return Ok(None);
        }
    }
    active_lockdown_turn_snapshot(hub, session_id, run_id, provider, policy)
}

#[derive(Clone)]
struct ParkedUsageAccount {
    account: haider_protocol::ids::CredentialAlias,
    limit: haider_provider::UsageLimitInfo,
    health_at_park: Option<haider_protocol::credential::CredentialStatus>,
}

pub(super) struct DaemonProviderRebindResolver {
    store: HubStoreHandle,
    factory: Arc<dyn ProviderFactory>,
    metadata: std::sync::Mutex<SessionMetadataV1>,
    turn_selection: Option<Arc<tokio::sync::Mutex<SessionMetadataV1>>>,
    web_degrade: WebCapabilityDegrade,
    seen_revision: AtomicU64,
    active_no_auth: AtomicBool,
    parked_selection_pending: AtomicBool,
    parked_alternate_pending: AtomicBool,
    parked_limit: std::sync::Mutex<Option<ParkedUsageAccount>>,
    parked_resolution: tokio::sync::Mutex<Option<(SessionMetadataV1, ResolvedTurnProvider)>>,
}

impl std::fmt::Debug for DaemonProviderRebindResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonProviderRebindResolver")
            .finish_non_exhaustive()
    }
}

impl DaemonProviderRebindResolver {
    pub(super) fn new(
        store: HubStoreHandle,
        factory: Arc<dyn ProviderFactory>,
        metadata: SessionMetadataV1,
        web_degrade: WebCapabilityDegrade,
    ) -> Self {
        Self {
            store,
            factory,
            metadata: std::sync::Mutex::new(metadata),
            turn_selection: None,
            web_degrade,
            // Start at zero: a commit during turn setup must be picked up
            // even if it preceded construction of this resolver.
            seen_revision: AtomicU64::new(0),
            active_no_auth: AtomicBool::new(false),
            parked_selection_pending: AtomicBool::new(false),
            parked_alternate_pending: AtomicBool::new(false),
            parked_limit: std::sync::Mutex::new(None),
            parked_resolution: tokio::sync::Mutex::new(None),
        }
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
    async fn parked_selection_changed(
        &self,
        current_model: &str,
        current_account: Option<&haider_protocol::ids::CredentialAlias>,
        limited_window: &str,
    ) -> Result<bool, HaiderError> {
        let fresh = fresh_turn_metadata(&self.store).await?;
        let previous = self
            .metadata
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "session provider binding is unavailable",
                    false,
                )
            })?
            .clone();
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
        let model_changed = fresh.model != current_model;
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
                    Some(&fresh.model),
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
        let fresh = fresh_turn_metadata(&self.store).await?;
        // Same-alias replacement and receipt reconciliation are route changes
        // even when the session's selection revision is unchanged.
        let current_quota = self.factory.quota_account(&fresh).await?;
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
        if self.parked_selection_pending.load(Ordering::Acquire) {
            let fresh = fresh_turn_metadata(&self.store).await?;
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
                    .resolve_for_turn_with_web(&fresh, self.web_degrade)
                    .await?
            };
            let policy = self
                .store
                .hub()
                .provider_lockdown_policy_for_active(
                    &resolved.provider_name,
                    resolved.active_no_auth,
                )
                .map_err(hub_error)?;
            if limit_resume_lockdown_changed(
                self.store
                    .hub()
                    .bound_session_lockdown(self.store.session_id())
                    .map_err(hub_error)?,
                &resolved.provider_name,
                policy,
            ) {
                return Err(HaiderError::new(
                    ErrorCode::PermissionDenied,
                    "selected provider changes frozen trust while waiting for usage reset",
                    false,
                ));
            }
            *self.parked_resolution.lock().await = Some((fresh, resolved));
            return Ok(());
        }
        let provider = self
            .metadata
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "session provider binding is unavailable",
                    false,
                )
            })?
            .provider
            .clone();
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
                .bound_session_lockdown(self.store.session_id())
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
        Ok(())
    }

    async fn refresh(
        &self,
        current_model: &str,
        reasoning_settings: &str,
    ) -> Result<Option<haider_core::ProviderRebindTarget>, HaiderError> {
        let revision = self.store.hub().provider_rebind_revision();
        let parked_selection = self.parked_selection_pending.load(Ordering::Acquire);
        if !parked_selection && revision == self.seen_revision.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut metadata = fresh_turn_metadata(&self.store).await?;
        let previous = self
            .metadata
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "session provider binding is unavailable",
                    false,
                )
            })?
            .clone();
        // Model/effort selection retains its existing next-turn contract.
        // This lever changes only the explicitly bound route coordinates.
        if !parked_selection {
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
        }
        if !parked_selection
            && (metadata.provider_rebind_id.is_none()
                || previous.provider_rebind_id == metadata.provider_rebind_id)
        {
            self.seen_revision.store(revision, Ordering::Release);
            return Ok(None);
        }
        if let Some(view) = self
            .store
            .hub()
            .accounts()
            .map_err(hub_error)?
            .and_then(|accounts| accounts.management.read())
        {
            crate::model_select::ModelSelectionAuthority::new(
                self.store.hub().creatable_providers().map_err(hub_error)?,
                view.providers,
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
        }
        // Revalidation may rotate the account actor's active alias. Reuse its
        // resolved target so that the rotation fact is not lost to a second
        // resolution of the now-active alternate.
        let cached = self.parked_resolution.lock().await.take();
        let prior_rotation = cached
            .as_ref()
            .and_then(|(_, resolved)| resolved.initial_rotation.clone());
        let resolved = match cached {
            Some((checked, resolved)) if checked == metadata => resolved,
            _ => {
                self.factory
                    .resolve_for_turn_with_web(&metadata, self.web_degrade)
                    .await?
            }
        };
        if resolved.provider_name != metadata.provider {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "provider rebind resolved a different provider",
                false,
            ));
        }
        // Account/registry state can change after the RPC validated it.
        // Recheck the ACTUAL resolved adapter against the active run ceiling
        // before returning any replacement to core.
        let policy = self
            .store
            .hub()
            .provider_lockdown_policy_for_active(&resolved.provider_name, resolved.active_no_auth)
            .map_err(hub_error)?;
        let frozen = self
            .store
            .hub()
            .bound_session_lockdown(self.store.session_id())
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
        let capabilities = resolved.provider.capabilities().await;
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
                .limited_usage_limit(&resolved.provider_name, alias, &metadata.model)
        });
        // Resolving an unpinned selection can choose a different saved account.
        // Publish that actual route before core can install its adapter or send
        // a request. The store's pair/epoch CAS preserves any newer selection.
        let epoch = self
            .store
            .commit_resolved_route(&metadata, resolved.account_alias.as_deref())
            .await?;
        metadata.selection_epoch = Some(epoch);
        if let Some(selection) = &self.turn_selection {
            // Subsequent ordinary rotations must use this admitted selection,
            // rather than the stale coordinates from initial turn setup.
            *selection.lock().await = metadata.clone();
        }
        let target = haider_core::ProviderRebindTarget {
            preflight_usage_limit,
            provider: resolved.provider,
            provider_name: resolved.provider_name,
            model: parked_selection.then(|| metadata.model.clone()),
            max_tokens: parked_selection.then_some(metadata.max_tokens),
            account: resolved
                .account_alias
                .map(haider_protocol::ids::CredentialAlias::new),
            account_incarnation: resolved.account_incarnation,
            quota_account: resolved.quota_account.clone(),
            context_window: resolved.context_window,
            cached_input_is_subset: cached_input_is_subset_for_provider(&metadata.provider),
            provider_request_state: request_state,
            auth_scope,
            // Preserve the factory's retry policy: default-account binding
            // may rotate, while an explicitly pinned route stays pinned.
            attempt_resolver: resolved.attempt_resolver,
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
        Ok(Some(target))
    }
}
