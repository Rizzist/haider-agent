//! Select the route owned by this quota wait, never today's next-turn intent.
use super::*;

/// Only admission bound to this particular quota wait may change its route.
/// Reconstruct the captured route, rather than combining its pair with a newer
/// session route. Explicit rebinds and completed quota admissions are already
/// represented by the active pair.
impl SessionHub {
    /// A foreign publication can evict the selected account's live summary.
    /// Its durable catalog is keyed by descriptor identity and survives restart.
    /// Restore only that owner's facts; current rejection evidence takes priority.
    pub(crate) async fn restore_quota_account_catalog(
        &self,
        view: &mut crate::accounts::ManagementView,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<(), HaiderError> {
        let provider = &metadata.provider;
        let alias = metadata.account_alias.as_deref();
        let key = view.catalog_key_for_account(provider, alias);
        view.scope_catalog_for_account(provider, alias);
        let Some(summary) = view
            .providers
            .iter_mut()
            .find(|row| row.provider == *provider)
        else {
            return Ok(());
        };
        // An owned live catalog, including a newer rejection or missing model,
        // is already authoritative. Never replace it with older positive facts.
        if !summary.catalog_is_account_scoped()
            || !matches!(
                summary.inventory,
                haider_rpc::ModelInventoryWire::NeverFetched
            )
            || metadata.model_catalog_key.as_ref().is_none_or(|admitted| {
                summary
                    .catalog_scope
                    .as_ref()
                    .is_none_or(|scope| &scope.key != admitted)
            })
        {
            return Ok(());
        }
        let Some(key) = key else {
            return Ok(());
        };
        let Some(profile) = view.catalog_profiles.get(provider) else {
            return Ok(());
        };
        let Some(cached) = self.inner.store.provider_models(key.clone().into()).await? else {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog is unavailable; refresh models for the selected account",
                true,
            ));
        };
        let models = serde_json::from_str(&cached.models_json).map_err(|error| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!("quota wait account catalog is invalid: {error}"),
                false,
            )
        })?;
        let scope = summary.catalog_scope.clone();
        let ready = view.descriptors.iter().any(|row| {
            row.provider == *provider
                && alias.map_or(row.active, |alias| row.alias.as_str() == alias)
                && matches!(
                    row.status,
                    haider_protocol::credential::CredentialStatus::Ok
                        | haider_protocol::credential::CredentialStatus::Limited { .. }
                )
        });
        *summary = crate::provider_registry::project_inventory_summary(
            profile,
            crate::provider_registry::ProviderInventory::Fetched {
                owner: Some(key),
                models,
                fetched_at_ms: cached.fetched_at_ms,
            },
            ready,
        );
        summary.catalog_scope = scope;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        summary.project_inventory_at_time(now, &view.descriptors);
        Ok(())
    }

    /// Resolution can rotate or replace the credential after budget validation.
    /// The actual account must still own the admitted catalog before adoption.
    pub(crate) fn validate_quota_resolved_catalog(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        resolved_alias: Option<&str>,
    ) -> Result<(), HaiderError> {
        let Some(expected) = metadata.model_catalog_key.as_deref() else {
            return Ok(());
        };
        let Some(accounts) = self
            .accounts()
            .map_err(|error| HaiderError::new(ErrorCode::Internal, error.to_string(), false))?
        else {
            return Ok(());
        };
        let mut view = accounts.management.read().ok_or_else(|| {
            HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog is unavailable",
                true,
            )
        })?;
        view.scope_catalog_for_account(&metadata.provider, resolved_alias);
        let authority =
            crate::model_select::ModelSelectionAuthority::new(None, Some(view.providers))
                .scoped_to_route(
                    &metadata.provider,
                    metadata.provider_base_url.as_deref(),
                    resolved_alias,
                );
        if !authority.catalog_key_is_current(&metadata.provider, expected) {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait resolved account catalog changed; refresh models and reselect the model",
                false,
            ));
        }
        Ok(())
    }

    /// Budget from the resolved account's current facts. Durable restoration
    /// awaits SQLite, so a publication during that read must restart the check.
    /// Both resume consumers and cached dispatch use this boundary.
    pub(crate) async fn revalidate_quota_budget(
        &self,
        metadata: &mut haider_protocol::session::SessionMetadataV1,
        resolved_alias: Option<&str>,
        ceiling: u64,
    ) -> Result<crate::accounts::ManagementPublication, HaiderError> {
        let Some(accounts) = self
            .accounts()
            .map_err(|error| HaiderError::new(ErrorCode::Internal, error.to_string(), false))?
        else {
            return Ok(Default::default());
        };
        let mut route = metadata.clone();
        route.account_alias = resolved_alias.map(str::to_owned);
        loop {
            self.validate_quota_resolved_catalog(&route, resolved_alias)?;
            let mut view = accounts.management.read().ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "quota wait account catalog is unavailable",
                    true,
                )
            })?;
            let restored = self.restore_quota_account_catalog(&mut view, &route).await;
            // Also discard errors from superseded evidence. An unrelated or
            // growing catalog refresh must not cause a spurious refusal.
            if !accounts.management.is_current(&view) {
                continue;
            }
            restored?;
            let checked = accounts.management.publication(&view);
            let authority = crate::model_select::ModelSelectionAuthority::new(
                self.creatable_providers().map_err(|error| {
                    HaiderError::new(ErrorCode::Internal, error.to_string(), false)
                })?,
                Some(view.providers),
            )
            .scoped_to_session_route(&route, &route.provider);
            if let Some(key) = route.model_catalog_key.as_deref()
                && (!authority.catalog_key_is_current(&route.provider, key)
                    || !authority.quota_catalog_facts_match(
                        &route.provider,
                        route.model_coordinate(),
                        key,
                    ))
            {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "quota wait account catalog changed or no longer has the selected model's limits; refresh models and reselect",
                    false,
                ));
            }
            let selection = authority
                .validate_selection_with_status(
                    &route.provider,
                    Some(&route.provider),
                    route.model_coordinate(),
                )
                .map_err(|refusal| {
                    HaiderError::new(
                        ErrorCode::InvalidArgument,
                        format!("quota wait account catalog: {}", refusal.message()),
                        false,
                    )
                })?;
            let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
                metadata.max_tokens_source,
                metadata.max_tokens,
            );
            let budget = source.apply_to_active(
                ceiling,
                selection.max_output_tokens,
                selection.explicit_max_output_tokens,
            );
            metadata.max_tokens = budget.max_tokens;
            metadata.max_tokens_source = Some(budget.source);
            return Ok(checked);
        }
    }

    /// Bind a choice to the park visible at admission, before asynchronous
    /// work. Freeze the journal head first so pagination cannot pick up a wait
    /// that starts while reading. Untagged older facts remain next-turn intent:
    /// their commit order cannot prove that they were issued for a quota wait.
    pub(crate) async fn capture_quota_wait_choice(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<haider_protocol::session::QuotaWaitChoiceV1>, HaiderError> {
        let through = self.inner.store.latest_seq(session_id).await?;
        let mut cursor = 0;
        let mut source_rebind_seq = 0;
        let mut parked = HashMap::<RunId, u64>::new();
        let mut started = HashMap::<RunId, u64>::new();
        let mut terminal = HashSet::<RunId>::new();
        while cursor < through {
            let page = self
                .inner
                .store
                .read_for(
                    haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                    session_id,
                    cursor,
                    256,
                )
                .await?;
            if page.is_empty() {
                break;
            }
            for event in page {
                cursor = event.seq;
                if cursor > through {
                    break;
                }
                if haider_protocol::session::SessionProviderRebound::from_payload_value(
                    &event.payload,
                )
                .is_some()
                {
                    source_rebind_seq = event.seq;
                }
                let Some(run_id) = event.run_id else {
                    continue;
                };
                match event.payload.decode_event() {
                    Ok(EventPayload::RunParked(_)) => {
                        started.entry(run_id.clone()).or_insert(event.seq);
                        parked.insert(run_id, event.seq);
                    }
                    Ok(EventPayload::RunState(state)) => {
                        if !matches!(state, RunState::Queued) {
                            started.entry(run_id.clone()).or_insert(event.seq);
                        }
                        if state.is_terminal() {
                            terminal.insert(run_id.clone());
                        }
                        if matches!(
                            state,
                            RunState::Waiting {
                                reason: haider_protocol::state::WaitReason::UsageLimit { .. },
                            }
                        ) {
                            parked.entry(run_id).or_insert(event.seq);
                        } else {
                            parked.remove(&run_id);
                        }
                    }
                    Ok(EventPayload::RunResumed(_)) => {
                        parked.remove(&run_id);
                    }
                    _ => {}
                }
            }
        }
        // Match the active-run rule used by run_output_pair. An older parked
        // run cannot claim a choice admitted for a newer, thinking run.
        Ok(started
            .into_iter()
            .filter(|(run_id, _)| !terminal.contains(run_id))
            .max_by_key(|(_, seq)| *seq)
            .and_then(|(run_id, _)| {
                parked.remove(&run_id).map(|parked_seq| {
                    haider_protocol::session::QuotaWaitChoiceV1 {
                        run_id,
                        parked_seq,
                        source_rebind_seq,
                    }
                })
            }))
    }

    pub(crate) async fn restore_quota_wait_choice(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        metadata: &mut haider_protocol::session::SessionMetadataV1,
    ) -> Result<(), HaiderError> {
        let pair = self.run_output_pair(session_id, run_id).await?;
        if let Some(pair) = &pair {
            pair.restore_metadata(metadata)?;
            if pair.quota_resume_pending {
                return Ok(());
            }
        }
        let automatic_runs = self
            .inner
            .store
            .automatic_run_switches(session_id.clone())
            .await?;
        let mut cursor = 0;
        let mut waiting = None;
        let mut choice = None;
        loop {
            let page = self
                .inner
                .store
                .read_for(
                    haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                    session_id,
                    cursor,
                    256,
                )
                .await?;
            let count = page.len();
            for event in page {
                cursor = event.seq;
                if event.run_id.as_ref() == Some(run_id) {
                    match event.payload.decode_event() {
                        Ok(EventPayload::RunParked(_)) => {
                            waiting = Some(event.seq);
                            choice = None;
                        }
                        Ok(EventPayload::RunState(RunState::Waiting {
                            reason: haider_protocol::state::WaitReason::UsageLimit { .. },
                        })) if waiting.is_none() => {
                            waiting = Some(event.seq);
                            choice = None;
                        }
                        Ok(EventPayload::RunResumed(_)) => {
                            waiting = None;
                            choice = None;
                        }
                        Ok(EventPayload::RunState(state)) if state.is_terminal() => {
                            waiting = None;
                            choice = None;
                        }
                        _ => {}
                    }
                }
                if let Some(parked_seq) = waiting
                    && event.payload.get("quota_wait").is_some_and(|owner| {
                        serde_json::from_value::<haider_protocol::session::QuotaWaitChoiceV1>(
                            owner.clone(),
                        )
                        .is_ok_and(|owner| {
                            owner.run_id == *run_id
                                && owner.parked_seq == parked_seq
                                && pair.as_ref().is_some_and(|pair| {
                                    owner.source_rebind_seq == pair.latest_rebind_seq
                                })
                        })
                    })
                    && event.run_id.is_none()
                    && !automatic_runs.contains_key(&event.seq)
                    && pair
                        .as_ref()
                        .is_none_or(|pair| event.seq > pair.latest_rebind_seq)
                    && let Some(selected) =
                        haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                    && !selected.route_only
                {
                    choice = Some((
                        event.seq,
                        selected,
                        event.payload.get("route_snapshot").cloned(),
                    ));
                }
            }
            if count < 256 {
                break;
            }
        }
        if let Some((seq, selected, route)) = choice {
            if let Some(route) = route {
                let route: haider_protocol::session::RunOutputRouteSnapshotV1 =
                    serde_json::from_value(route).map_err(|error| {
                        haider_protocol::session::run_route_history_unavailable(&format!(
                            "invalid quota choice route: {error}"
                        ))
                    })?;
                route.restore(metadata);
            } else {
                // Older model-selection facts still carry the fields needed to
                // reconstruct their route from the admitted run's witness.
                self.inner
                    .store
                    .session_output_pair_at(session_id.clone(), seq)
                    .await?
                    .ok_or_else(|| {
                        haider_protocol::session::run_route_history_unavailable(
                            "quota choice has no historical route",
                        )
                    })?
                    .route
                    .restore(metadata)?;
            }
            metadata.provider = selected.provider;
            metadata.model = selected.model;
            metadata.resolved_model = None;
            metadata.model_catalog_key = selected.model_catalog_key;
        }
        Ok(())
    }
}
