//! Select the route owned by this quota wait, never today's next-turn intent.
use super::*;

struct QuotaCatalogSelection {
    model: crate::model_select::ValidatedModelSelection,
    publication: crate::accounts::ManagementPublication,
    account_scoped: bool,
}

fn catalog_has_model_limits(models: &[haider_provider::DiscoveredModel], selected: &str) -> bool {
    models.iter().any(|model| {
        model.slug == selected
            && model.visible
            && model.max_output_tokens.is_some_and(|maximum| maximum > 0)
            && model.context_window.is_some_and(|window| window > 1)
    })
}

// Raw declarations and the published summary can straddle a publication.
// Neither may widen the other's current bounds or restore lost membership.
fn bound_projected_catalog_limits(
    summary: &mut haider_rpc::ProviderSummaryWire,
    selected: &str,
    models: &[haider_provider::DiscoveredModel],
) {
    let Some(raw) = models.iter().find(|model| model.slug == selected) else {
        return;
    };
    let Some(projected) = summary
        .model_details
        .iter_mut()
        .find(|model| model.name == selected)
    else {
        return;
    };
    projected.max_output_tokens = projected
        .max_output_tokens
        .zip(raw.max_output_tokens)
        .map(|(projected, raw)| projected.min(raw));
    projected.context_window = projected
        .context_window
        .zip(raw.context_window)
        .map(|(projected, raw)| projected.min(raw));
}

fn unavailable_catalog_limits() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog changed or no longer has the selected model's limits; refresh models and reselect",
        false,
    )
}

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
        let custom = view.catalog_profiles.get(provider).is_some_and(|profile| {
            profile.provenance == crate::provider_registry::ProviderProvenance::Custom
        });
        let negative = key
            .as_ref()
            .is_some_and(|key| view.has_negative_catalog_evidence(key));
        let Some(summary) = view
            .providers
            .iter_mut()
            .find(|row| row.provider == *provider)
        else {
            return Ok(());
        };
        let accounts = self
            .accounts()
            .map_err(|error| HaiderError::new(ErrorCode::Internal, error.to_string(), false))?;
        if custom && !summary.catalog_is_account_scoped() {
            // A keyless custom catalog is shared, but its limits are still
            // declarations from this endpoint. It cannot borrow maintained
            // limits for a similarly named model or an unlisted wire id.
            let selected = summary
                .canonical_model_selector(metadata.model_coordinate())
                .to_owned();
            let inventory = accounts
                .as_ref()
                .and_then(|accounts| accounts.management.catalog_inventory(provider));
            let valid = inventory.as_ref().is_some_and(|inventory| match inventory {
                crate::provider_registry::ProviderInventory::Fetched { models, .. }
                | crate::provider_registry::ProviderInventory::Stale { models, .. } => {
                    if !catalog_has_model_limits(models, &selected) {
                        return false;
                    }
                    bound_projected_catalog_limits(summary, &selected, models);
                    true
                }
                _ => false,
            });
            return if valid {
                Ok(())
            } else {
                Err(unavailable_catalog_limits())
            };
        }
        // Account activation clears the shared live inventory. Its exact
        // producer's durable catalog remains usable unless rejected or unsupported.
        let cleared = !negative
            && matches!(summary.inventory, haider_rpc::ModelInventoryWire::Static)
            && accounts
                .as_ref()
                .and_then(|accounts| accounts.management.catalog_inventory(provider))
                .is_some_and(|inventory| {
                    matches!(
                        inventory,
                        crate::provider_registry::ProviderInventory::NeverFetched
                    )
                });
        // Negative evidence remains authoritative. An admitted coordinate
        // cannot be relabelled with a replacement account or endpoint.
        if !summary.catalog_is_account_scoped()
            || !(cleared
                || matches!(
                    summary.inventory,
                    haider_rpc::ModelInventoryWire::NeverFetched
                        | haider_rpc::ModelInventoryWire::Fetched { .. }
                        | haider_rpc::ModelInventoryWire::Stale { .. }
                ))
            || metadata.model_catalog_key.as_ref().is_some_and(|admitted| {
                summary
                    .catalog_scope
                    .as_ref()
                    .is_none_or(|scope| &scope.key != admitted)
            })
        {
            return Ok(());
        }
        let Some(key) = key else {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog is unavailable; refresh models for the selected account",
                true,
            ));
        };
        let Some(profile) = view.catalog_profiles.get(provider) else {
            return Ok(());
        };
        let owned_live = || {
            let inventory = accounts.as_ref()?.management.catalog_inventory(provider)?;
            let owned = match &inventory {
                crate::provider_registry::ProviderInventory::Fetched { owner, .. }
                | crate::provider_registry::ProviderInventory::Stale { owner, .. } => {
                    owner.as_ref() == Some(&key)
                }
                _ => false,
            };
            owned.then_some(inventory)
        };
        // Keep durable restoration behind a foreign publication. Re-read the
        // live source after that await so a newer B catalog always wins.
        let durable = if matches!(
            summary.inventory,
            haider_rpc::ModelInventoryWire::NeverFetched
        ) || owned_live().is_none()
        {
            match self.inner.store.provider_models(key.clone().into()).await? {
                Some(cached) => Some(crate::provider_registry::ProviderInventory::Fetched {
                    owner: Some(key.clone()),
                    models: serde_json::from_str(&cached.models_json).map_err(|error| {
                        HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!("quota wait account catalog is invalid: {error}"),
                            false,
                        )
                    })?,
                    fetched_at_ms: cached.fetched_at_ms,
                }),
                None => None,
            }
        } else {
            None
        };
        let inventory = owned_live().or(durable).ok_or_else(|| HaiderError::new(ErrorCode::ProviderError,
            "quota wait account catalog is unavailable; refresh models for the selected account", true))?;
        let models = match &inventory {
            crate::provider_registry::ProviderInventory::Fetched { models, .. }
            | crate::provider_registry::ProviderInventory::Stale { models, .. } => models,
            _ => {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "quota wait account catalog is unavailable",
                    true,
                ));
            }
        };
        if !catalog_has_model_limits(models, metadata.model_coordinate()) {
            return Err(unavailable_catalog_limits());
        }
        bound_projected_catalog_limits(summary, metadata.model_coordinate(), models);
        // A B-owned projection already carries current membership and
        // visibility. Only rebuild a summary evicted by another account;
        // raw limits must never restore a model that this view removed.
        if !cleared
            && !matches!(
                summary.inventory,
                haider_rpc::ModelInventoryWire::NeverFetched
            )
        {
            return Ok(());
        }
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
        *summary = crate::provider_registry::project_inventory_summary(profile, inventory, ready);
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

    /// Validate current account facts for admission. No effective request budget
    /// is saved: dispatch derives it from a fresh selection and the run ceiling.
    async fn quota_catalog_selection(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        resolved_alias: Option<&str>,
    ) -> Result<Option<QuotaCatalogSelection>, HaiderError> {
        let Some(accounts) = self
            .accounts()
            .map_err(|error| HaiderError::new(ErrorCode::Internal, error.to_string(), false))?
        else {
            if metadata.model_catalog_key.is_some() {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "quota wait account catalog is unavailable; refresh models and reselect",
                    true,
                ));
            }
            return Ok(None);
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
            let account_scoped = view.providers.iter().any(|provider| {
                provider.provider == route.provider && provider.catalog_is_account_scoped()
            });
            let checked = accounts.management.publication(&view);
            let authority = crate::model_select::ModelSelectionAuthority::new(
                self.creatable_providers().map_err(|error| {
                    HaiderError::new(ErrorCode::Internal, error.to_string(), false)
                })?,
                Some(view.providers),
            )
            .scoped_to_session_route(&route, &route.provider);
            if !authority.quota_catalog_has_limits(&route.provider, route.model_coordinate()) {
                return Err(unavailable_catalog_limits());
            }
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
            return Ok(Some(QuotaCatalogSelection {
                model: selection,
                publication: checked,
                account_scoped,
            }));
        }
    }

    pub(crate) async fn validate_quota_admission(
        &self,
        metadata: &mut haider_protocol::session::SessionMetadataV1,
        resolved_alias: Option<&str>,
        ceiling: u64,
    ) -> Result<crate::accounts::ManagementPublication, HaiderError> {
        let selection = self
            .quota_catalog_selection(metadata, resolved_alias)
            .await?;
        metadata.max_tokens = ceiling;
        Ok(selection.map_or_else(Default::default, |checked| checked.publication))
    }

    /// The only derivation of a quota run's effective output budget. Call this
    /// while building its outbound request, including cached and recovered routes.
    pub(crate) async fn quota_dispatch_budget(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        resolved_alias: Option<&str>,
        ceiling: u64,
        input_tokens: u64,
    ) -> Result<u64, HaiderError> {
        let Some(checked) = self
            .quota_catalog_selection(metadata, resolved_alias)
            .await?
        else {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog is unavailable; refresh models and reselect",
                true,
            ));
        };
        // A private catalog needs both the serving account and its admitted
        // producer. An old record without that coordinate cannot authorize a
        // replacement identity merely because it uses the same account alias.
        if checked.account_scoped
            && (resolved_alias.is_none() || metadata.model_catalog_key.is_none())
        {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog is unavailable; refresh models and reselect",
                false,
            ));
        }
        let selection = checked.model;
        let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
            metadata.max_tokens_source,
            metadata.max_tokens,
        );
        let budget = source.apply_to_active(
            ceiling,
            selection.max_output_tokens,
            selection.explicit_max_output_tokens,
        );
        let context_limit = selection.context_window.map_or(u64::MAX, |window| {
            window.saturating_sub(input_tokens.saturating_add(1))
        });
        let effective = ceiling.min(budget.max_tokens).min(context_limit);
        if effective == 0 {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog context limit cannot fit this request; refresh models or select a larger model",
                false,
            ));
        }
        Ok(effective)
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
