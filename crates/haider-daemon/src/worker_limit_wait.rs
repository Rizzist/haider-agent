//! Re-arm durable usage parks without blocking the supervisor command loop.
use super::*;

pub(super) struct RecoveredLimitWait {
    pub(super) pending: PendingTurn,
    pub(super) reset: Pin<Box<dyn std::future::Future<Output = Result<bool, HaiderError>> + Send>>,
}

pub(super) struct RecoveredLimitWaitContext<'a> {
    pub store: &'a HubStoreHandle,
    pub factory: &'a dyn ProviderFactory,
    pub device_id: &'a DeviceId,
    pub event_ids: &'a EventIdGenerator,
    pub run_id: &'a RunId,
    pub branch_id: Option<&'a BranchId>,
}

/// A recovered unknown-reset wake is itself permission to make one probe.
/// Reapplying its identical preflight descriptor would park again before
/// transport forever. A different selection/window or a newly known future
/// deadline still needs its own preflight wait.
pub(super) fn recovered_probe_preflight_limit(
    selection: Option<&(String, String, Option<String>, String, bool)>,
    resolved: &ResolvedTurnProvider,
    limit: Option<haider_provider::UsageLimitInfo>,
) -> Option<haider_provider::UsageLimitInfo> {
    limit.filter(|limit| {
        limit.resets_at_ms.is_some()
            || !selection.is_some_and(|(provider, account, _, window, _)| {
                provider == &resolved.provider_name
                    && account == resolved.account_alias.as_deref().unwrap_or("unknown")
                    && window == &limit.window
                    && haider_accounts::limited_window_covers_model(
                        Some(window),
                        Some(&resolved.model),
                    )
            })
    })
}

pub(super) async fn recovered_limit_reset(
    wait: &mut Option<RecoveredLimitWait>,
) -> Result<bool, HaiderError> {
    match wait {
        Some(wait) => wait.reset.as_mut().await,
        None => std::future::pending().await,
    }
}

/// Recovered parks stay under the session supervisor, which owns shutdown and
/// cancellation. Re-reading wall time on every tick handles host sleep/wake;
/// an unknown reset re-probes after one minute without a total retry cap.
pub(super) async fn wait_for_recovered_limit_reset(
    context: RecoveredLimitWaitContext<'_>,
    until_ms: Option<u64>,
    parked_selection: Option<&(String, String, Option<String>, String, bool)>,
) -> Result<bool, HaiderError> {
    let RecoveredLimitWaitContext {
        store,
        factory,
        device_id,
        event_ids,
        run_id,
        branch_id,
    } = context;
    if parked_selection.is_some_and(|(_, _, _, _, resumed)| *resumed) {
        // The journal already contains `run_resumed` and `thinking`. A crash
        // before the next durable provider attempt may replay the same turn,
        // but must not emit a second resume event.
        if !matches!(
            durable_run_state(store, run_id).await,
            Some(RunState::Thinking)
        ) {
            return Ok(false);
        }
        let pair = store
            .hub()
            .run_output_pair(store.session_id(), run_id)
            .await?
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::RunNotActive,
                    "quota restart has no admitted run",
                    false,
                )
            })?;
        if !pair.quota_budget_owned {
            let mut metadata = fresh_turn_metadata(store).await?;
            pair.restore_metadata(&mut metadata)?;
            metadata.max_tokens = pair.budget_ceiling();
            let alias = metadata
                .resolved_route_alias
                .clone()
                .or_else(|| parked_selection.map(|(_, account, _, _, _)| account.clone()));
            store
                .commit_quota_resolved_route(
                    run_id,
                    &metadata,
                    alias.as_deref(),
                    pair.latest_rebind_seq,
                    pair.budget_ceiling(),
                )
                .await?;
        }
        return Ok(true);
    }
    let (provider, account, window, source) = match durable_run_state(store, run_id).await {
        Some(RunState::Waiting {
            reason:
                haider_protocol::state::WaitReason::UsageLimit {
                    provider,
                    account,
                    window,
                    source,
                    ..
                },
        }) => (provider, account, window, source),
        Some(RunState::Cancelling) => {
            let mut payloads =
                cancelled_resumption_payloads(store, store.session_id(), run_id).await?;
            payloads.retain(|payload| !matches!(payload, EventPayload::SessionState(_)));
            append_payloads(store, device_id, run_id, branch_id, event_ids, payloads).await?;
            append_session_idle(store, device_id, event_ids, true).await?;
            return Ok(false);
        }
        _ => return Ok(false),
    };
    let recovery_now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0);
    let wake_after_ms = until_ms.map(|until_ms| {
        if until_ms <= recovery_now_ms {
            until_ms
        } else {
            until_ms.saturating_add(haider_protocol::state::limit_wait_jitter_ms(run_id))
        }
    });
    let reprobe_at_ms = recovery_now_ms
        .saturating_add(60_000)
        .saturating_add(haider_protocol::state::limit_wait_jitter_ms(run_id));
    let parked_limit = haider_provider::UsageLimitInfo {
        window: window.clone(),
        resets_at_ms: until_ms,
        source: haider_provider::UsageLimitSource::Unknown,
        credit_offer: false,
    };
    let quota_admitted = store
        .hub()
        .run_output_pair(store.session_id(), run_id)
        .await?
        .is_some_and(|pair| pair.quota_resume_pending);
    let (resume_cause, resolved, mut metadata, rebind_seq, ceiling) = loop {
        let mut resume_cause = if until_ms.is_some() {
            haider_protocol::state::RunResumeCauseV1::Reset
        } else {
            haider_protocol::state::RunResumeCauseV1::Reprobe
        };
        loop {
            // Every retry returns through these checks, including a refused
            // alternate resolution. Account lookups must not postpone the
            // provider's deadline or a durable end of the task.
            if !recovered_limit_wait_is_active(store, device_id, event_ids, run_id, branch_id)
                .await?
            {
                return Ok(false);
            }
            if quota_admitted {
                resume_cause = haider_protocol::state::RunResumeCauseV1::Switch;
                break;
            }
            if let Some((expected_provider, expected_account, expected_model, _window, _)) =
                parked_selection
            {
                let mut fresh = fresh_turn_metadata(store).await?;
                provider_rebind::restore_quota_wait_choice(store, run_id, &mut fresh).await?;
                let selected_account = if let Some(alias) = fresh.account_alias.as_deref() {
                    Some(alias.to_owned())
                } else {
                    store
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
                    .is_some_and(|selected| selected != expected_account.as_str());
                let provider_changed = fresh.provider.as_str() != expected_provider.as_str();
                let model_changed = expected_model
                    .as_ref()
                    .is_some_and(|model| fresh.model_coordinate() != model.as_str());
                let outside_window = !haider_accounts::limited_window_covers_model(
                    Some(&window),
                    Some(fresh.model_coordinate()),
                );
                if account_changed || provider_changed || (model_changed && outside_window) {
                    resume_cause = haider_protocol::state::RunResumeCauseV1::Switch;
                    break;
                }
            }
            let now_ms = unix_time_ms();
            if wake_after_ms.is_some_and(|until_ms| now_ms >= until_ms)
                || (until_ms.is_none() && now_ms >= reprobe_at_ms)
            {
                break;
            }
            let mut fresh = fresh_turn_metadata(store).await?;
            provider_rebind::restore_quota_wait_choice(store, run_id, &mut fresh).await?;
            let quota_account = factory.quota_account_for_wait(&fresh).await?;
            if let Some(meter) = store.hub().usage_report_service().map_err(hub_error)?
                && haider_core::UsageLimitMeter::overage_funded_for_request(
                    meter.as_ref(),
                    &provider,
                    &haider_protocol::ids::CredentialAlias::new(&account),
                    quota_account.as_ref(),
                )
                .await
            {
                resume_cause = haider_protocol::state::RunResumeCauseV1::Reset;
                break;
            }
            let mut fresh = fresh_turn_metadata(store).await?;
            provider_rebind::restore_quota_wait_choice(store, run_id, &mut fresh).await?;
            if let Some(cause) = factory
                .parked_account_resume_cause(
                    &fresh,
                    &account,
                    Some(&parked_limit),
                    quota_account.as_ref(),
                    None,
                )
                .await
            {
                resume_cause = cause;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        // Recovery must perform the same frozen-trust check as a live parked
        // actor before publishing RunResumed. Otherwise a daemon restart could
        // announce a resume on a provider that became disallowed while down.
        let (fresh, rebind_seq, ceiling) = {
            let _selection = store
                .hub()
                .lock_workflow_selection(store.session_id())
                .await;
            let mut fresh = fresh_turn_metadata(store).await?;
            let (rebind_seq, ceiling) =
                provider_rebind::budget_recovered_quota_selection(store, run_id, &mut fresh)
                    .await?;
            (fresh, rebind_seq, ceiling)
        };
        let resolved = if resume_cause == haider_protocol::state::RunResumeCauseV1::AccountRotated {
            factory
                .resolve_for_usage_resume(
                    &fresh,
                    WebCapabilityDegrade::default(),
                    &account,
                    &parked_limit,
                )
                .await
        } else {
            factory
                .resolve_for_quota_resume(&fresh, WebCapabilityDegrade::default())
                .await
        };
        let resolved = match resolved {
            Err(error)
                if resume_cause == haider_protocol::state::RunResumeCauseV1::AccountRotated
                    && error.retryable
                    && error.code == ErrorCode::CredentialLimited =>
            {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            result => result?,
        };
        break (resume_cause, resolved, fresh, rebind_seq, ceiling);
    };
    provider_rebind::validate_resolved_provider(&metadata, &resolved)?;
    provider_rebind::capture_quota_catalog_coordinate(store, run_id, &mut metadata, &resolved)
        .await?;
    // Provider/policy resolution above can await while a cancellation commits.
    // The reset deadline must not win over that durable cancellation.
    if !recovered_limit_wait_is_active(store, device_id, event_ids, run_id, branch_id).await? {
        return Ok(false);
    }
    loop {
        let checked = store
            .hub()
            .validate_quota_admission(&mut metadata, resolved.account_alias.as_deref(), ceiling)
            .await?;
        if !recovered_limit_wait_is_active(store, device_id, event_ids, run_id, branch_id).await? {
            return Ok(false);
        }
        if checked.is_current() {
            break;
        }
    }
    let policy = store
        .hub()
        .provider_lockdown_policy_for_active(&resolved.provider_name, resolved.active_no_auth)
        .map_err(hub_error)?;
    if provider_rebind::limit_resume_lockdown_changed(
        store
            .hub()
            .bound_session_lockdown_blocking(store.session_id())
            .await
            .map_err(hub_error)?,
        &resolved.provider_name,
        policy,
    ) {
        let error = HaiderError::new(
            ErrorCode::PermissionDenied,
            "provider lockdown changed while the run waited for a usage reset",
            false,
        );
        let mut payloads =
            failed_resumption_payloads(store, store.session_id(), run_id, &error).await?;
        payloads.retain(|payload| !matches!(payload, EventPayload::SessionState(_)));
        append_payloads(store, device_id, run_id, branch_id, event_ids, payloads).await?;
        append_session_idle(store, device_id, event_ids, true).await?;
        return Ok(false);
    }
    // Persist the admitted pair before announcing resume. Startup and a crash
    // between resume and dispatch must both recover this same run-owned route.
    store
        .commit_quota_resolved_route(
            run_id,
            &metadata,
            resolved.account_alias.as_deref(),
            rebind_seq,
            ceiling,
        )
        .await?;
    let mut payloads = Vec::new();
    if let Some(rotation) = resolved.initial_rotation {
        payloads.push(EventPayload::Rotation(rotation));
    }
    payloads.extend([
        EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
            cause: resume_cause,
            until_ms,
            window,
            source,
            provider,
            account,
        }),
        EventPayload::RunState(RunState::Thinking),
    ]);
    append_payloads(store, device_id, run_id, branch_id, event_ids, payloads).await?;
    Ok(true)
}

async fn recovered_limit_wait_is_active(
    store: &HubStoreHandle,
    device_id: &DeviceId,
    event_ids: &EventIdGenerator,
    run_id: &RunId,
    branch_id: Option<&BranchId>,
) -> Result<bool, HaiderError> {
    match durable_run_state(store, run_id).await {
        Some(RunState::Waiting {
            reason: haider_protocol::state::WaitReason::UsageLimit { .. },
        }) => Ok(true),
        Some(RunState::Cancelling) => {
            let mut payloads =
                cancelled_resumption_payloads(store, store.session_id(), run_id).await?;
            payloads.retain(|payload| !matches!(payload, EventPayload::SessionState(_)));
            append_payloads(store, device_id, run_id, branch_id, event_ids, payloads).await?;
            append_session_idle(store, device_id, event_ids, true).await?;
            Ok(false)
        }
        _ => Ok(false),
    }
}
