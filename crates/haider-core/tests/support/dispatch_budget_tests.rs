//! A route carries admission, never authority to reuse an effective budget.
use super::*;

struct DispatchResolver {
    target: Mutex<Option<ProviderRebindTarget>>,
    calls: AtomicUsize,
    refuse: bool,
    block: bool,
    entered: Notify,
}
impl std::fmt::Debug for DispatchResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchResolver").finish_non_exhaustive()
    }
}
#[async_trait]
impl ProviderRebindResolver for DispatchResolver {
    fn dispatch_budget_owned(&self) -> bool {
        true
    }
    async fn refresh(&self, _: &str, _: &str) -> Result<Option<ProviderRebindTarget>, HaiderError> {
        // Includes a cached route and a fresh startup resolver: neither needs
        // to return a replacement adapter to require current request limits.
        Ok(self.target.lock().expect("route").take())
    }
    async fn dispatch_budget(
        &self,
        _: &str,
        _: &str,
        _: Option<&CredentialAlias>,
        ceiling: u64,
        _input_tokens: u64,
    ) -> Result<u64, HaiderError> {
        assert!(ceiling > 0);
        let ordinal = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.block {
            self.entered.notify_one();
            pending::<()>().await;
        }
        if self.refuse {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "quota wait account catalog no longer offers the model",
                false,
            ));
        }
        Ok(if ordinal == 0 { 128 } else { 64 })
    }
}

#[tokio::test(start_paused = true)]
async fn every_primary_dispatch_derives_its_budget_when_building_the_request() {
    for path in [
        "native",
        "headless",
        "legacy-recovery",
        "cached-route",
        "live-resume",
        "small-context",
        "provider-limit",
        "retry",
        "continuation",
        "tool",
        "cancel-read",
        "stop-read",
    ] {
        for refuse in [false, true] {
            if refuse && matches!(path, "cancel-read" | "stop-read") {
                continue;
            }
            let finish = || FakeStep::Finish {
                reason: FinishReason::EndTurn,
            };
            let script = match path {
                "provider-limit" => vec![
                    FakeStep::Error {
                        kind: ProviderErrorKind::InvalidRequest,
                        message:
                            "Invalid max_tokens value, the valid range of max_tokens is [1, 32]"
                                .into(),
                        retry_after_ms: None,
                    },
                    finish(),
                ],
                "retry" => vec![
                    FakeStep::Error {
                        kind: ProviderErrorKind::Transport,
                        message: "synthetic retry".into(),
                        retry_after_ms: None,
                    },
                    finish(),
                ],
                "continuation" => vec![
                    FakeStep::EmitText {
                        text: "partial".into(),
                    },
                    FakeStep::Finish {
                        reason: FinishReason::PauseTurn,
                    },
                    finish(),
                ],
                "tool" => vec![
                    FakeStep::EmitToolCall {
                        call_id: "dispatch-tool".into(),
                        name: "inspect".into(),
                        args: serde_json::json!({}),
                    },
                    FakeStep::Finish {
                        reason: FinishReason::ToolUse,
                    },
                    finish(),
                ],
                _ => vec![finish()],
            };
            let provider = Arc::new(FakeProvider::new(script));
            let boundary = Arc::new(DispatchResolver {
                calls: AtomicUsize::new(0),
                refuse,
                block: matches!(path, "cancel-read" | "stop-read"),
                entered: Notify::new(),
                target: Mutex::new((matches!(path, "live-resume" | "small-context")).then(|| {
                    ProviderRebindTarget {
                        provider: provider.clone(),
                        provider_name: "fake".into(),
                        model: None,
                        preflight_usage_limit: None,
                        account: None,
                        account_incarnation: None,
                        quota_account: None,
                        context_window: (path == "small-context").then_some(256),
                        max_tokens: 4096,
                        cached_input_is_subset: false,
                        provider_request_state: Default::default(),
                        auth_scope: "none".into(),
                        attempt_resolver: None,
                        rebind_seq: 0,
                        route_epoch: "quota-live-resume".into(),
                        initial_rotation: None,
                        rotation_budget_consumed: false,
                    }
                })),
            });
            let mut cfg = config();
            cfg.max_tokens = 4096;
            cfg.provider_rebind_resolver = Some(boundary.clone());
            let (actor, handle) = HarnessActor::new_with_dispatcher(
                cfg,
                provider.clone(),
                Arc::new(MemoryStore::new()),
                Some(Arc::new(CompletingDispatcher)),
            );
            let task = tokio::spawn(actor.run());
            let turn = if matches!(path, "headless" | "legacy-recovery") {
                handle
                    .submit_committed_turn(SubmitCommittedTurn {
                        run_id: RunId::new(format!("dispatch-{path}")),
                        messages: vec![Message::user_text("budget")],
                    })
                    .await
            } else {
                handle.submit_turn(SubmitTurn::new("budget")).await
            }
            .expect("submit");
            let stopped = path == "stop-read";
            if matches!(path, "cancel-read" | "stop-read") {
                timeout(
                    haider_platform::TEST_WAIT_TIMEOUT,
                    boundary.entered.notified(),
                )
                .await
                .expect("budget read entered");
                if stopped {
                    timeout(haider_platform::TEST_WAIT_TIMEOUT, handle.stop())
                        .await
                        .expect("stop stays responsive")
                        .expect("stop");
                } else {
                    turn.cancel();
                }
            }
            let outcome = timeout(haider_platform::TEST_WAIT_TIMEOUT, turn.wait())
                .await
                .expect("bounded budget read")
                .expect("outcome");
            let requests = provider.requests();
            if matches!(path, "cancel-read" | "stop-read") {
                assert_eq!(outcome.state, RunState::Cancelled);
                assert!(requests.is_empty(), "cancelled read cannot send inference");
            } else if refuse {
                assert_eq!(outcome.state, RunState::Errored, "{path}");
                assert!(
                    requests.is_empty(),
                    "{path}: refusal must precede inference"
                );
            } else {
                assert_eq!(outcome.state, RunState::Done, "{path}: {:?}", outcome.error);
                let expected = if path == "provider-limit" {
                    vec![128, 32]
                } else if matches!(path, "retry" | "continuation" | "tool") {
                    vec![128, 64]
                } else {
                    vec![128]
                };
                assert_eq!(
                    requests.iter().map(|r| r.max_tokens).collect::<Vec<_>>(),
                    expected,
                    "{path}: request must use current facts"
                );
            }
            assert_eq!(
                boundary.calls.load(Ordering::SeqCst),
                requests.len().max(1),
                "{path}"
            );
            if !stopped {
                handle.stop().await.expect("stop");
            }
            task.await.expect("join");
        }
    }
}

#[test]
fn primary_request_construction_has_one_budget_derivation() {
    let source = include_str!("../../src/actor.rs");
    assert_eq!(
        source
            .matches("let mut provider_request = TurnRequest {")
            .count(),
        1
    );
    assert_eq!(source.matches(".dispatch_budget_for_request(").count(), 1);
    assert_eq!(
        source.matches(".dispatch_budget(").count(),
        1,
        "the compatibility adapter must preserve the numeric budget method"
    );
    let construction = source
        .split("let mut provider_request = TurnRequest {")
        .nth(1)
        .expect("request")
        .split("};")
        .next()
        .expect("body");
    assert!(construction.contains("max_tokens: dispatch_budget,"));
    assert!(!construction.contains("max_tokens: self.config.max_tokens"));
    let compaction: String = include_str!("../../../haider-daemon/src/worker.rs")
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    assert_eq!(
        compaction.matches("TurnRequest{").count(),
        2,
        "enumerate every compaction request builder before adding a dispatch path"
    );
    assert_eq!(
        compaction
            .matches("max_tokens:self.dispatch_budget(run_id,")
            .count(),
        2,
        "both compaction request builders must use current quota facts"
    );
}
