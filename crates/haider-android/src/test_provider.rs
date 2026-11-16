//! Explicit disposable-device fixture. Requires Android FLAG_DEBUGGABLE AND an
//! empty owner-only marker. Release APKs cannot enable it, even with the marker.
use haider_daemon::{
    DaemonDependencies, ProviderFactory, ProviderFactoryConfig, ResolvedTurnProvider,
};
use haider_protocol::{
    error::HaiderError,
    provider::{Block, CapabilityDoc},
    session::SessionMetadataV1,
};
use haider_provider::{
    FakeInputKind, FakeInputOption, FakeProvider, FakeStep, Provider, ProviderError,
    ProviderErrorKind, ProviderStream, TurnRequest,
};
use std::sync::Arc;

pub fn install(dependencies: &mut DaemonDependencies) {
    dependencies.provider_factory = ProviderFactoryConfig::Injected {
        factory: Arc::new(FixtureFactory),
        providers: haider_provider::BUILTIN_PROVIDER_NAMES
            .into_iter()
            .chain(["fake"])
            .map(str::to_owned)
            .collect(),
    };
}

struct FixtureFactory;

fn resolved(metadata: &SessionMetadataV1, provider: Arc<dyn Provider>) -> ResolvedTurnProvider {
    ResolvedTurnProvider {
        model_catalog_key: None,
        provider,
        provider_name: metadata.provider.clone(),
        model: metadata.model.clone(),
        context_window: None,
        account_alias: None,
        account_incarnation: None,
        quota_account: None,
        active_no_auth: true,
        initial_rotation: None,
        rotation_budget_consumed: false,
        attempt_resolver: None,
        compaction_promotion: None,
    }
}

#[async_trait::async_trait]
impl ProviderFactory for FixtureFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        if matches!(
            metadata.model.as_str(),
            "fake-usage-open-tool" | "fake-usage-mixed"
        ) {
            return Ok(resolved(
                metadata,
                Arc::new(UsageFixture {
                    mixed: metadata.model == "fake-usage-mixed",
                }),
            ));
        }
        let mut steps = Vec::new();
        if metadata.model == "fake-needs-input" {
            steps.extend([
                FakeStep::EmitRequestInput {
                    call_id: "integration-input".into(),
                    kind: FakeInputKind::Choice,
                    title: "Continue the integration check?".into(),
                    body: vec!["This is a synthetic device verification question.".into()],
                    options: vec![FakeInputOption {
                        key: "continue".into(),
                        label: "Continue".into(),
                        detail: None,
                    }],
                },
                FakeStep::Finish {
                    reason: haider_protocol::provider::FinishReason::ToolUse,
                },
            ]);
        }
        steps.extend([
            FakeStep::EmitText { text: "Haider integration fixture: the embedded daemon received your message over h.sock.".into() },
            FakeStep::Finish { reason: haider_protocol::provider::FinishReason::EndTurn },
        ]);
        let fake = FakeProvider::new(steps)
            .without_request_recording()
            .with_route_status(Arc::new(std::sync::Mutex::new(
                haider_platform::RouteStatus::Available,
            )));
        Ok(resolved(metadata, Arc::new(fake)))
    }
}

/// A replayed failed receipt advances this disposable fixture after reset,
/// on a later turn, or after a daemon restart.
struct UsageFixture {
    mixed: bool,
}

fn text_occurrences(request: &TurnRequest, needle: &str) -> usize {
    request
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .map(|block| match block {
            Block::Text { text } => text.to_owned_string().matches(needle).count(),
            _ => 0,
        })
        .sum()
}

impl UsageFixture {
    fn call_id(&self) -> &'static str {
        if self.mixed {
            "integration-mixed-open-tool"
        } else {
            "integration-open-tool"
        }
    }

    fn prefix_steps(&self) -> Vec<FakeStep> {
        let mut steps = Vec::new();
        if self.mixed {
            steps.extend([
                FakeStep::EmitReasoning {
                    text: "Android usage fixture reasoning".into(),
                },
                FakeStep::EmitText {
                    text: "Android usage fixture completed prefix".into(),
                },
            ]);
        }
        steps.extend([
            FakeStep::EmitToolCallStart {
                call_id: self.call_id().into(),
                name: "list_tools".into(),
            },
            FakeStep::EmitToolArgsDelta {
                call_id: self.call_id().into(),
                fragment: "{\"name\":\"partial".into(),
            },
        ]);
        if self.mixed {
            steps.push(FakeStep::EmitText {
                text: "Android usage fixture partial prefix".into(),
            });
        }
        steps.push(FakeStep::ReplayHttpError { family: "openai".into(), status: 429, body: r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":45,"eligible_promo":true}}"#.into() });
        steps
    }

    fn valid_tool_history(&self, request: &TurnRequest) -> bool {
        let blocks = || request.messages.iter().flat_map(|message| &message.blocks);
        let calls = blocks().filter(|block| matches!(block, Block::ToolCall { call_id, .. } if call_id == self.call_id())).collect::<Vec<_>>();
        let results = blocks().filter(|block| matches!(block, Block::ToolResult { call_id, .. } if call_id == self.call_id())).collect::<Vec<_>>();
        calls.len() == 1
            && results.len() == 1
            && matches!(calls[0], Block::ToolCall { name, args, .. } if name == "list_tools" && args.as_object().is_some_and(|args| args.is_empty()))
            && matches!(
                results[0],
                Block::ToolResult {
                    completion_status: Some(haider_protocol::tool::ToolResultStatus::Failed),
                    ..
                }
            )
    }

    fn resumed_steps(&self, request: &TurnRequest) -> Vec<FakeStep> {
        let mut steps = vec![FakeStep::ExpectToolResult {
            call_id: self.call_id().into(),
        }];
        let mixed_history_valid = !self.mixed
            || (text_occurrences(request, "Android usage fixture completed prefix") == 1
                && text_occurrences(request, "Android usage fixture partial prefix") == 1
                && text_occurrences(request, "Android usage fixture reasoning") == 0);
        if text_occurrences(request, "Continue exactly where it stopped") != 1
            || !mixed_history_valid
            || !self.valid_tool_history(request)
        {
            steps.push(FakeStep::ErrorUntrustedMessage {
                kind: ProviderErrorKind::Internal,
                message: "Synthetic Android usage fixture lost durable continuation history".into(),
            });
        }
        steps.extend([
            FakeStep::EmitText {
                text: "Synthetic Android native usage continuation completed.".into(),
            },
            FakeStep::Finish {
                reason: haider_protocol::provider::FinishReason::EndTurn,
            },
        ]);
        steps
    }
}

#[async_trait::async_trait]
impl Provider for UsageFixture {
    fn route_status(&self) -> haider_platform::RouteStatus {
        haider_platform::RouteStatus::Available
    }

    async fn capabilities(&self) -> CapabilityDoc {
        FakeProvider::new(Vec::new()).capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        let recovered = request.messages.iter().flat_map(|message| &message.blocks)
            .any(|block| matches!(block, Block::ToolResult { call_id, .. } if call_id == self.call_id()));
        let steps = if recovered {
            self.resumed_steps(&request)
        } else {
            self.prefix_steps()
        };
        FakeProvider::new(steps)
            .without_request_recording()
            .stream_turn(request)
            .await
    }
}
