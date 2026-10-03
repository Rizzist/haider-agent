//! Usage-window interpretation and durable park/resume lifecycle.
use super::*;
use haider_protocol::state::{RunParkedV1, RunResumeCauseV1, RunResumedV1};

impl HarnessActor {
    async fn parked_overage_funded(
        &mut self,
        cancel: &CancelToken,
        account: Option<&CredentialAlias>,
    ) -> Result<bool, DriveError> {
        let provider = self.config.usage_scope.provider.clone();
        let Some(meter) = self.config.usage_limit_meter.clone() else {
            return Ok(false);
        };
        let Some(account) = account else {
            return Ok(false);
        };
        self.await_parked_resolution(cancel, async {
            Ok(meter.overage_funded(&provider, account).await)
        })
        .await
    }

    fn stop_parked_actor(&mut self, cancel: &CancelToken, completed: oneshot::Sender<()>) {
        // Match the idle Stop boundary: reject later submissions and drop any
        // queued commands instead of accepting another turn after shutdown.
        self.commands.close();
        while self.commands.try_recv().is_ok() {}
        cancel.cancel();
        let _ = completed.send(());
    }

    /// Resolver I/O must not hide cancellation or actor shutdown while a run
    /// is parked. Keep servicing the same command channel as the wait timer.
    async fn await_parked_resolution<T>(
        &mut self,
        cancel: &CancelToken,
        resolution: impl std::future::Future<Output = Result<T, HaiderError>>,
    ) -> Result<T, DriveError> {
        tokio::pin!(resolution);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(DriveError::Cancelled),
                command = self.commands.recv() => {
                    match command {
                        None => return Err(DriveError::Cancelled),
                        Some(ActorCommand::Stop { completed }) => {
                            self.stop_parked_actor(cancel, completed);
                            return Err(DriveError::Cancelled);
                        }
                        Some(other) => self.service_command_without_menu(other),
                    }
                }
                result = &mut resolution => return result.map_err(DriveError::Store),
            }
        }
    }

    /// Typed reset first, then the same cached-meter and strict-message fallback
    /// on both HTTP and in-stream failures. This performs no network request.
    pub(super) async fn enrich_usage_limit_fallback(
        &self,
        mut error: ProviderError,
        account: Option<&CredentialAlias>,
    ) -> ProviderError {
        if error.kind == ProviderErrorKind::QuotaExhausted
            && error.presentation.provider_error_type.as_deref() == Some("usage_not_included")
        {
            return error;
        }
        if matches!(
            error.kind,
            ProviderErrorKind::RateLimited | ProviderErrorKind::QuotaExhausted
        ) && let (Some(meter), Some(account)) = (self.config.usage_limit_meter.as_ref(), account)
            && meter
                .overage_funded(&self.config.usage_scope.provider, account)
                .await
        {
            error.usage_limit = None;
            return error;
        }
        if error.kind == ProviderErrorKind::RateLimited
            && error.usage_limit.is_none()
            && self.config.usage_scope.auth_scope != "api_key"
            && let Some(delay_ms) = error
                .retry_after_ms
                .filter(|delay| *delay > MAX_PROVIDER_RETRY_AFTER_MS)
        {
            error = error.with_usage_limit(Some(UsageLimitInfo {
                window: "unknown".to_owned(),
                resets_at_ms: (delay_ms <= 31 * 24 * 60 * 60 * 1_000)
                    .then(|| unix_time_ms().checked_add(delay_ms))
                    .flatten(),
                source: if delay_ms <= 31 * 24 * 60 * 60 * 1_000 {
                    UsageLimitSource::RetryAfter
                } else {
                    UsageLimitSource::Unknown
                },
                credit_offer: false,
            }));
        }
        if matches!(
            error.kind,
            ProviderErrorKind::RateLimited | ProviderErrorKind::QuotaExhausted
        ) && error
            .usage_limit
            .as_ref()
            .is_none_or(|limit| limit.resets_at_ms.is_none())
            && (error.usage_limit.is_some()
                || (error.kind == ProviderErrorKind::QuotaExhausted
                    && error
                        .retry_after_ms
                        .is_none_or(|delay| delay > MAX_PROVIDER_RETRY_AFTER_MS)
                    && self.config.usage_scope.provider
                        == haider_provider::HAIDER_CODE_PROVIDER_NAME))
            && let (Some(meter), Some(account_alias)) =
                (self.config.usage_limit_meter.as_ref(), account)
        {
            let preferred_window = error
                .usage_limit
                .as_ref()
                .map_or("unknown", |limit| limit.window.as_str());
            if let Some(cached) = meter
                .cached_limit(
                    &self.config.usage_scope.provider,
                    account_alias,
                    preferred_window,
                    &self.config.model,
                )
                .await
            {
                if let Some(current) = error.usage_limit.as_mut() {
                    if cached.resets_at_ms.is_some() {
                        current.resets_at_ms = cached.resets_at_ms;
                        current.source = UsageLimitSource::UsageMeter;
                        error.presentation.reset_at_ms = current.resets_at_ms;
                    }
                    if current.window == "unknown" {
                        current.window = cached.window;
                    }
                    current.credit_offer |= cached.credit_offer;
                } else {
                    // The Haider Code quota error establishes exhaustion;
                    // the fresh, non-overage meter supplies its window/reset.
                    // Keep the original quota kind for opt-out.
                    error = error.with_usage_limit(Some(cached));
                }
            }
        }
        let parsed_reset = error.usage_limit_message_reset_ms(unix_time_ms());
        if let Some(limit) = error.usage_limit.as_mut()
            && limit.resets_at_ms.is_none()
            && let Some(reset) = parsed_reset
        {
            limit.resets_at_ms = Some(reset);
            limit.source = UsageLimitSource::MessageParse;
            error.presentation.reset_at_ms = Some(reset);
        }
        error
    }

    /// Journal the park, stay cancellable, and recheck wall time and selection
    /// until reset or an explicit switch. Quota time is outside provider silence.
    pub(super) async fn wait_for_usage_reset(
        &mut self,
        run_id: &RunId,
        cancel: &CancelToken,
        account: Option<&CredentialAlias>,
        limit: &UsageLimitInfo,
    ) -> Result<(), DriveError> {
        if self.parked_overage_funded(cancel, account).await? {
            return Ok(());
        }
        let stale_typed_reset = limit
            .resets_at_ms
            .is_some_and(|until_ms| until_ms <= unix_time_ms());
        let mut effective_limit = limit.clone();
        if stale_typed_reset && self.usage_limit_reprobe_attempt > 1 {
            // Two immediate probes respect a just-passed provider deadline.
            // If the upstream keeps declaring the same past instant, its
            // clock is stale. Retain the live run and use the unknown-reset
            // cadence instead of a tight unbounded request loop.
            effective_limit.resets_at_ms = None;
            effective_limit.source = UsageLimitSource::Unknown;
        }
        if !self.config.limit_wait_enabled
            || self.config.limit_wait_max_ms.is_some_and(|max_ms| {
                effective_limit
                    .resets_at_ms
                    .is_none_or(|until_ms| until_ms.saturating_sub(unix_time_ms()) > max_ms)
            })
        {
            let mut error = ProviderError::new(
                ProviderErrorKind::RateLimited,
                "provider usage window is unavailable",
            )
            .with_usage_limit(Some(effective_limit.clone()));
            if self.config.limit_wait_enabled {
                error.retryable = false;
                error.presentation.subcode =
                    haider_protocol::error::ErrorSubcode::new("limit-wait-exceeded");
            }
            return Err(DriveError::Provider(error));
        }
        if let (Some(resolver), Some(account)) =
            (self.config.provider_rebind_resolver.clone(), account)
        {
            self.await_parked_resolution(
                cancel,
                resolver.record_usage_park(account, &effective_limit),
            )
            .await?;
        }
        let parked = RunParkedV1 {
            until_ms: effective_limit.resets_at_ms,
            window: effective_limit.window.clone(),
            provider: self.config.usage_scope.provider.clone(),
            account: account
                .map_or_else(|| "unknown".to_owned(), |alias| alias.as_str().to_owned()),
            model: Some(self.config.model.clone()),
            source: effective_limit.source,
            credit_offer: effective_limit.credit_offer,
        };
        let waiting = RunState::Waiting {
            reason: WaitReason::UsageLimit {
                until_ms: parked.until_ms,
                window: parked.window.clone(),
                provider: parked.provider.clone(),
                account: parked.account.clone(),
                source: parked.source,
                credit_offer: parked.credit_offer,
            },
        };
        let envelopes = [
            self.uncommitted_envelope(
                run_id,
                EventPayload::RunParked(parked.clone()),
                prompt_omit_render(),
            )
            .map_err(DriveError::Store)?,
            self.uncommitted_envelope(
                run_id,
                EventPayload::RunState(waiting.clone()),
                prompt_omit_render(),
            )
            .map_err(DriveError::Store)?,
        ];
        self.flush_pending_item_delta()
            .await
            .map_err(DriveError::Store)?;
        self.append_and_publish_owned(Vec::from(envelopes))
            .await
            .map_err(DriveError::Store)?;
        self.state.send_replace(Some(waiting));
        let receipt_now_ms = unix_time_ms();
        let wake_after_ms = effective_limit.resets_at_ms.map_or_else(
            || {
                receipt_now_ms
                    .saturating_add(usage_limit_reprobe_delay_ms(
                        self.usage_limit_reprobe_attempt,
                    ))
                    .saturating_add(haider_protocol::state::limit_wait_jitter_ms(run_id))
            },
            |until_ms| {
                if until_ms <= receipt_now_ms {
                    until_ms
                } else {
                    until_ms.saturating_add(haider_protocol::state::limit_wait_jitter_ms(run_id))
                }
            },
        );
        let mut resume_cause = if effective_limit.resets_at_ms.is_some() {
            RunResumeCauseV1::Reset
        } else {
            RunResumeCauseV1::Reprobe
        };
        loop {
            let current_model = self.config.model.clone();
            if let Some(resolver) = self.config.provider_rebind_resolver.clone()
                && self
                    .await_parked_resolution(
                        cancel,
                        resolver.parked_selection_changed(
                            &current_model,
                            account,
                            &effective_limit.window,
                        ),
                    )
                    .await?
            {
                resume_cause = RunResumeCauseV1::Switch;
                break;
            }
            if self.parked_overage_funded(cancel, account).await? {
                resume_cause = RunResumeCauseV1::Reset;
                break;
            }
            if let Some(resolver) = self.config.provider_rebind_resolver.clone()
                && let Some(cause) = self
                    .await_parked_resolution(cancel, resolver.parked_account_resume_cause(account))
                    .await?
            {
                resume_cause = cause;
                break;
            }
            let now_ms = unix_time_ms();
            if wake_after_ms <= now_ms {
                break;
            }
            let remaining_ms = wake_after_ms.saturating_sub(now_ms).min(1_000);
            let sleep = tokio::time::sleep(std::time::Duration::from_millis(remaining_ms));
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(DriveError::Cancelled),
                command = self.commands.recv() => {
                    match command {
                        None => return Err(DriveError::Cancelled),
                        Some(ActorCommand::Stop { completed }) => {
                            self.stop_parked_actor(cancel, completed);
                            return Err(DriveError::Cancelled);
                        }
                        Some(other) => self.service_command_without_menu(other),
                    }
                }
                () = &mut sleep => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(DriveError::Cancelled);
        }
        if let Some(resolver) = self.config.provider_rebind_resolver.clone() {
            self.await_parked_resolution(cancel, resolver.revalidate_resume())
                .await?;
        }
        if cancel.is_cancelled() {
            return Err(DriveError::Cancelled);
        }
        if stale_typed_reset || effective_limit.resets_at_ms.is_none() {
            self.usage_limit_reprobe_attempt = self.usage_limit_reprobe_attempt.saturating_add(1);
        } else {
            self.usage_limit_reprobe_attempt = 0;
        }
        let resumed = RunResumedV1 {
            cause: resume_cause,
            until_ms: parked.until_ms,
            window: parked.window,
            source: parked.source,
            provider: parked.provider,
            account: parked.account,
        };
        let envelopes = [
            self.uncommitted_envelope(
                run_id,
                EventPayload::RunResumed(resumed),
                prompt_omit_render(),
            )
            .map_err(DriveError::Store)?,
            self.uncommitted_envelope(
                run_id,
                EventPayload::RunState(RunState::Thinking),
                prompt_omit_render(),
            )
            .map_err(DriveError::Store)?,
        ];
        self.append_and_publish_owned(Vec::from(envelopes))
            .await
            .map_err(DriveError::Store)?;
        self.state.send_replace(Some(RunState::Thinking));
        Ok(())
    }
}

pub(super) fn usage_limit_reprobe_delay_ms(attempt: u32) -> u64 {
    60_000_u64
        .saturating_mul(1_u64 << attempt.min(5))
        .min(30 * 60_000)
}
