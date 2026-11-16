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
        let quota_account = self.config.quota_account.clone();
        self.await_parked_resolution(cancel, async {
            Ok(meter
                .overage_funded_for_request(&provider, account, quota_account.as_ref())
                .await)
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

    /// Resolver I/O and dispatch budget reads must remain cancellable. Service
    /// the same command channel as the usage timer, including actor shutdown.
    pub(super) async fn await_parked_resolution<T>(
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

    /// A configured name can alias any native adapter. Opaque replay follows
    /// the resolved adapter's wire family, with the fake adapter preserving
    /// explicit family stand-ins used by deterministic routing fixtures.
    pub(super) async fn resolved_opaque_family(
        &mut self,
        cancel: &CancelToken,
        provider: &Arc<dyn Provider>,
        provider_name: &str,
    ) -> Result<&'static str, DriveError> {
        let capabilities = self
            .await_parked_resolution(cancel, async { Ok(provider.capabilities().await) })
            .await?;
        let family = if capabilities.provider == "fake" {
            provider_name
        } else {
            &capabilities.provider
        };
        Ok(haider_provider::opaque_provider_family(family))
    }

    pub(super) async fn close_usage_interrupted_server_calls(
        &mut self,
        run_id: &RunId,
        calls: &mut HashMap<String, ServerCall>,
    ) -> Result<(), DriveError> {
        let mut pending = calls.drain().collect::<Vec<_>>();
        pending.sort_by(|left, right| left.0.cmp(&right.0));
        for (call_id, call) in pending {
            let message = "The usage window interrupted the provider-hosted tool before a result was received.";
            let result = BoundedResult {
                preview: message.to_owned(),
                truncated: false,
                truncation: None,
                effects: Vec::new(),
                data: None,
                artifact: None,
                images: Vec::new(),
                cursor: None,
                status: ToolResultStatus::Failed,
                reason: Some(message.to_owned()),
                presentation: Some(tool_error_presentation(
                    "usage-limit-interruption",
                    "Provider tool interrupted",
                    message,
                )),
                orchestration: None,
            };
            self.commit_server_tool_row(run_id, &call_id, call, ToolStatus::Failed, &result)
                .await?;
        }
        Ok(())
    }

    /// Close a usage-interrupted round with an additive, old-reader-safe fact.
    /// The compiler, rather than a second in-memory history rule, owns replay.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_automatic_continuation(
        &mut self,
        run_id: &RunId,
        cancel: &CancelToken,
        provider: &Arc<dyn Provider>,
        messages: &mut Vec<Message>,
        stable_history_end: &mut usize,
        current_turn_start: &mut usize,
        latest_compaction_summary_end: &mut Option<usize>,
    ) -> Result<(), DriveError> {
        let mut cursor = 0;
        let mut progress = false;
        let mut incomplete_items = Vec::new();
        loop {
            let page = self
                .store
                .read(&self.config.session_id, cursor, 256)
                .await
                .map_err(DriveError::Store)?;
            if page.is_empty() {
                break;
            }
            for envelope in &page {
                if envelope.run_id.as_ref() != Some(run_id)
                    || envelope.agent_id != self.config.agent_id
                    || envelope.branch_id != self.config.branch_id
                {
                    continue;
                }
                // Preserve native reply-arena handles while inspecting progress;
                // typed opaque decoding would materialize the complete reply.
                if envelope.payload.provider_opaque_data().is_some() {
                    progress = true;
                    continue;
                }
                if let Ok(EventPayload::Item(ItemEvent::Completed { item_id, item })) =
                    envelope.payload.decode_event()
                {
                    match item {
                        TurnItem::Extension { kind, .. } if kind == haider_protocol::item::AUTOMATIC_USAGE_CONTINUATION_EXTENSION_KIND => {
                            progress = false;
                            incomplete_items.clear();
                        }
                        TurnItem::IncompleteAgentMessage { .. } => {
                            progress = true;
                            incomplete_items.push(item_id);
                        }
                        TurnItem::AgentMessage { .. } | TurnItem::Reasoning { .. } | TurnItem::ToolCall { .. } => progress = true,
                        TurnItem::Extension { kind, .. } if kind == haider_protocol::provider::PROVIDER_OPAQUE_EXTENSION_KIND => progress = true,
                        _ => {}
                    }
                }
            }
            cursor = page.last().map_or(cursor, |envelope| envelope.seq);
        }
        if !progress {
            return Ok(());
        }
        let item_id = self.next_item_id();
        self.commit_tree_fragment(
            run_id,
            EventPayload::Item(ItemEvent::Completed {
                item_id,
                item: TurnItem::Extension {
                    kind: haider_protocol::item::AUTOMATIC_USAGE_CONTINUATION_EXTENSION_KIND
                        .to_owned(),
                    data: serde_json::json!({"incomplete_items": incomplete_items}),
                },
            }),
            hidden_prompt_verbatim_render(),
            NodeKind::AssistantCommit {
                text: String::new().into(),
                verdict: VerifyVerdict::NotApplicable,
            },
        )
        .await
        .map_err(DriveError::Store)?;
        let mut projection = if let Some(reader) = self.artifact_reader.as_deref() {
            PromptHistoryCompiler::compile_provider_projection_with_artifacts(
                self.store.as_ref(),
                reader,
                &self.config.session_id,
                self.config.branch_id.as_ref(),
                self.config.agent_id.as_ref(),
                run_id,
            )
            .await
        } else {
            PromptHistoryCompiler::compile_provider_projection(
                self.store.as_ref(),
                &self.config.session_id,
                self.config.branch_id.as_ref(),
                self.config.agent_id.as_ref(),
                run_id,
            )
            .await
        }
        .map_err(DriveError::Store)?;
        if self.config.usage_scope.provider != "fake" {
            let provider_name = self.config.usage_scope.provider.clone();
            let family = self
                .resolved_opaque_family(cancel, provider, &provider_name)
                .await?;
            projection.retain_opaque_family(family);
        }
        *messages = projection.messages;
        *stable_history_end = projection.stable_history_end;
        *current_turn_start = projection.current_user_start;
        *latest_compaction_summary_end = projection.latest_compaction_summary_end;
        Ok(())
    }

    /// Typed reset first, then the same cached-meter and strict-message fallback
    /// on both HTTP and in-stream failures. This performs no network request.
    pub(super) async fn enrich_usage_limit_fallback(
        &mut self,
        cancel: &CancelToken,
        mut error: ProviderError,
        account: Option<&CredentialAlias>,
    ) -> Result<ProviderError, DriveError> {
        if error.kind == ProviderErrorKind::QuotaExhausted
            && error.presentation.provider_error_type.as_deref() == Some("usage_not_included")
        {
            return Ok(error);
        }
        if matches!(
            error.kind,
            ProviderErrorKind::RateLimited | ProviderErrorKind::QuotaExhausted
        ) && let Some(account) = account
            && self.parked_overage_funded(cancel, Some(account)).await?
        {
            error.usage_limit = None;
            return Ok(error);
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
                (self.config.usage_limit_meter.clone(), account)
        {
            let preferred_window = error
                .usage_limit
                .as_ref()
                .map_or("unknown", |limit| limit.window.as_str());
            let provider = self.config.usage_scope.provider.clone();
            let model = self.config.model.clone();
            let quota_account = self.config.quota_account.clone();
            if let Some(cached) = self
                .await_parked_resolution(cancel, async {
                    Ok(meter
                        .cached_limit_for_request(
                            &provider,
                            account_alias,
                            preferred_window,
                            &model,
                            quota_account.as_ref(),
                        )
                        .await)
                })
                .await?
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
        Ok(error)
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
            let quota_account = self.config.quota_account.clone();
            self.await_parked_resolution(
                cancel,
                resolver.record_usage_park(account, &effective_limit, quota_account.as_ref()),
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
        let resume_cause = loop {
            let mut resume_cause = if effective_limit.resets_at_ms.is_some() {
                RunResumeCauseV1::Reset
            } else {
                RunResumeCauseV1::Reprobe
            };
            loop {
                if cancel.is_cancelled() {
                    return Err(DriveError::Cancelled);
                }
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
                let now_ms = unix_time_ms();
                if wake_after_ms <= now_ms {
                    break;
                }
                if self.parked_overage_funded(cancel, account).await? {
                    resume_cause = RunResumeCauseV1::Reset;
                    break;
                }
                let quota_account = self.config.quota_account.clone();
                if let Some(resolver) = self.config.provider_rebind_resolver.clone()
                    && let Some(cause) = self
                        .await_parked_resolution(
                            cancel,
                            resolver.parked_account_resume_cause(account, quota_account.as_ref()),
                        )
                        .await?
                {
                    resume_cause = cause;
                    break;
                }
                let remaining_ms = wake_after_ms.saturating_sub(unix_time_ms()).min(1_000);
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
                match self
                    .await_parked_resolution(cancel, resolver.revalidate_resume())
                    .await
                {
                    Err(DriveError::Store(error))
                        if resume_cause == RunResumeCauseV1::AccountRotated
                            && error.retryable
                            && error.code == ErrorCode::CredentialLimited =>
                    {
                        self.await_parked_resolution(cancel, async {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            Ok(())
                        })
                        .await?;
                        continue;
                    }
                    result => result?,
                }
            }
            if cancel.is_cancelled() {
                return Err(DriveError::Cancelled);
            }
            break resume_cause;
        };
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
