#![allow(clippy::expect_used)]

use super::*;
use haider_provider::{FakeProvider, FakeStep};

fn script_for(tools: &[ToolDefinition]) -> serde_json::Value {
    let schema = &tools
        .iter()
        .find(|tool| tool.name == "tool_script")
        .expect("script")
        .input_schema;
    let mut graph: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/discovered-todo-script.json"))
            .expect("Astra graph");
    graph["catalog_digest"] = schema["properties"]["catalog_digest"]["const"].clone();
    let digest = orchestration_wrapper_digest(registered_tool_by_name("todo_write").expect("todo"));
    for node in graph["graph"]["nodes"].as_array_mut().expect("nodes") {
        if node["config"]["tool"] == "todo_write" {
            node["config"]["wrapper_digest"] = digest.clone().into();
        }
    }
    graph
}

fn wrapper_names(tools: &[ToolDefinition]) -> BTreeSet<String> {
    tools
        .iter()
        .find(|tool| tool.name == "tool_script")
        .expect("script")
        .input_schema["x-haider-orchestration"]["wrappers"]
        .as_array()
        .expect("wrappers")
        .iter()
        .map(|wrapper| wrapper["tool"].as_str().expect("name").to_owned())
        .collect()
}

fn catalog_config(
    profile: ToolCapabilityProfile,
    grant: Option<&Grant>,
    lockdown: Option<&[String]>,
    promoted: &[&str],
) -> (HarnessConfig, Arc<OrchestrationToolCatalog>) {
    let factory: Arc<dyn TurnToolFactory> = Arc::new(ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names: Some(Vec::new()),
        profile: Some(profile),
    });
    let mut config =
        HarnessConfig::for_session(SessionId::new("refresh"), DeviceId::new("refresh"), 0, 1);
    let promoted = promoted
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let children = orchestration_entry_child_tools(
        factory.as_ref(),
        profile,
        grant,
        lockdown,
        &promoted,
        false,
    );
    let state = ProviderDerivedRequestState {
        tool_result_images_supported: false,
        local_web_tool_names: Vec::new(),
        provider_fallback_local_web_tool_names: Vec::new(),
    };
    let cache = StdMutex::new(TurnToolPackCache::new());
    let pack = || {
        cached_turn_tool_packs(
            &cache,
            TurnToolPackInputs {
                provider_name: "fake",
                provider_request_state: &state,
                grant: ToolPackGrantSnapshot::new(grant).expect("grant"),
                lockdown_tools: lockdown,
                registry_revision: factory.shared_definitions(),
                mobile_use_active: false,
                orchestration_child_tools: Some(&children),
            },
        )
    };
    let warmed = pack();
    let reused = pack();
    assert!(Arc::ptr_eq(&warmed, &reused), "warm turn tool cache");
    let catalog = Arc::new(OrchestrationToolCatalog::empty());
    install_turn_tool_catalog(
        &mut config,
        catalog.clone(),
        &cache,
        TurnToolPackInputs {
            provider_name: "fake",
            provider_request_state: &state,
            grant: ToolPackGrantSnapshot::new(grant).expect("grant"),
            lockdown_tools: lockdown,
            registry_revision: factory.shared_definitions(),
            mobile_use_active: false,
            orchestration_child_tools: Some(&children),
        },
        Some((profile, promoted)),
    );
    (config, catalog)
}

/// A discovery projection belongs to its turn. Updating it cannot mutate the
/// cached initial pack, and the next turn may reuse either child-tool scope.
#[test]
fn turn_cache_reuse_keeps_catalog_projections_independent() {
    let cache = StdMutex::new(TurnToolPackCache::new());
    let state = ProviderDerivedRequestState::default();
    let registry = registered_provider_definitions();
    let packs = |names: &[String]| {
        cached_turn_tool_packs(
            &cache,
            TurnToolPackInputs {
                provider_name: "fake",
                provider_request_state: &state,
                grant: ToolPackGrantSnapshot::new(None).expect("root"),
                lockdown_tools: None,
                registry_revision: Arc::clone(&registry),
                mobile_use_active: false,
                orchestration_child_tools: Some(names),
            },
        )
    };
    let initial = vec![
        "list_tools".to_owned(),
        "fs_read".to_owned(),
        "tool_script".to_owned(),
    ];
    let promoted = vec![
        "list_tools".to_owned(),
        "fs_read".to_owned(),
        "tool_script".to_owned(),
        "todo_write".to_owned(),
    ];
    let before = packs(&initial);
    let after = packs(&promoted);
    assert!(
        !Arc::ptr_eq(&before, &after),
        "discovery changes the cache key"
    );
    for names in [&initial, &promoted, &initial] {
        let reused = packs(names);
        let expected = if names == &initial { &before } else { &after };
        assert!(
            Arc::ptr_eq(&reused, expected),
            "same children hit the cache"
        );
        let catalog = Arc::new(OrchestrationToolCatalog::new(names));
        let mut config = HarnessConfig::for_session(
            SessionId::new("cache-projection"),
            DeviceId::new("cache-projection"),
            0,
            1,
        );
        config.tool_catalog_projection = Some(catalog.clone());
        config.install_shared_tool_packs((*reused).clone(), &state);
        config.enable_tool_discovery_with_profile(
            ToolCapabilityProfile::HeadlessCoding,
            names.clone(),
        );
        assert_eq!(
            catalog
                .snapshot()
                .wrappers
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            wrapper_names(config.tool_definitions()),
            "reused pack and active projection match",
        );
        assert_eq!(
            wrapper_names(config.tool_definitions()).contains("todo_write"),
            names == &promoted
        );
    }
    assert!(
        !wrapper_names(&before.current).contains("todo_write"),
        "discovery leaves the cached initial catalog immutable"
    );
}

async fn discover(filters: &[&str], profile: ToolCapabilityProfile, resume: bool) {
    let (config, catalog) = catalog_config(profile, None, None, &[]);
    assert!(!catalog.snapshot().wrappers.contains_key("todo_write"));
    let mut steps = Vec::new();
    if resume {
        steps.extend([
            FakeStep::EmitText {
                text: "seed without discovery".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]);
    }
    for (index, filter) in filters.iter().enumerate() {
        steps.extend([
            FakeStep::EmitToolCall {
                call_id: format!("discover-{index}"),
                name: "list_tools".into(),
                args: serde_json::json!({"filter": filter}),
            },
            FakeStep::Finish {
                reason: FinishReason::ToolUse,
            },
        ]);
    }
    steps.extend([
        FakeStep::EmitText {
            text: "discovered".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]);
    let provider = Arc::new(FakeProvider::new(steps));
    let store = Arc::new(haider_core::MemoryStore::new());
    let (actor, handle) = HarnessActor::new(config.clone(), provider.clone(), store.clone());
    let task = tokio::spawn(actor.run());
    if resume {
        handle
            .submit_turn(haider_core::SubmitTurn::new("seed"))
            .await
            .expect("seed")
            .wait()
            .await
            .expect("seed done");
        handle.stop().await.expect("stop seed");
        task.await.expect("join seed");
    } else {
        handle
            .submit_turn(haider_core::SubmitTurn::new("discover"))
            .await
            .expect("submit")
            .wait()
            .await
            .expect("done");
        handle.stop().await.expect("stop");
        task.await.expect("join");
    }
    if resume {
        // New actor/config over the recorded session, with no prior promotion.
        let (actor, handle) = HarnessActor::new(config, provider.clone(), store);
        let task = tokio::spawn(actor.run());
        handle
            .submit_turn(haider_core::SubmitTurn::new("resume and discover"))
            .await
            .expect("submit resume")
            .wait()
            .await
            .expect("resume done");
        handle.stop().await.expect("stop resume");
        task.await.expect("join resume");
    }
    let requests = provider.requests();
    let offset = usize::from(resume);
    let mut todo = false;
    let mut script = false;
    for (index, filter) in filters.iter().enumerate() {
        todo |= filter.contains("todo_write");
        script |= filter.contains("tool_script");
        let tools = &requests[offset + index + 1].tools;
        if filter.contains("tool_script") {
            let call_id = format!("discover-{index}");
            let preview = requests[offset + index + 1]
                .messages
                .iter()
                .flat_map(|message| &message.blocks)
                .find_map(|block| match block {
                    haider_protocol::provider::Block::ToolResult {
                        call_id: id,
                        preview,
                        ..
                    } if id == &call_id => Some(preview),
                    _ => None,
                })
                .expect("committed discovery receipt");
            let receipt: serde_json::Value = serde_json::from_str(preview).expect("receipt JSON");
            let described = receipt["tools"]
                .as_array()
                .expect("described tools")
                .iter()
                .find(|tool| tool["name"] == "tool_script")
                .expect("described script");
            let advertised = tools
                .iter()
                .find(|tool| tool.name == "tool_script")
                .expect("advertised script");
            assert_eq!(
                described["input_schema"], advertised.input_schema,
                "receipt and next request use the same nested catalog"
            );
        }
        assert_eq!(tools.iter().any(|tool| tool.name == "todo_write"), todo);
        if script {
            let wrappers = wrapper_names(tools);
            assert_eq!(
                wrappers.contains("todo_write"),
                todo,
                "next request's nested catalog after {filter}"
            );
            assert!(!wrappers.contains("task_outcome"));
            assert!(
                !wrappers.contains("test_run"),
                "undiscovered wrappers remain absent"
            );
        }
    }
    let tools = &requests.last().expect("next provider request").tools;
    let snapshot = catalog.snapshot();
    assert!(
        snapshot.wrappers.contains_key("todo_write"),
        "dispatcher snapshot must refresh after committed discovery"
    );
    assert_eq!(
        snapshot.wrappers.keys().cloned().collect::<BTreeSet<_>>(),
        wrapper_names(tools)
    );
    // Port of Astra's seven-node todo graph: prove real admission, without
    // executing the actor-owned todo via the unrelated general dispatcher (F2).
    let fixture = super::mobile_runtime_tests::mobile_dispatcher_fixture_with_policy(
        "discovery-admission",
        "admit only",
        Arc::new(haider_tools::FakeMobileBackend::default()),
        None,
        true,
    )
    .await;
    crate::orchestration::admit(
        &serde_json::to_vec(&script_for(tools)).expect("graph bytes"),
        &snapshot,
        &fixture.worker_store,
        "discovered-todo".into(),
        1,
    )
    .await
    .expect("discovered wrapper admission");
    super::mobile_runtime_tests::close_fixture(fixture).await;
}

#[tokio::test]
async fn committed_discovery_refreshes_todo_first() {
    discover(
        &["todo_write", "tool_script"],
        ToolCapabilityProfile::HeadlessCoding,
        false,
    )
    .await;
}

#[tokio::test]
async fn committed_discovery_refreshes_script_first() {
    discover(
        &["tool_script", "todo_write"],
        ToolCapabilityProfile::HeadlessCoding,
        false,
    )
    .await;
}

#[tokio::test]
async fn committed_discovery_refreshes_combined_call() {
    discover(
        &["todo_write,tool_script,task_outcome"],
        ToolCapabilityProfile::HeadlessCoding,
        false,
    )
    .await;
}

#[tokio::test]
async fn committed_discovery_refreshes_explicit_headless_profile() {
    let profile = configured_tool_profile(Some("headless"), SessionInteractionModeV1::Autonomous);
    discover(&["todo_write", "tool_script"], profile, false).await;
}

#[tokio::test]
async fn committed_discovery_refreshes_resumed_headless_without_promotions() {
    discover(
        &["todo_write", "tool_script"],
        ToolCapabilityProfile::HeadlessCoding,
        true,
    )
    .await;
}

#[tokio::test]
async fn committed_discovery_refreshes_interactive_explicit_headless() {
    let profile = configured_tool_profile(Some("headless"), SessionInteractionModeV1::Interactive);
    discover(&["tool_script", "todo_write"], profile, false).await;
}

#[tokio::test]
async fn committed_discovery_refreshes_other_reduced_profiles() {
    for profile in [
        ToolCapabilityProfile::Automation,
        ToolCapabilityProfile::Inspection,
        ToolCapabilityProfile::Discovery,
    ] {
        discover(&["tool_script", "todo_write"], profile, false).await;
    }
}

#[test]
fn catalog_refresh_intersects_current_authority_and_excludes_task_outcome() {
    use haider_core::ToolCatalogProjection;
    let grant = Grant {
        tools: vec![
            "list_tools".into(),
            "tool_script".into(),
            "fs_read".into(),
            "todo_write".into(),
            "task_outcome".into(),
            "fs_write".into(),
        ],
        effect_ceiling: vec![EffectClass::FsRead],
    };
    for (grant, lockdown) in [
        (Some(&grant), None),
        (
            None,
            Some(vec![
                "list_tools".into(),
                "tool_script".into(),
                "fs_read".into(),
            ]),
        ),
    ] {
        let (config, catalog) = catalog_config(
            ToolCapabilityProfile::HeadlessCoding,
            grant,
            lockdown.as_deref(),
            &[
                "todo_write",
                "task_outcome",
                "fs_write",
                "computer",
                "tool_script",
            ],
        );
        // A durable promotion is a name, never a grant. Rebind it against a
        // fresh provider/lockdown catalog rather than exposing the registry.
        let wrappers = wrapper_names(config.tool_definitions());
        assert!(!wrappers.contains("computer"));
        assert!(!wrappers.contains("fs_write"));
        assert!(!wrappers.contains("task_outcome"));
        assert_eq!(wrappers.contains("todo_write"), grant.is_some());
        assert_eq!(
            catalog
                .snapshot()
                .wrappers
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            wrappers
        );
        // Preparing another provider's fallback must not activate its names.
        let fallback = vec![
            registered_provider_definitions()
                .iter()
                .find(|tool| tool.name == "fs_write")
                .expect("fs_write")
                .clone(),
        ];
        let _ = catalog.project(&fallback, &fallback);
        assert_eq!(
            catalog
                .snapshot()
                .wrappers
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            wrappers
        );
    }
}

type CapturedCatalogs = Arc<StdMutex<Vec<Arc<[ToolDefinition]>>>>;

#[derive(Debug, Clone)]
struct CatalogCompactor {
    tools: Arc<[ToolDefinition]>,
    seen: CapturedCatalogs,
    rebound: CapturedCatalogs,
}

#[async_trait]
impl ContextCompactor for CatalogCompactor {
    fn with_tool_definitions(
        &self,
        tools: Arc<[ToolDefinition]>,
    ) -> Option<Arc<dyn ContextCompactor>> {
        self.rebound
            .lock()
            .expect("rebound catalogs")
            .push(tools.clone());
        Some(Arc::new(Self {
            tools,
            seen: self.seen.clone(),
            rebound: self.rebound.clone(),
        }))
    }

    async fn plan(
        &self,
        _run_id: &RunId,
        resume_cause: CompactionResume,
        _messages: &[Message],
        current_turn_start: usize,
    ) -> Result<haider_core::PlannedContextCompaction, HaiderError> {
        Ok(haider_core::PlannedContextCompaction {
            intent: CompactionIntent {
                operation_id: "catalog-refresh-compact".into(),
                covers_from: NodeId::new("old-root"),
                covers_to: NodeId::new("old-head"),
                resume_cause,
            },
            covered_message_count: current_turn_start,
        })
    }

    async fn compact(
        &self,
        request: haider_core::ContextCompactionRequest<'_>,
    ) -> Result<haider_core::ContextCompactionOutcome, haider_core::ContextCompactionError> {
        self.seen
            .lock()
            .expect("compactor captures")
            .push(self.tools.clone());
        Ok(haider_core::ContextCompactionOutcome {
            summary: Message::user_text("short summary"),
            economy: request.economy_before.clone(),
        })
    }
}

#[tokio::test]
async fn automatic_compaction_uses_the_same_turn_discovered_nested_catalog() {
    let (mut config, catalog) =
        catalog_config(ToolCapabilityProfile::HeadlessCoding, None, None, &[]);
    let seen = Arc::new(StdMutex::new(Vec::new()));
    config.context_compactor = Some(Arc::new(CatalogCompactor {
        tools: config.shared_tool_definitions(),
        seen: seen.clone(),
        rebound: Arc::default(),
    }));
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "compact-discover".into(),
            name: "list_tools".into(),
            args: serde_json::json!({"filter":"todo_write,tool_script"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Error {
            kind: haider_provider::ProviderErrorKind::ContextExceeded,
            message: "force automatic compaction after discovery".into(),
            retry_after_ms: None,
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let (actor, handle) = HarnessActor::new(
        config,
        provider.clone(),
        Arc::new(haider_core::MemoryStore::new()),
    );
    let task = tokio::spawn(actor.run());
    let outcome = handle
        .submit_committed_turn(haider_core::SubmitCommittedTurn {
            run_id: RunId::new("compact-refresh"),
            messages: vec![
                Message::user_text("old history"),
                Message::user_text("discover and continue"),
            ],
        })
        .await
        .expect("submit")
        .wait()
        .await
        .expect("done");
    assert_eq!(outcome.state, RunState::Done);
    {
        let captures = seen.lock().expect("captures");
        assert_eq!(captures.len(), 1, "automatic compaction ran");
        assert!(
            wrapper_names(&captures[0]).contains("todo_write"),
            "compactor's nested catalog refreshes"
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            captures[0].as_ref(),
            requests[2].tools.as_slice(),
            "compactor and next request share the complete projected catalog"
        );
        assert!(catalog.snapshot().wrappers.contains_key("todo_write"));
    }
    handle.stop().await.expect("stop");
    task.await.expect("join");
}

#[tokio::test]
async fn committed_discovery_cannot_reintroduce_denied_wrappers() {
    let grant = Grant {
        tools: [
            "list_tools",
            "tool_script",
            "fs_read",
            "task_outcome",
            "fs_write",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        effect_ceiling: vec![EffectClass::FsRead],
    };
    let lockdown = ["list_tools", "tool_script", "fs_read"].map(str::to_owned);
    for (grant, lockdown) in [(Some(&grant), None), (None, Some(lockdown.as_slice()))] {
        let (config, catalog) =
            catalog_config(ToolCapabilityProfile::HeadlessCoding, grant, lockdown, &[]);
        let provider = Arc::new(FakeProvider::new(vec![
            FakeStep::EmitToolCall {
                call_id: "denied-discovery".into(),
                name: "list_tools".into(),
                args: serde_json::json!({"filter":"tool_script,todo_write,task_outcome,computer,fs_write,test_run"}),
            },
            FakeStep::Finish {
                reason: FinishReason::ToolUse,
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]));
        let (actor, handle) = HarnessActor::new(
            config,
            provider.clone(),
            Arc::new(haider_core::MemoryStore::new()),
        );
        let task = tokio::spawn(actor.run());
        handle
            .submit_turn(haider_core::SubmitTurn::new("discover denied names"))
            .await
            .expect("submit")
            .wait()
            .await
            .expect("done");
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let wrappers = wrapper_names(&requests[1].tools);
        assert_eq!(
            wrappers,
            BTreeSet::from(["list_tools".into(), "fs_read".into()])
        );
        assert_eq!(
            catalog
                .snapshot()
                .wrappers
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            wrappers
        );
        handle.stop().await.expect("stop");
        task.await.expect("join");
    }
}

#[test]
fn provider_reselection_reintersects_promoted_nested_catalog_and_dispatch() {
    let (mut config, catalog) = catalog_config(
        ToolCapabilityProfile::HeadlessCoding,
        None,
        None,
        &["tool_script", "todo_write", "task_outcome"],
    );
    assert!(catalog.snapshot().wrappers.contains_key("todo_write"));
    let rebound: CapturedCatalogs = Arc::default();
    config.context_compactor = Some(Arc::new(CatalogCompactor {
        tools: config.shared_tool_definitions(),
        seen: Arc::default(),
        rebound: Arc::clone(&rebound),
    }));
    let current: Arc<[ToolDefinition]> = registered_provider_definitions()
        .iter()
        .filter(|tool| ["list_tools", "tool_script", "fs_read"].contains(&tool.name.as_str()))
        .cloned()
        .collect::<Vec<_>>()
        .into();
    let packs = SharedToolPacks {
        base: current.clone(),
        current: current.clone(),
        current_digest: canonical_tool_definitions_digest(&current),
        fallback: None,
        variants: Arc::default(),
        local_web_tool_names: Arc::default(),
    };
    config.install_shared_tool_packs(packs, &ProviderDerivedRequestState::default());
    assert_eq!(
        wrapper_names(config.tool_definitions()),
        BTreeSet::from(["list_tools".into(), "fs_read".into()])
    );
    assert!(!catalog.snapshot().wrappers.contains_key("todo_write"));
    assert!(!catalog.snapshot().wrappers.contains_key("task_outcome"));
    let rebound = rebound.lock().expect("provider compactor rebind");
    assert_eq!(rebound.len(), 1);
    assert_eq!(
        rebound[0].as_ref(),
        config.tool_definitions(),
        "provider re-selection also narrows the compactor copy"
    );
}

#[tokio::test]
async fn discovery_refreshes_nested_catalog_without_a_broker_dispatcher() {
    let unavailable: Arc<dyn ToolDispatcher> = Arc::new(WorkspaceUnavailableToolDispatcher {
        unavailable: WorkspaceUnavailable {
            path: "/missing-workspace".into(),
            reason: haider_protocol::workspace::WorkspaceUnavailableReason::Missing,
            detail: "fixture root is unavailable".into(),
        },
    });
    for dispatcher in [None, Some(unavailable)] {
        let (mut config, _) =
            catalog_config(ToolCapabilityProfile::HeadlessCoding, None, None, &[]);
        config.tool_catalog_projection =
            Some(tool_catalog_projection_for_turn(dispatcher.as_ref()));
        let provider = Arc::new(FakeProvider::new(vec![
            FakeStep::EmitToolCall {
                call_id: "rootless-discovery".into(),
                name: "list_tools".into(),
                args: serde_json::json!({"filter":"todo_write,tool_script,task_outcome"}),
            },
            FakeStep::Finish {
                reason: FinishReason::ToolUse,
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ]));
        let (actor, handle) = HarnessActor::new_with_dispatcher(
            config,
            provider.clone(),
            Arc::new(haider_core::MemoryStore::new()),
            dispatcher.clone(),
        );
        let task = tokio::spawn(actor.run());
        let outcome = handle
            .submit_turn(haider_core::SubmitTurn::new("discover without a broker"))
            .await
            .expect("submit")
            .wait()
            .await
            .expect("done");
        assert_eq!(outcome.state, RunState::Done);
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let wrappers = wrapper_names(&requests[1].tools);
        assert!(
            wrappers.contains("todo_write"),
            "non-broker catalogs refresh too"
        );
        assert!(!wrappers.contains("task_outcome"));
        assert!(!wrappers.contains("test_run"));
        if let Some(dispatcher) = dispatcher {
            let result = dispatcher
                .execute(
                    &RunId::new("rootless"),
                    &ItemId::new("rootless"),
                    "rootless-script",
                    "tool_script",
                    serde_json::json!({}),
                    &CancelToken::new(),
                )
                .await
                .expect("bounded workspace refusal");
            let ToolDispatchResult::Completed(result) = result else {
                panic!("workspace refusal")
            };
            assert_eq!(result.status, ToolResultStatus::Rejected);
            assert!(
                result
                    .reason
                    .expect("reason")
                    .contains("workspace unavailable")
            );
        }
        handle.stop().await.expect("stop");
        task.await.expect("join");
    }
}

/// The ordinary and delegated-child paths share the production installer. A
/// warmed turn clones every initial view and installs admission once, without
/// projecting or activating either a full or reduced catalog. Discovery builds
/// one new turn-local projection and leaves the cached starting view untouched.
async fn cache_hit_catalog_setup(grant: Option<Grant>) {
    let cache = turn_tool_pack_cache();
    // Retain a unique registry identity so parallel tests cannot evict or warm
    // this fixture's entry accidentally.
    let registry: Arc<[ToolDefinition]> =
        registered_provider_definitions().as_ref().to_vec().into();
    let state = ProviderDerivedRequestState::default();
    let factory = ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names: Some(Vec::new()),
        profile: Some(ToolCapabilityProfile::HeadlessCoding),
    };
    let children = orchestration_entry_child_tools(
        &factory,
        ToolCapabilityProfile::HeadlessCoding,
        grant.as_ref(),
        None,
        &[],
        false,
    );
    let setup = |catalog: Arc<OrchestrationToolCatalog>| {
        let mut config = HarnessConfig::for_session(
            SessionId::new("cached-turn-catalog"),
            DeviceId::new("cached-turn-catalog"),
            0,
            1,
        );
        install_turn_tool_catalog(
            &mut config,
            catalog,
            cache,
            TurnToolPackInputs {
                provider_name: "fake",
                provider_request_state: &state,
                grant: ToolPackGrantSnapshot::new(grant.as_ref()).expect("grant"),
                lockdown_tools: None,
                registry_revision: Arc::clone(&registry),
                mobile_use_active: false,
                orchestration_child_tools: Some(&children),
            },
            Some((ToolCapabilityProfile::HeadlessCoding, Vec::new())),
        );
        config
    };
    let first_catalog = Arc::new(OrchestrationToolCatalog::empty());
    let first = setup(Arc::clone(&first_catalog));
    let initial_tools = first.shared_tool_definitions();
    let initial_snapshot = first_catalog.snapshot();
    assert!(
        initial_snapshot.wrappers.contains_key("fs_read"),
        "cached admission installed"
    );
    assert!(!initial_snapshot.wrappers.contains_key("todo_write"));
    TOOL_CATALOG_SNAPSHOT_BUILDS.with(|builds| builds.set(0));
    let catalog = Arc::new(OrchestrationToolCatalog::empty());
    let config = setup(Arc::clone(&catalog));
    assert!(
        Arc::ptr_eq(&initial_tools, &config.shared_tool_definitions()),
        "cache hit reuses definitions and compactor view"
    );
    assert!(
        Arc::ptr_eq(&initial_snapshot, &catalog.snapshot()),
        "cache hit installs immutable admission snapshot"
    );
    assert_eq!(
        catalog.builds.load(Ordering::Relaxed),
        0,
        "cache hit builds zero catalogs"
    );
    assert_eq!(
        catalog.activations.load(Ordering::Relaxed),
        0,
        "cache hit activates zero catalogs"
    );
    assert_eq!(
        config.canonical_tool_pack_digest(),
        first.canonical_tool_pack_digest()
    );
    assert_eq!(
        TOOL_CATALOG_SNAPSHOT_BUILDS.with(std::cell::Cell::get),
        0,
        "cache hit calls the snapshot builder zero times, including dispatcher construction"
    );
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "cached-discovery".into(),
            name: "list_tools".into(),
            args: serde_json::json!({"filter":"todo_write,tool_script"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let (actor, handle) = HarnessActor::new(
        config,
        provider.clone(),
        Arc::new(haider_core::MemoryStore::new()),
    );
    let task = tokio::spawn(actor.run());
    let outcome = handle
        .submit_turn(haider_core::SubmitTurn::new("discover cached catalog"))
        .await
        .expect("submit")
        .wait()
        .await
        .expect("done");
    assert_eq!(outcome.state, RunState::Done);
    assert_eq!(
        catalog.builds.load(Ordering::Relaxed),
        1,
        "discovery builds exactly one turn-local projection"
    );
    assert_eq!(
        catalog.activations.load(Ordering::Relaxed),
        1,
        "discovery publishes once"
    );
    assert_eq!(
        TOOL_CATALOG_SNAPSHOT_BUILDS.with(std::cell::Cell::get),
        1,
        "discovery calls the snapshot builder exactly once"
    );
    assert!(catalog.snapshot().wrappers.contains_key("todo_write"));
    assert!(wrapper_names(&provider.requests()[1].tools).contains("todo_write"));
    assert!(!catalog.snapshot().wrappers.contains_key("task_outcome"));
    handle.stop().await.expect("stop");
    task.await.expect("join");
    TOOL_CATALOG_SNAPSHOT_BUILDS.with(|builds| builds.set(0));
    let next_catalog = Arc::new(OrchestrationToolCatalog::empty());
    let next = setup(Arc::clone(&next_catalog));
    assert!(
        Arc::ptr_eq(&initial_tools, &next.shared_tool_definitions()),
        "discovery preserves cached definitions"
    );
    assert!(
        Arc::ptr_eq(&initial_snapshot, &next_catalog.snapshot()),
        "discovery preserves cached admission"
    );
    assert!(
        !next_catalog.snapshot().wrappers.contains_key("todo_write"),
        "cached admission unchanged after discovery"
    );
    assert!(!initial_tools.iter().any(|tool| tool.name == "todo_write"));
    assert_eq!(next_catalog.builds.load(Ordering::Relaxed), 0);
    assert_eq!(next_catalog.activations.load(Ordering::Relaxed), 0);
    let provider = Arc::new(FakeProvider::new(vec![FakeStep::Finish {
        reason: FinishReason::EndTurn,
    }]));
    let (actor, handle) =
        HarnessActor::new(next, provider, Arc::new(haider_core::MemoryStore::new()));
    let task = tokio::spawn(actor.run());
    let outcome = handle
        .submit_turn(haider_core::SubmitTurn::new("no discovery"))
        .await
        .expect("submit")
        .wait()
        .await
        .expect("done");
    assert_eq!(outcome.state, RunState::Done);
    assert_eq!(
        next_catalog.builds.load(Ordering::Relaxed),
        0,
        "complete cache-hit turn builds zero catalogs"
    );
    assert_eq!(
        next_catalog.activations.load(Ordering::Relaxed),
        0,
        "complete cache-hit turn activates zero catalogs"
    );
    assert_eq!(
        TOOL_CATALOG_SNAPSHOT_BUILDS.with(std::cell::Cell::get),
        0,
        "a complete cache-hit turn never constructs a snapshot"
    );
    handle.stop().await.expect("stop");
    task.await.expect("join");
}

#[tokio::test]
async fn cache_hit_turn_installs_catalog_without_building_or_activating() {
    cache_hit_catalog_setup(None).await;
}

#[tokio::test]
async fn cache_hit_delegated_child_installs_catalog_without_building_or_activating() {
    let grant = Grant {
        tools: vec![
            "list_tools".into(),
            "tool_script".into(),
            "fs_read".into(),
            "todo_write".into(),
            "task_outcome".into(),
        ],
        effect_ceiling: vec![EffectClass::FsRead],
    };
    cache_hit_catalog_setup(Some(grant)).await;
}

#[test]
fn cached_catalog_presentations_preserve_non_bindable_discoveries() {
    let cache = StdMutex::new(TurnToolPackCache::new());
    let registry = registered_provider_definitions();
    let state = ProviderDerivedRequestState::default();
    let factory = ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names: Some(Vec::new()),
        profile: Some(ToolCapabilityProfile::HeadlessCoding),
    };
    let children = orchestration_entry_child_tools(
        &factory,
        ToolCapabilityProfile::HeadlessCoding,
        None,
        None,
        &[],
        false,
    );
    let setup = |promoted: Vec<String>| {
        let catalog = Arc::new(OrchestrationToolCatalog::empty());
        let mut config = HarnessConfig::for_session(
            SessionId::new("presentation"),
            DeviceId::new("presentation"),
            0,
            1,
        );
        install_turn_tool_catalog(
            &mut config,
            catalog.clone(),
            &cache,
            TurnToolPackInputs {
                provider_name: "fake",
                provider_request_state: &state,
                grant: ToolPackGrantSnapshot::new(None).expect("root"),
                lockdown_tools: None,
                registry_revision: registry.clone(),
                mobile_use_active: false,
                orchestration_child_tools: Some(&children),
            },
            Some((ToolCapabilityProfile::HeadlessCoding, promoted)),
        );
        assert_eq!(catalog.builds.load(Ordering::Relaxed), 0);
        assert_eq!(catalog.activations.load(Ordering::Relaxed), 0);
        config
    };
    let initial = setup(Vec::new());
    let promoted = setup(vec!["task_outcome".into(), "spawn_subagent".into()]);
    assert!(
        !initial
            .tool_definitions()
            .iter()
            .any(|tool| tool.name == "task_outcome")
    );
    assert!(
        promoted
            .tool_definitions()
            .iter()
            .any(|tool| tool.name == "task_outcome")
    );
    let spawn = |config: &HarnessConfig| {
        config
            .tool_definitions()
            .iter()
            .find(|tool| tool.name == "spawn_subagent")
            .expect("spawn")
            .input_schema
            .clone()
    };
    assert_ne!(
        spawn(&initial),
        spawn(&promoted),
        "optional delegation fields retain their presentation"
    );
    let repeated = setup(vec![
        "spawn_subagent".into(),
        "task_outcome".into(),
        "task_outcome".into(),
    ]);
    assert!(
        Arc::ptr_eq(
            &promoted.shared_tool_definitions(),
            &repeated.shared_tool_definitions()
        ),
        "presentation cache normalizes discovery order and duplicates"
    );
    assert_eq!(
        cache.lock().expect("cache").packs.len(),
        1,
        "pack key unchanged by non-bindable tools"
    );
    assert!(Arc::ptr_eq(
        &initial.shared_tool_definitions(),
        &setup(Vec::new()).shared_tool_definitions()
    ));
}

#[test]
fn cached_starting_catalog_matches_direct_projection_for_each_profile_and_provider() {
    let cache = StdMutex::new(TurnToolPackCache::new());
    for provider in ["fake", ANTHROPIC_PROVIDER_NAME] {
        let (local_web_tool_names, provider_fallback_local_web_tool_names) =
            provider_web_tool_names(provider, WebCapabilityDegrade::default());
        let state = ProviderDerivedRequestState {
            tool_result_images_supported: false,
            local_web_tool_names,
            provider_fallback_local_web_tool_names,
        };
        for profile in [
            ToolCapabilityProfile::Coding,
            ToolCapabilityProfile::HeadlessCoding,
            ToolCapabilityProfile::Inspection,
            ToolCapabilityProfile::Automation,
            ToolCapabilityProfile::Discovery,
        ] {
            let factory = ConfiguredToolExposureFactory {
                inner: Arc::new(BrokerToolFactory),
                names: Some(Vec::new()),
                profile: Some(profile),
            };
            for names in [
                vec![],
                vec!["todo_write", "task_outcome", "tool_script"],
                vec!["web_fetch", "web_search", "spawn_subagent", "tool_script"],
            ] {
                let promoted = names.into_iter().map(str::to_owned).collect::<Vec<_>>();
                let children = orchestration_entry_child_tools(
                    &factory, profile, None, None, &promoted, false,
                );
                let inputs = || TurnToolPackInputs {
                    provider_name: provider,
                    provider_request_state: &state,
                    grant: ToolPackGrantSnapshot::new(None).expect("root"),
                    lockdown_tools: None,
                    registry_revision: registered_provider_definitions(),
                    mobile_use_active: false,
                    orchestration_child_tools: Some(&children),
                };
                let make_config = || {
                    HarnessConfig::for_session(
                        SessionId::new("catalog-parity"),
                        DeviceId::new("catalog-parity"),
                        0,
                        1,
                    )
                };
                let catalog = Arc::new(OrchestrationToolCatalog::empty());
                let mut actual = make_config();
                install_turn_tool_catalog(
                    &mut actual,
                    catalog.clone(),
                    &cache,
                    inputs(),
                    Some((profile, promoted.clone())),
                );
                let reference_catalog = Arc::new(OrchestrationToolCatalog::empty());
                let mut reference = make_config();
                reference.tool_catalog_projection = Some(reference_catalog.clone());
                reference.install_shared_tool_packs(build_turn_tool_packs(&inputs()), &state);
                reference.enable_tool_discovery_with_profile(profile, promoted);
                assert_eq!(
                    actual.tool_definitions(),
                    reference.tool_definitions(),
                    "{provider} {profile:?}"
                );
                assert_eq!(
                    actual.canonical_tool_pack_digest(),
                    reference.canonical_tool_pack_digest()
                );
                assert_eq!(
                    catalog.snapshot().catalog_digest,
                    reference_catalog.snapshot().catalog_digest
                );
                assert_eq!(
                    catalog.snapshot().wrappers.keys().collect::<BTreeSet<_>>(),
                    reference_catalog
                        .snapshot()
                        .wrappers
                        .keys()
                        .collect::<BTreeSet<_>>()
                );
                assert_eq!(catalog.builds.load(Ordering::Relaxed), 0);
                assert_eq!(catalog.activations.load(Ordering::Relaxed), 0);
            }
        }
    }
}

fn cached_catalog_eviction(grant: Option<&Grant>) {
    let cache = StdMutex::new(TurnToolPackCache::new());
    let state = ProviderDerivedRequestState::default();
    let registry = registered_provider_definitions();
    let factory = ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names: Some(Vec::new()),
        profile: Some(ToolCapabilityProfile::HeadlessCoding),
    };
    let children = orchestration_entry_child_tools(
        &factory,
        ToolCapabilityProfile::HeadlessCoding,
        grant,
        None,
        &[],
        false,
    );
    let inputs = || TurnToolPackInputs {
        provider_name: "fake",
        provider_request_state: &state,
        grant: ToolPackGrantSnapshot::new(grant).expect("grant"),
        lockdown_tools: None,
        registry_revision: registry.clone(),
        mobile_use_active: false,
        orchestration_child_tools: Some(&children),
    };
    let first = cached_turn_tool_catalog(&cache, inputs());
    let discovery = Some((ToolCapabilityProfile::HeadlessCoding, Vec::new()));
    let expected = first.starting_catalog(discovery.clone());
    let entry = cached_turn_tool_catalog(&cache, inputs());
    assert!(Arc::ptr_eq(&first, &entry));
    let mut warm =
        HarnessConfig::for_session(SessionId::new("eviction"), DeviceId::new("eviction"), 0, 1);
    let initial = Arc::new(OrchestrationToolCatalog::empty());
    warm.tool_catalog_projection = Some(initial.clone());
    warm.install_prepared_tool_catalog((*entry.packs).clone(), &state, &expected);
    let expected_tools = warm.shared_tool_definitions();
    let expected_snapshot = initial.snapshot();
    // Simulate another turn evicting this entry after lookup but before use.
    {
        let mut cache = cache.lock().expect("cache");
        cache.packs.clear();
        cache.insertion_order.clear();
    }
    TOOL_CATALOG_SNAPSHOT_BUILDS.with(|builds| builds.set(0));
    let catalog = Arc::new(OrchestrationToolCatalog::empty());
    let mut config =
        HarnessConfig::for_session(SessionId::new("evicted"), DeviceId::new("evicted"), 0, 1);
    install_cached_turn_tool_catalog(&mut config, catalog.clone(), &entry, &state, discovery);
    assert!(
        Arc::ptr_eq(&expected_tools, &config.shared_tool_definitions()),
        "eviction retains cached definitions"
    );
    assert!(
        Arc::ptr_eq(&expected_snapshot, &catalog.snapshot()),
        "eviction retains cached admission"
    );
    assert_eq!(
        TOOL_CATALOG_SNAPSHOT_BUILDS.with(std::cell::Cell::get),
        0,
        "eviction after a hit builds zero snapshots"
    );
    assert_eq!(catalog.builds.load(Ordering::Relaxed), 0);
    assert_eq!(catalog.activations.load(Ordering::Relaxed), 0);
    assert!(
        cache.lock().expect("cache").packs.is_empty(),
        "installation does not repopulate an evicted entry"
    );
}

#[test]
fn cache_hit_catalog_survives_eviction_before_install() {
    cached_catalog_eviction(None);
    cached_catalog_eviction(Some(&Grant {
        tools: vec![
            "list_tools".into(),
            "tool_script".into(),
            "fs_read".into(),
            "todo_write".into(),
            "task_outcome".into(),
        ],
        effect_ceiling: vec![EffectClass::FsRead],
    }));
}
