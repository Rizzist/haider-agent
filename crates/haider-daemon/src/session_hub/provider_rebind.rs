//! Receipt-backed per-session endpoint routing. Registry state is never mutated.
#[cfg(test)]
#[path = "provider_rebind_tests.rs"]
mod tests;

use super::*;
use crate::provider_registry::{ProductionProviderEndpointValidator, ProviderEndpointValidator};

type RebindView = Result<crate::accounts::ManagementView, (&'static str, &'static str)>;

impl HubConnection {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn session_provider_rebind(
        &self,
        request_id: RequestId,
        command_id: CommandId,
        session_id: SessionId,
        worker_generation: u64,
        provider: String,
        base_url: Option<String>,
        account: Option<String>,
    ) -> Result<(), SessionHubError> {
        if command_id.as_str().trim().is_empty()
            || provider.trim().is_empty()
            || provider.trim() != provider
            || account
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.trim() != s)
        {
            return self.respond_error(request_id, ERROR_CODE_INVALID_ARGUMENT,
                "provider rebind needs a command id, provider id, and nonempty account when supplied", false, None);
        }
        let request_json = serde_json::json!({
            "session_id": session_id, "worker_generation": worker_generation,
            "provider": provider, "base_url": base_url, "account": account,
        })
        .to_string();
        let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
        // Lost-response replay is independent of later registry/account edits.
        match self
            .hub
            .inner
            .store
            .session_provider_rebind_receipt(
                command_id.0.clone(),
                request_digest.clone(),
                request_json.clone(),
            )
            .await
        {
            Ok(Some(selected)) => return self.respond_provider_rebound(request_id, selected),
            Ok(None) => {}
            Err(error) => return self.respond_turn_error(request_id, error),
        }
        let Some(_) = (match self.hub.session_metadata(&session_id).await {
            Ok(value) => value,
            Err(error) => return self.respond_turn_error(request_id, error),
        }) else {
            return self.respond_error(
                request_id,
                ERROR_CODE_NOT_FOUND,
                "provider rebind requires a session with typed metadata",
                false,
                None,
            );
        };
        // Reject invalid targets before any endpoint probe, then read the
        // account projection again after the network wait.
        if let Err((code, message)) = self.provider_rebind_view(&provider, account.as_deref())? {
            return self.respond_error(request_id, code, message, false, None);
        }
        // Custom endpoint validation probes its inventory over the network.
        // It depends only on the requested route; validate before fencing the
        // mutable session pair, then compute both budgets under the fence.
        let base_url = match base_url {
            None => None,
            Some(url) => {
                #[cfg(test)]
                self.hub.pause_selection_network(&session_id).await;
                match validate_rebind_endpoint(&provider, &url).await {
                    Ok(url) => Some(url),
                    Err(error) => return self.respond_turn_error(request_id, error),
                }
            }
        };
        let _selection = self.hub.lock_workflow_selection(&session_id).await;
        let Some(current) = (match self.hub.session_metadata(&session_id).await {
            Ok(value) => value,
            Err(error) => return self.respond_turn_error(request_id, error),
        }) else {
            return self.respond_error(
                request_id,
                ERROR_CODE_NOT_FOUND,
                "provider rebind requires a session with typed metadata",
                false,
                None,
            );
        };
        let view = match self.provider_rebind_view(&provider, account.as_deref())? {
            Ok(view) => view,
            Err((code, message)) => {
                return self.respond_error(request_id, code, message, false, None);
            }
        };
        let authority = crate::model_select::ModelSelectionAuthority::new(
            self.hub.creatable_providers()?,
            Some(view.providers.clone()),
        )
        .scoped_to_route(&provider, base_url.as_deref(), account.as_deref());
        let validated = match authority.validate_selection_with_status(
            &current.provider,
            Some(&provider),
            current.model_coordinate(),
        ) {
            Ok(selection) => selection,
            Err(refusal) => return self.respond_selection_refusal(request_id, &refusal),
        };
        let budget = super::rpc::reapply_session_output_budget(&current, &validated);
        let active_output_budget =
            if let Some(active) = self.hub.active_run_output_pair(&session_id).await? {
                let selection = match authority.validate_selection_with_status(
                    &active.provider,
                    Some(&provider),
                    active.model_coordinate(),
                ) {
                    Ok(selection) => selection,
                    Err(refusal) => return self.respond_selection_refusal(request_id, &refusal),
                };
                let source = haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
                    active.source,
                    active.max_tokens,
                );
                let model_catalog_key =
                    authority.model_catalog_key(&provider, active.model_coordinate());
                let budget = if active.quota_budget_owned {
                    // Rebinding admits a new route, not a final request budget.
                    // The quota run retains its original ceiling; dispatch reads
                    // this producer's current limits when building the request.
                    haider_protocol::output_budget::SessionOutputBudgetV1 {
                        max_tokens: active.budget_ceiling(),
                        source,
                        clamped: None,
                    }
                } else {
                    source.apply(
                        selection.max_output_tokens,
                        selection.explicit_max_output_tokens,
                    )
                };
                Some(haider_protocol::session::ActiveRunOutputBudgetV1 {
                    run_id: active.run_id,
                    model: active.model,
                    model_catalog_key,
                    budget,
                })
            } else {
                None
            };
        // Admission shares this lock. Compare against the ACTIVE run's
        // frozen ceiling: session.select_model can already describe the next
        // turn, and is not evidence of the current turn's authority.
        let new_no_auth = !view.descriptors.iter().any(|d| {
            d.provider == provider && account.as_ref().map_or(d.active, |a| d.alias.as_str() == a)
        });
        let new_policy = self
            .hub
            .provider_lockdown_policy_for_active(&provider, new_no_auth)?;
        if self.hub.session_has_nonterminal_runs(&session_id).await? {
            let frozen = self
                .hub
                .bound_session_lockdown_blocking(&session_id)
                .await?;
            if !frozen.as_ref().is_some_and(|(old_provider, old_policy)| {
                rebind_matches_frozen_policy(old_provider, *old_policy, &provider, new_policy)
            }) {
                return self.respond_error(request_id, haider_rpc::ERROR_CODE_BUSY,
                    "provider rebind must preserve the active run's frozen provider trust; retry when idle", true, None);
            }
        }
        let command = haider_store::SessionProviderRebindCommand {
            command_id: command_id.0,
            request_digest,
            request_json,
            session_id,
            worker_generation,
            provider,
            base_url,
            account,
            max_tokens: budget.max_tokens,
            max_tokens_source: budget.source,
            clamped: budget.clamped,
            active_output_budget,
            event_id: EventId::new(random_id("session-provider-rebound")?),
            device_id: self.hub.inner.device_id.clone(),
        };
        let selected = match self.hub.rebind_session_provider(command).await {
            Ok(haider_store::SessionProviderRebindOutcome::Committed { selected, .. })
            | Ok(haider_store::SessionProviderRebindOutcome::IdempotentReplay { selected }) => {
                selected
            }
            Err(SessionHubError::Store(error)) => {
                return self.respond_turn_error(request_id, error);
            }
            Err(error) => return Err(error),
        };
        self.respond_provider_rebound(request_id, selected)
    }

    /// Both preflight and post-probe admission use the same account rules.
    fn provider_rebind_view(
        &self,
        provider: &str,
        account: Option<&str>,
    ) -> Result<RebindView, SessionHubError> {
        let Some(mut view) = self
            .hub
            .accounts()?
            .and_then(|facade| facade.management.read())
        else {
            return Ok(Err((
                "provider_unknown",
                "provider registry is unavailable",
            )));
        };
        view.scope_catalog_for_account(provider, account);
        let Some(profile) = view.providers.iter().find(|p| p.provider == provider) else {
            return Ok(Err(("provider_unknown", "provider is not registered")));
        };
        if !profile.enabled {
            return Ok(Err((
                haider_rpc::ERROR_CODE_PROVIDER_UNAVAILABLE,
                "provider is disabled",
            )));
        }
        if let Some(alias) = account {
            let Some(descriptor) = view.descriptors.iter().find(|d| d.alias.as_str() == alias)
            else {
                return Ok(Err(("account_unknown", "account is not registered")));
            };
            if descriptor.provider != provider {
                return Ok(Err((
                    "account_provider_mismatch",
                    "account does not belong to the requested provider",
                )));
            }
        }
        Ok(Ok(view))
    }

    fn respond_provider_rebound(
        &self,
        request_id: RequestId,
        selected: haider_store::ReboundSessionProvider,
    ) -> Result<(), SessionHubError> {
        self.send(WireFrame::Response {
            request_id,
            body: ResponseBody::SessionProviderRebind {
                session_id: selected.session_id,
                provider: selected.provider,
                base_url: selected.base_url,
                account: selected.account,
                selected_seq: selected.selected_seq,
                worker_generation: selected.worker_generation,
                output_budget: (selected.max_tokens != 0).then_some(
                    haider_protocol::output_budget::SessionOutputBudgetV1 {
                        max_tokens: selected.max_tokens,
                        source: selected.max_tokens_source,
                        clamped: selected.clamped,
                    },
                ),
                active_output_budget: selected.active_output_budget,
            },
        })
    }
}

/// Same origin policies as registry configuration. Explicit proxy identity
/// `openai-compatible` also permits a session-only endpoint. Fixed first-party,
/// OAuth and agent-owned adapters cannot redirect their credentials this way.
async fn validate_rebind_endpoint(provider: &str, url: &str) -> Result<String, HaiderError> {
    match provider {
        haider_provider::BEDROCK_PROVIDER_NAME => {
            haider_provider::validate_bedrock_mantle_base_url(url)
                .map_err(|e| HaiderError::new(ErrorCode::InvalidArgument, e.message, false))
        }
        haider_provider::VERTEX_PROVIDER_NAME => {
            haider_provider::validate_vertex_models_base_url(url)
                .map_err(|e| HaiderError::new(ErrorCode::InvalidArgument, e.message, false))
        }
        haider_provider::OPENAI_COMPATIBLE_PROVIDER_NAME => {
            ProductionProviderEndpointValidator.validate(url).await
        }
        id if !haider_provider::BUILTIN_PROVIDER_NAMES.contains(&id) => {
            ProductionProviderEndpointValidator.validate(url).await
        }
        _ => Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            "base_url override is permitted only for registered custom providers, openai-compatible proxies, bedrock and vertex",
            false,
        )),
    }
}

fn rebind_matches_frozen_policy(
    old_provider: &str,
    old_policy: crate::auto_hermetic::ProviderLockdownPolicy,
    provider: &str,
    policy: crate::auto_hermetic::ProviderLockdownPolicy,
) -> bool {
    old_policy.binding_bits() == policy.binding_bits()
        && (!old_policy.is_lockdown() || old_provider == provider)
}
