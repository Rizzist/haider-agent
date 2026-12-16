#![allow(clippy::expect_used)]

use super::*;
use haider_protocol::item::ToolStatus;

fn configured_factory(names: Option<Vec<String>>) -> ConfiguredToolExposureFactory {
    ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names,
        profile: None,
    }
}

fn discovery_start(call_id: &str) -> EventPayload {
    EventPayload::Item(ItemEvent::Started {
        item_id: ItemId::new(format!("item-{call_id}")),
        item: TurnItem::ToolCall {
            call_id: call_id.into(),
            name: "list_tools".into(),
            args: serde_json::json!({"filter": "monitor"}),
            status: ToolStatus::InProgress,
            activity: None,
        },
    })
}

fn discovery_result(call_id: &str, status: ToolResultStatus) -> EventPayload {
    EventPayload::ToolResult {
        call_id: call_id.into(),
        result: BoundedResult {
            preview: "described monitor".into(),
            truncated: false,
            truncation: None,
            effects: Vec::new(),
            data: Some(haider_protocol::tool::ToolResultData::ToolsDiscovered {
                promoted: vec!["monitor".into()],
            }),
            artifact: None,
            images: Vec::new(),
            cursor: None,
            status,
            reason: None,
            presentation: None,
            orchestration: None,
        },
    }
}

fn envelope(seq: u64, payload: EventPayload) -> RawEnvelope {
    RawEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("exposure-{seq}")),
        seq,
        session_id: SessionId::new("exposure-session"),
        branch_id: None,
        run_id: Some(RunId::new("exposure-run")),
        agent_id: None,
        device_id: DeviceId::new("exposure-device"),
        authority_epoch: 0,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: seq,
        render: RenderTargets {
            ui: false,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(payload).expect("payload").into(),
    }
}

#[test]
fn tier_configuration_preserves_explicit_grants_and_lockdown_allowlists() {
    assert_eq!(configured_tool_exposure(None), Some(Vec::new()));
    assert_eq!(
        configured_tool_exposure(Some("monitor, ssh_list")),
        Some(vec!["monitor".into(), "ssh_list".into()])
    );
    assert_eq!(configured_tool_exposure(Some("all")), None);
    let factory = configured_factory(Some(Vec::new()));
    assert_eq!(
        initial_tool_exposure_for_turn(&factory, None, false, vec!["monitor".into()]),
        Some(vec!["monitor".into()])
    );
    let grant = Grant {
        tools: vec!["plan".into()],
        effect_ceiling: Vec::new(),
    };
    assert!(
        initial_tool_exposure_for_turn(&factory, Some(&grant), false, vec!["monitor".into()])
            .is_none()
    );
    assert!(initial_tool_exposure_for_turn(&factory, None, true, vec!["monitor".into()]).is_none());
    let full = registered_tool_catalog().provider_definition_pack.clone();
    let allowed = crate::lockdown::allowed_tool_names();
    let actual = lockdown_tool_definition_pack(full, Some(&allowed));
    let actual_names = actual
        .definitions
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(actual_names, allowed.iter().map(String::as_str).collect());
    assert!(!actual_names.contains("list_tools"));
    assert!(!actual_names.contains("monitor"));
    // The standard lockdown policy permits bounded children. A narrower
    // allowlist must still remove delegation despite its default exposure.
    assert!(actual_names.contains("spawn_subagent"));
    let without_spawn = allowed
        .into_iter()
        .filter(|name| name != "spawn_subagent")
        .collect::<Vec<_>>();
    let narrowed = lockdown_tool_definition_pack(
        registered_tool_catalog().provider_definition_pack.clone(),
        Some(&without_spawn),
    );
    assert!(
        narrowed
            .definitions
            .iter()
            .all(|tool| tool.name != "spawn_subagent")
    );
}

#[test]
fn production_coding_surface_and_explicit_names_remain_authorized() {
    let factory: Arc<dyn TurnToolFactory> = Arc::new(configured_factory(Some(vec![
        "monitor".into(),
        "mobile".into(),
    ])));
    let full = advertised_tool_definitions(&factory, None, "fake", WebCapabilityDegrade::default());
    let mut config =
        HarnessConfig::for_session(SessionId::new("tier"), DeviceId::new("tier"), 0, 1);
    config.tools = full;
    config.enable_tool_discovery(
        initial_tool_exposure_for_turn(factory.as_ref(), None, false, Vec::new())
            .expect("coding tier"),
    );
    let names = config
        .tool_definitions()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "list_tools",
            "todo_write",
            "task_outcome",
            "fs_read",
            "fs_glob",
            "fs_search",
            "fs_write",
            "fs_edit",
            "process_exec",
            "spawn_subagent",
            "monitor"
        ]
    );
    assert!(
        !names.contains(&"mobile"),
        "configuration cannot activate the mobile capability"
    );
    assert!(!names.contains(&"computer"));
    let explicit = DaemonDependencies::default().with_tool_exposure(None);
    assert!(explicit.tool_factory.initial_tool_exposure().is_none());
}

#[test]
fn default_delegation_exposure_preserves_tool_and_effect_grant_ceilings() {
    let factory: Arc<dyn TurnToolFactory> = Arc::new(configured_factory(Some(Vec::new())));
    for grant in [
        Grant {
            tools: vec!["fs_read".into()],
            effect_ceiling: vec![EffectClass::FsRead, EffectClass::AgentSpawn],
        },
        Grant {
            tools: vec!["fs_read".into(), "spawn_subagent".into()],
            effect_ceiling: vec![EffectClass::FsRead],
        },
    ] {
        let mut config =
            HarnessConfig::for_session(SessionId::new("scope"), DeviceId::new("scope"), 0, 1);
        config.tools = advertised_tool_definitions(
            &factory,
            Some(&grant),
            "fake",
            WebCapabilityDegrade::default(),
        );
        config.enable_tool_discovery(vec!["spawn_subagent".into()]);
        assert_eq!(
            config
                .tool_definitions()
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["fs_read"]
        );
    }
}

#[test]
fn durable_discovery_requires_correlated_success_and_resets_at_new_consent_boundary() {
    let mut reduction = DurableToolStateReduction::default();
    reduction.observe(
        1,
        None,
        &discovery_result("forged", ToolResultStatus::Completed),
    );
    reduction.observe(2, None, &discovery_start("failed"));
    reduction.observe(
        3,
        None,
        &discovery_result("failed", ToolResultStatus::Rejected),
    );
    assert!(reduction.snapshot().promoted_tools.is_empty());
    reduction.observe(4, None, &discovery_start("accepted"));
    reduction.observe(
        5,
        None,
        &discovery_result("accepted", ToolResultStatus::Completed),
    );
    assert_eq!(reduction.snapshot().promoted_tools, ["monitor"]);
    reduction.reset_at_session_fork();
    assert!(reduction.snapshot().promoted_tools.is_empty());
    reduction.observe(
        6,
        None,
        &discovery_result("accepted", ToolResultStatus::Completed),
    );
    assert!(reduction.snapshot().promoted_tools.is_empty());
    reduction.observe(
        7,
        None,
        &EventPayload::UserMessage {
            text: "/computer-use".into(),
            attachments: Vec::new(),
            mode: haider_protocol::DeliveryMode::default(),
        },
    );
    assert_eq!(reduction.snapshot().promoted_tools, ["computer"]);
    reduction.reset_at_workspace_selection(8);
    assert!(reduction.snapshot().promoted_tools.is_empty());
}

#[tokio::test]
async fn discovery_survives_cold_journal_and_turn_setup_reduction() {
    let store = haider_core::MemoryStore::new();
    let mut events = [
        envelope(1, discovery_start("discover")),
        envelope(2, discovery_result("discover", ToolResultStatus::Completed)),
    ];
    StoreHandle::append(&store, &mut events)
        .await
        .expect("commit receipt");
    for _ in 0..2 {
        let state = durable_session_tool_state(&store, &SessionId::new("exposure-session"))
            .await
            .expect("cold journal reduction");
        assert_eq!(state.promoted_tools, ["monitor"]);
    }
    assert!(
        TURN_SETUP_REDUCTION_PAYLOAD_KINDS.contains(&"tool_result"),
        "SQL pushdown must retain discovery receipts"
    );
    let selector = TurnSetupReductionSelector {
        run_id: RunId::new("next-run"),
        branch_id: None,
        agent_id: None,
        provider: "fake".into(),
        model: "fake".into(),
        account_scope: None,
        auth_scope: "none".into(),
    };
    let mut reduction = TurnSetupReduction::new(selector);
    for event in events {
        reduction.observe_envelope(event).expect("setup reduction");
    }
    assert_eq!(reduction.durable_tool_state().promoted_tools, ["monitor"]);
}

#[tokio::test]
async fn sqlite_discovery_survives_turn_setup_suffix_and_restart() {
    let root = tempfile::tempdir().expect("discovery profile");
    let store = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("SQLite store");
    let session = SessionId::new("exposure-session");
    let cache = TurnSetupReductionCache::default();
    let selector = |run: &str| TurnSetupReductionSelector {
        run_id: RunId::new(run),
        branch_id: None,
        agent_id: None,
        provider: "fake".into(),
        model: "fake".into(),
        account_scope: None,
        auth_scope: "none".into(),
    };
    // Cache a prefix ending at Started. The receipt arrives in a later
    // page/turn; SQLite indexes this item as item_tool_call, not item.
    let mut start = [envelope(1, discovery_start("discover"))];
    start[0].worker_generation = store.worker_generation();
    StoreHandle::append(&store, &mut start)
        .await
        .expect("commit discovery start");
    let initial = reduce_turn_setup_journal_cached(&store, &session, &cache, selector("turn-1"))
        .await
        .expect("initial setup");
    assert!(initial.durable_tool_state().promoted_tools.is_empty());
    let mut settlement = [
        envelope(2, discovery_result("discover", ToolResultStatus::Completed)),
        envelope(
            3,
            EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("item-discover"),
                item: TurnItem::ToolCall {
                    call_id: "discover".into(),
                    name: "list_tools".into(),
                    args: serde_json::json!({"filter": "monitor"}),
                    status: ToolStatus::Completed,
                    activity: None,
                },
            }),
        ),
    ];
    for event in &mut settlement {
        event.worker_generation = store.worker_generation();
    }
    StoreHandle::append(&store, &mut settlement)
        .await
        .expect("commit discovery settlement");
    for run in ["turn-2", "turn-3"] {
        let state = reduce_turn_setup_journal_cached(&store, &session, &cache, selector(run))
            .await
            .expect("warm setup");
        assert_eq!(state.durable_tool_state().promoted_tools, ["monitor"]);
        assert!(state.durable_tools.discovery_calls.is_empty());
    }
    store.close().await.expect("close first daemon store");
    let restarted = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("restart store");
    let state = reduce_turn_setup_journal_cached(
        &restarted,
        &session,
        &TurnSetupReductionCache::default(),
        selector("turn-4"),
    )
    .await
    .expect("cold setup");
    assert_eq!(state.durable_tool_state().promoted_tools, ["monitor"]);
    assert!(state.durable_tools.discovery_calls.is_empty());
    restarted.close().await.expect("close restarted store");
}

#[test]
fn workspace_selection_preserves_discovery_and_clears_permission_state() {
    let mut reduction = DurableToolStateReduction::default();
    reduction.observe(9, None, &discovery_start("discovered"));
    reduction.observe(
        10,
        None,
        &discovery_result("discovered", ToolResultStatus::Completed),
    );
    reduction.observe(11, None, &discovery_start("in-flight"));
    reduction.grants.push(SessionGrant::for_effect(
        EffectClass::FsWrite,
        "old-workspace",
    ));
    reduction.bindings.insert(
        MenuId::new("old-menu"),
        (EffectClass::FsWrite, "old-intent".into()),
    );
    reduction.explicit_computer_intent = true;
    reduction.mobile_use_active = true;
    reduction.reset_at_workspace_selection(12);
    let state = reduction.snapshot();
    assert_eq!(state.promoted_tools, ["monitor"]);
    assert!(state.grants.is_empty());
    assert!(state.bindings.is_empty());
    assert!(!state.mobile_use_active);
    assert!(!reduction.explicit_computer_intent);
    assert!(reduction.discovery_calls.is_empty());
    reduction.reset_at_session_fork();
    assert!(reduction.snapshot().promoted_tools.is_empty());
}

#[tokio::test]
async fn cold_journal_workspace_selection_preserves_discovery_but_revokes_capability_consent() {
    let store = haider_core::MemoryStore::new();
    let mut selected = envelope(4, discovery_start("unused"));
    selected.payload = haider_protocol::workspace::WorkspaceEventPayload::WorkspaceSelected(
        haider_protocol::workspace::WorkspaceSelected {
            path: "/new-workspace".into(),
            previous_path: Some("/old-workspace".into()),
        },
    )
    .to_payload_value()
    .expect("workspace event")
    .into();
    let mut events = [
        envelope(1, discovery_start("discovered")),
        envelope(
            2,
            discovery_result("discovered", ToolResultStatus::Completed),
        ),
        envelope(
            3,
            EventPayload::UserMessage {
                text: "/mobile-use".into(),
                attachments: Vec::new(),
                mode: haider_protocol::DeliveryMode::default(),
            },
        ),
        selected,
    ];
    StoreHandle::append(&store, &mut events)
        .await
        .expect("commit workspace selection");
    let state = durable_session_tool_state(&store, &SessionId::new("exposure-session"))
        .await
        .expect("cold reduction");
    assert_eq!(state.promoted_tools, ["monitor"]);
    assert!(!state.mobile_use_active);
    let mut setup = TurnSetupReduction::new(TurnSetupReductionSelector {
        run_id: RunId::new("next-run"),
        branch_id: None,
        agent_id: None,
        provider: "fake".into(),
        model: "fake".into(),
        account_scope: None,
        auth_scope: "none".into(),
    });
    for event in events {
        setup.observe_envelope(event).expect("turn setup reduction");
    }
    assert_eq!(
        setup.durable_tool_state().promoted_tools,
        state.promoted_tools
    );
    assert!(!setup.durable_tool_state().mobile_use_active);
}

fn capability_profile_config(
    profile: ToolCapabilityProfile,
    grant: Option<&Grant>,
) -> HarnessConfig {
    let factory: Arc<dyn TurnToolFactory> = Arc::new(ConfiguredToolExposureFactory {
        inner: Arc::new(BrokerToolFactory),
        names: Some(Vec::new()),
        profile: Some(profile),
    });
    let mut config =
        HarnessConfig::for_session(SessionId::new("profile"), DeviceId::new("profile"), 0, 1);
    config.tools =
        advertised_tool_definitions(&factory, grant, "fake", WebCapabilityDegrade::default());
    if let Some(promoted) =
        initial_tool_exposure_for_turn(factory.as_ref(), grant, false, Vec::new())
    {
        config.enable_tool_discovery_with_profile(factory.tool_capability_profile(), promoted);
    }
    config
}

#[test]
fn capability_profile_packs_match_golden_and_report_estimator_delta() {
    let profiles = [
        ("coding", ToolCapabilityProfile::Coding),
        ("inspection", ToolCapabilityProfile::Inspection),
        ("automation", ToolCapabilityProfile::Automation),
        ("discovery", ToolCapabilityProfile::Discovery),
    ];
    let mut packs = std::collections::BTreeMap::new();
    let system = Some(SystemPromptBuilder::shared_immutable_base(
        &[],
        "fixture-grant",
    ));
    for (name, profile) in profiles {
        assert_eq!(ToolCapabilityProfile::from_name(name), Some(profile));
        let config = capability_profile_config(profile, None);
        let estimate =
            estimate_provider_request_input_tokens(&[], &system, config.tool_definitions(), &[]);
        println!(
            "capability_profile={name} estimated_fixed_tokens={estimate} tools={}",
            config.tool_definitions().len()
        );
        packs.insert(name, config.tool_definitions().to_vec());
    }
    assert_eq!(ToolCapabilityProfile::from_name("unknown"), None);
    let actual = serde_json::to_string_pretty(&packs).expect("profile goldens") + "\n";
    // `process_exec` retains the native shell contract in its schema. Keep
    // that platform-specific description in a target-specific fixture while
    // sharing the profile shape and reduction assertions below.
    let fixture = if cfg!(windows) {
        "capability_profiles.windows.json"
    } else {
        "capability_profiles.json"
    };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    if std::env::var_os("HAIDER_UPDATE_CAPABILITY_GOLDEN").is_some() {
        std::fs::write(&path, &actual).expect("write golden");
    }
    let expected = std::fs::read_to_string(path).expect("checked-in profile golden");
    assert_eq!(
        actual,
        expected,
        "capability profile golden mismatch\n{}",
        bounded_unified_diff(&expected, &actual)
    );
    let coding = estimate_provider_request_input_tokens(&[], &system, &packs["coding"], &[]);
    let automation =
        estimate_provider_request_input_tokens(&[], &system, &packs["automation"], &[]);
    assert!(
        automation < coding,
        "fewer schema bytes must reduce the repository estimate"
    );
}

/// Keep a future golden failure useful even when the JSON is large. This is a
/// deliberately small line diff rather than a second platform-sensitive
/// dependency: the complete candidate and fixture remain available locally,
/// while CI gets the first bounded set of changed lines.
fn bounded_unified_diff(expected: &str, actual: &str) -> String {
    const MAX_LINES: usize = 80;
    let expected_lines = expected.lines().collect::<Vec<_>>();
    let actual_lines = actual.lines().collect::<Vec<_>>();
    let mut diff = String::from("--- golden\n+++ runtime\n");
    let mut emitted = 0;
    for (index, (golden, runtime)) in expected_lines.iter().zip(actual_lines.iter()).enumerate() {
        if golden == runtime {
            continue;
        }
        if emitted >= MAX_LINES {
            diff.push_str("... diff truncated ...\n");
            break;
        }
        diff.push_str(&format!(
            "@@ line {} @@\n-{}\n+{}\n",
            index + 1,
            golden,
            runtime
        ));
        emitted += 1;
    }
    if emitted < MAX_LINES && expected_lines.len() != actual_lines.len() {
        let start = expected_lines.len().min(actual_lines.len());
        for (offset, line) in expected_lines[start..].iter().enumerate() {
            if emitted >= MAX_LINES {
                diff.push_str("... diff truncated ...\n");
                break;
            }
            diff.push_str(&format!(
                "@@ line {} @@\n-{}\n+\n",
                start + offset + 1,
                line
            ));
            emitted += 1;
        }
        for (offset, line) in actual_lines[start..].iter().enumerate() {
            if emitted >= MAX_LINES {
                diff.push_str("... diff truncated ...\n");
                break;
            }
            diff.push_str(&format!(
                "@@ line {} @@\n-\n+{}\n",
                start + offset + 1,
                line
            ));
            emitted += 1;
        }
    }
    if emitted == 0 {
        diff.push_str("(only newline formatting differs)\n");
    }
    diff
}

#[test]
fn capability_profile_variants_only_change_windows_process_descriptions() {
    fn normalized_fixture(path: &str) -> (serde_json::Value, usize, Vec<String>) {
        let mut fixture: serde_json::Value = serde_json::from_str(match path {
            "capability_profiles.json" => {
                include_str!("../tests/fixtures/capability_profiles.json")
            }
            "capability_profiles.windows.json" => {
                include_str!("../tests/fixtures/capability_profiles.windows.json")
            }
            _ => unreachable!("only capability profile fixtures are compared"),
        })
        .expect("capability profile fixture JSON");
        let mut descriptions = Vec::new();
        let profiles = fixture
            .as_object_mut()
            .expect("capability profile fixture object");
        for tools in profiles.values_mut() {
            for tool in tools.as_array_mut().expect("profile tool array") {
                if tool.get("name") == Some(&serde_json::Value::String("process_exec".into())) {
                    let description = tool["input_schema"]["properties"]["command"]
                        .get_mut("description")
                        .expect("process_exec command description")
                        .as_str()
                        .expect("process_exec command description string")
                        .to_owned();
                    descriptions.push(description);
                    tool["input_schema"]["properties"]["command"]["description"] =
                        serde_json::Value::String("<platform-specific process description>".into());
                }
            }
        }
        (fixture, descriptions.len(), descriptions)
    }

    // The only platform-conditioned pack field is the compact process_exec
    // shell-syntax hint in advertised_input_schema.
    // `fs_read`'s column field and wording are unconditional manifest/manual
    // content (`haider-tools/src/filesystem.rs:399-417`), so they must remain
    // byte-identical. `computer_manifest` is platform-described too
    // (`haider-tools/src/computer.rs:727-735`) but none of the four profiles
    // advertises `computer` (`haider-core/src/tool_exposure.rs:5-60`).
    let (shared, shared_count, shared_descriptions) =
        normalized_fixture("capability_profiles.json");
    let (windows, windows_count, windows_descriptions) =
        normalized_fixture("capability_profiles.windows.json");
    assert_eq!(
        shared_count, 2,
        "shared fixture must contain both process_exec profiles"
    );
    assert_eq!(
        windows_count, 2,
        "Windows fixture must contain both process_exec profiles"
    );
    assert!(
        shared_descriptions
            .iter()
            .all(|description| description == "POSIX shell program")
    );
    assert!(
        windows_descriptions
            .iter()
            .all(|description| description == "Windows PowerShell program")
    );
    assert_eq!(
        shared, windows,
        "fixtures may diverge only in the cfg-gated process_exec command description"
    );
}

#[test]
fn capability_profiles_intersect_tool_and_effect_grants() {
    let grant = Grant {
        tools: vec![
            "list_tools".into(),
            "fs_read".into(),
            "process_exec".into(),
            "spawn_subagent".into(),
        ],
        effect_ceiling: vec![EffectClass::FsRead],
    };
    let config = capability_profile_config(ToolCapabilityProfile::Automation, Some(&grant));
    assert_eq!(
        config
            .tool_definitions()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["list_tools", "fs_read"]
    );
    let grant = Grant {
        tools: vec!["plan".into()],
        effect_ceiling: Vec::new(),
    };
    let config = capability_profile_config(ToolCapabilityProfile::Discovery, Some(&grant));
    assert_eq!(
        config
            .tool_definitions()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["plan"]
    );
}

#[test]
fn capability_profile_configuration_composes_with_explicit_exposure() {
    for profile_first in [false, true] {
        let dependencies = DaemonDependencies::default();
        let dependencies = if profile_first {
            dependencies
                .with_tool_capability_profile(ToolCapabilityProfile::Automation)
                .with_tool_exposure(Some(vec!["monitor".into()]))
        } else {
            dependencies
                .with_tool_exposure(Some(vec!["monitor".into()]))
                .with_tool_capability_profile(ToolCapabilityProfile::Automation)
        };
        assert_eq!(
            dependencies.tool_factory.tool_capability_profile(),
            ToolCapabilityProfile::Automation
        );
        assert_eq!(
            dependencies.tool_factory.initial_tool_exposure(),
            Some(vec!["monitor".into()])
        );
    }
    let dependencies = DaemonDependencies::default()
        .with_tool_exposure(None)
        .with_tool_capability_profile(ToolCapabilityProfile::Discovery);
    assert!(dependencies.tool_factory.initial_tool_exposure().is_none());
}

#[test]
fn headless_default_and_explicit_profile_precedence_cover_both_modes() {
    for mode in [
        SessionInteractionModeV1::Interactive,
        SessionInteractionModeV1::Autonomous,
    ] {
        let default = if mode.is_interactive() {
            ToolCapabilityProfile::Coding
        } else {
            ToolCapabilityProfile::HeadlessCoding
        };
        for value in [None, Some(""), Some("unknown"), Some("CODING")] {
            assert_eq!(configured_tool_profile(value, mode), default);
        }
        for (name, profile) in [
            ("coding", ToolCapabilityProfile::Coding),
            ("headless", ToolCapabilityProfile::HeadlessCoding),
            ("inspection", ToolCapabilityProfile::Inspection),
            ("automation", ToolCapabilityProfile::Automation),
            ("discovery", ToolCapabilityProfile::Discovery),
        ] {
            assert_eq!(
                configured_tool_profile(Some(&format!(" {name} ")), mode),
                profile
            );
            for profile_first in [false, true] {
                let dependencies = DaemonDependencies::default();
                let dependencies = if profile_first {
                    dependencies
                        .with_tool_capability_profile(profile)
                        .with_tool_exposure(Some(vec!["todo_write".into(), "task_outcome".into()]))
                } else {
                    dependencies
                        .with_tool_exposure(Some(vec!["todo_write".into(), "task_outcome".into()]))
                        .with_tool_capability_profile(profile)
                };
                let factory = dependencies.tool_factory;
                assert_eq!(factory.tool_capability_profile_for_mode(mode), profile);
                let mut config = HarnessConfig::for_session(
                    SessionId::new("profile"),
                    DeviceId::new("profile"),
                    0,
                    1,
                );
                config.tools = advertised_tool_definitions(
                    &factory,
                    None,
                    "fake",
                    WebCapabilityDegrade::default(),
                );
                config.enable_tool_discovery_with_profile(
                    profile,
                    initial_tool_exposure_for_turn(factory.as_ref(), None, false, Vec::new())
                        .expect("explicit exposure"),
                );
                for name in ["todo_write", "task_outcome"] {
                    assert!(
                        config
                            .tool_definitions()
                            .iter()
                            .any(|tool| tool.name == name)
                    );
                }
            }
        }
    }
}

#[test]
fn exposure_only_wrappers_preserve_mode_defaults_and_full_catalog_bypass() {
    for mode in [
        SessionInteractionModeV1::Interactive,
        SessionInteractionModeV1::Autonomous,
    ] {
        let expected_profile = if mode.is_interactive() {
            ToolCapabilityProfile::Coding
        } else {
            ToolCapabilityProfile::HeadlessCoding
        };
        for exposure in [
            Some(Vec::new()),
            Some(vec!["monitor".into()]),
            Some(vec!["todo_write".into(), "task_outcome".into()]),
            None,
        ] {
            // Nest exposure-only wrappers too: each must forward the mode,
            // while the outer wrapper remains authoritative for exposure.
            for nested in [false, true] {
                let dependencies = if nested {
                    DaemonDependencies::default().with_tool_exposure(Some(vec!["ssh_list".into()]))
                } else {
                    DaemonDependencies::default()
                }
                .with_tool_exposure(exposure.clone());
                let factory = dependencies.tool_factory;
                assert_eq!(
                    factory.tool_capability_profile_for_mode(mode),
                    expected_profile
                );
                let full = advertised_tool_definitions(
                    &factory,
                    None,
                    "fake",
                    WebCapabilityDegrade::default(),
                );
                let mut expected = full
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>();
                if let Some(extra) = &exposure {
                    expected.retain(|name| {
                        expected_profile.initial_tools().contains(&name.as_str())
                            || extra.contains(name)
                    });
                }
                let mut config = HarnessConfig::for_session(
                    SessionId::new("wrapper"),
                    DeviceId::new("wrapper"),
                    0,
                    1,
                );
                config.tools = full;
                if let Some(promoted) =
                    initial_tool_exposure_for_turn(factory.as_ref(), None, false, Vec::new())
                {
                    config.enable_tool_discovery_with_profile(
                        factory.tool_capability_profile_for_mode(mode),
                        promoted,
                    );
                }
                let actual = config
                    .tool_definitions()
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>();
                assert_eq!(actual, expected, "{mode:?}, {exposure:?}, nested={nested}");
                assert!(
                    !actual.contains("ssh_list") || exposure.is_none(),
                    "inner exposure must not leak"
                );
            }
        }
    }
}

#[test]
fn orchestration_child_catalog_uses_selected_profile_and_authorized_promotions() {
    let factory = configured_factory(Some(Vec::new()));
    let grant = Grant {
        tools: [
            "list_tools",
            "tool_script",
            "fs_read",
            "fs_write",
            "todo_write",
            "task_outcome",
            "test_run",
            "computer",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        effect_ceiling: vec![EffectClass::FsRead],
    };
    for profile in [
        ToolCapabilityProfile::Coding,
        ToolCapabilityProfile::HeadlessCoding,
        ToolCapabilityProfile::Automation,
    ] {
        for grant in [None, Some(&grant)] {
            for promoted in [
                Vec::new(),
                vec![
                    "todo_write".into(),
                    "task_outcome".into(),
                    "test_run".into(),
                    "computer".into(),
                ],
            ] {
                let factory_arc: Arc<dyn TurnToolFactory> =
                    Arc::new(configured_factory(Some(Vec::new())));
                let mut config = HarnessConfig::for_session(
                    SessionId::new("children"),
                    DeviceId::new("children"),
                    0,
                    1,
                );
                config.tools = advertised_tool_definitions(
                    &factory_arc,
                    grant,
                    "fake",
                    WebCapabilityDegrade::default(),
                );
                config.enable_tool_discovery_with_profile(profile, promoted.clone());
                let expected = config
                    .tool_definitions()
                    .iter()
                    .filter(|tool| {
                        registered_tool_by_name(&tool.name)
                            .is_some_and(|entry| orchestration_bindable(entry.route))
                    })
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>();
                let children = orchestration_entry_child_tools(
                    &factory, profile, grant, None, &promoted, false,
                );
                assert_eq!(
                    children.iter().cloned().collect::<BTreeSet<_>>(),
                    expected,
                    "{profile:?}, grant={}, promoted={promoted:?}",
                    grant.is_some()
                );
                assert_eq!(
                    children.iter().any(|name| name == "todo_write"),
                    profile == ToolCapabilityProfile::Coding || !promoted.is_empty()
                );
                assert!(
                    !children.iter().any(|name| name == "task_outcome"),
                    "task outcomes are not child-bindable"
                );
                if grant.is_some() {
                    assert!(
                        !children
                            .iter()
                            .any(|name| name == "fs_write" || name == "computer"),
                        "promotions cannot widen effect grants"
                    );
                }
                let definition =
                    tool_script_definition_for_names(registered_tools(), Some(&children));
                let wrappers = definition.input_schema["x-haider-orchestration"]["wrappers"]
                    .as_array()
                    .expect("wrapper schemas");
                let advertised = wrappers
                    .iter()
                    .map(|wrapper| wrapper["tool"].as_str().expect("wrapper name").to_owned())
                    .collect::<BTreeSet<_>>();
                assert_eq!(
                    advertised, expected,
                    "discovered tool_script advertises exactly the child ceiling"
                );
                let snapshot = orchestration_wrapper_snapshot(&children);
                assert_eq!(
                    snapshot.wrappers.keys().cloned().collect::<BTreeSet<_>>(),
                    expected,
                    "runtime admission uses the advertised ceiling"
                );
                assert_eq!(
                    definition.input_schema["properties"]["catalog_digest"]["const"],
                    snapshot.catalog_digest
                );
            }
        }
    }
}

#[test]
fn headless_pack_removes_only_tracking_and_tui_pack_matches_existing_golden() {
    let interactive = capability_profile_config(
        configured_tool_profile(None, SessionInteractionModeV1::Interactive),
        None,
    );
    let headless = capability_profile_config(
        configured_tool_profile(None, SessionInteractionModeV1::Autonomous),
        None,
    );
    let fixture = if cfg!(windows) {
        "capability_profiles.windows.json"
    } else {
        "capability_profiles.json"
    };
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(fixture),
        )
        .expect("existing TUI golden"),
    )
    .expect("golden JSON");
    assert_eq!(
        serde_json::to_value(interactive.tool_definitions()).expect("pack"),
        golden["coding"]
    );
    let mut expected = interactive
        .tool_definitions()
        .iter()
        .filter(|tool| !["todo_write", "task_outcome"].contains(&tool.name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    expected
        .iter_mut()
        .find(|tool| tool.name == "list_tools")
        .expect("discovery door")
        .description
        .push_str(
            " For task tracking use filter=\"todo_write,task_outcome\" to enable both in one call.",
        );
    assert_eq!(headless.tool_definitions(), expected);
    assert_eq!(headless.tool_definitions().len(), 8);
    assert_eq!(interactive.tool_definitions().len(), 10);
    assert!(
        headless
            .tool_definitions()
            .iter()
            .any(|tool| tool.name == "spawn_subagent")
    );
    for (name, config) in [("tui", interactive), ("headless", headless)] {
        let bytes = serde_json::to_vec(config.tool_definitions())
            .expect("pack bytes")
            .len();
        let native_bytes: usize = config
            .tool_definitions()
            .iter()
            .map(|tool| {
                tool.name.len()
                    + tool.description.len()
                    + serde_json::to_vec(&tool.input_schema)
                        .expect("schema")
                        .len()
            })
            .sum();
        println!(
            "tracking_pack={name} tools={} native_bytes={native_bytes} json_bytes={bytes}",
            config.tool_definitions().len()
        );
    }
}

#[tokio::test]
async fn headless_dual_discovery_replays_from_sqlite_and_turn_setup() {
    use haider_provider::{FakeProvider, FakeStep};
    let root = tempfile::tempdir().expect("test profile");
    let store = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("SQLite");
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "tracking".into(),
            name: "list_tools".into(),
            args: serde_json::json!({"filter":" TODO_WRITE,task_OUTCOME "}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitToolCall {
            call_id: "todos".into(),
            name: "todo_write".into(),
            args: serde_json::json!({"items":[{"id":1,"text":"Complete fixture","state":"completed"}]}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::EmitToolCall {
            call_id: "outcome".into(),
            name: "task_outcome".into(),
            args: serde_json::json!({"status":"failure","reason":"Deliberate fixture failure"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
    ]));
    let mut config = capability_profile_config(ToolCapabilityProfile::HeadlessCoding, None);
    config.worker_generation = store.worker_generation();
    let (actor, handle) =
        HarnessActor::new_with_dispatcher(config, provider.clone(), Arc::new(store.clone()), None);
    let task = tokio::spawn(actor.run());
    let turn = handle
        .submit_turn(haider_core::SubmitTurn::new("tracking fixture"))
        .await
        .expect("submit");
    let terminal = turn.wait().await.expect("terminal");
    assert_eq!(terminal.state, RunState::Errored);
    assert_eq!(
        terminal.error.expect("explicit task failure").code,
        ErrorCode::TaskFailed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    for name in ["todo_write", "task_outcome"] {
        assert!(!requests[0].tools.iter().any(|tool| tool.name == name));
        assert!(requests[1].tools.iter().any(|tool| tool.name == name));
    }
    handle.stop().await.expect("stop");
    task.await.expect("join");
    let session = SessionId::new("profile");
    let replay = durable_session_tool_state(&store, &session)
        .await
        .expect("durable discovery");
    for name in ["todo_write", "task_outcome"] {
        assert!(replay.promoted_tools.iter().any(|tool| tool == name));
    }
    store.close().await.expect("close first SQLite store");
    let store = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen SQLite");
    let restored = durable_session_tool_state(&store, &session)
        .await
        .expect("cold replay");
    assert_eq!(restored.promoted_tools, replay.promoted_tools);
    let setup = reduce_turn_setup_journal_cached(
        &store,
        &session,
        &TurnSetupReductionCache::default(),
        TurnSetupReductionSelector {
            run_id: RunId::new("next-run"),
            branch_id: None,
            agent_id: None,
            provider: "fake".into(),
            model: "fake".into(),
            account_scope: None,
            auth_scope: "none".into(),
        },
    )
    .await
    .expect("recorded session setup");
    assert_eq!(
        setup.durable_tool_state().promoted_tools,
        restored.promoted_tools
    );
    let mut config = HarnessConfig::for_session(
        session,
        DeviceId::new("profile"),
        0,
        store.worker_generation(),
    );
    config.tools = registered_provider_definitions().to_vec();
    config.enable_tool_discovery_with_profile(
        ToolCapabilityProfile::HeadlessCoding,
        restored.promoted_tools,
    );
    for name in ["todo_write", "task_outcome"] {
        assert!(
            config
                .tool_definitions()
                .iter()
                .any(|tool| tool.name == name)
        );
    }
    store.close().await.expect("close reopened SQLite");
}

struct ProfileFixtureDispatcher;

#[async_trait]
impl ToolDispatcher for ProfileFixtureDispatcher {
    async fn execute(
        &self,
        _run_id: &RunId,
        _item_id: &ItemId,
        call_id: &str,
        name: &str,
        _args: serde_json::Value,
        _cancel: &haider_core::CancelToken,
    ) -> Result<ToolDispatchResult, HaiderError> {
        assert_eq!(name, "process_exec");
        Ok(ToolDispatchResult::Completed(BoundedResult {
            preview: format!(
                "NEEDLE:{call_id}:path=a/b;digest=0123456789;ordinal=17;Unicode=\u{062d}\u{0642}\n"
            ),
            truncated: false,
            truncation: None,
            effects: Vec::new(),
            data: None,
            artifact: None,
            images: Vec::new(),
            cursor: None,
            status: ToolResultStatus::Completed,
            reason: None,
            presentation: None,
            orchestration: None,
        }))
    }
}

/// Replays the economy fixture's seven tool batches (17 results), followed
/// by its eighth/final request. The dispatcher is synthetic; the separate
/// CLI economy capture verifies real process and filesystem effects.
#[tokio::test]
async fn capability_profiles_keep_eight_request_economy_shape_and_committed_needles() {
    use haider_provider::{FakeProvider, FakeStep};
    let mut previous_messages = None;
    for profile in [
        ToolCapabilityProfile::Coding,
        ToolCapabilityProfile::HeadlessCoding,
        ToolCapabilityProfile::Automation,
    ] {
        let mut steps = Vec::new();
        let mut expected_results = std::collections::BTreeMap::new();
        for (batch, count) in [5, 5, 3, 1, 1, 1, 1].into_iter().enumerate() {
            for index in 0..count {
                let call_id = format!("economy-{batch}-{index}");
                expected_results.insert(call_id.clone(), format!("NEEDLE:{call_id}:path=a/b;digest=0123456789;ordinal=17;Unicode=\u{062d}\u{0642}\n"));
                steps.push(FakeStep::EmitToolCall {
                    call_id,
                    name: "process_exec".into(),
                    args: serde_json::json!({"command": "fixture"}),
                });
            }
            steps.push(FakeStep::Finish {
                reason: FinishReason::ToolUse,
            });
        }
        steps.push(FakeStep::EmitText {
            text: "done".into(),
        });
        steps.push(FakeStep::Finish {
            reason: FinishReason::EndTurn,
        });
        let provider = Arc::new(FakeProvider::new(steps));
        let store = Arc::new(haider_core::MemoryStore::new());
        let (actor, handle) = HarnessActor::new_with_dispatcher(
            capability_profile_config(profile, None),
            provider.clone(),
            store.clone(),
            Some(Arc::new(ProfileFixtureDispatcher)),
        );
        let task = tokio::spawn(actor.run());
        let turn = handle
            .submit_turn(haider_core::SubmitTurn::new("run the economy fixture"))
            .await
            .expect("submit");
        assert_eq!(turn.wait().await.expect("terminal").state, RunState::Done);
        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            8,
            "profiles must not add discovery/repair requests"
        );
        let final_results = requests[7]
            .messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                haider_protocol::provider::Block::ToolResult {
                    call_id, preview, ..
                } => Some((call_id.clone(), preview.clone())),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            final_results, expected_results,
            "every committed result survives byte-exactly in tool role"
        );
        let committed = store
            .events(&SessionId::new("profile"))
            .await
            .into_iter()
            .filter_map(|event| match event.payload.decode_event() {
                Ok(EventPayload::ToolResult { call_id, result }) => Some((call_id, result.preview)),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(committed, expected_results);
        let messages = requests
            .iter()
            .map(|request| request.messages.clone())
            .collect::<Vec<_>>();
        if let Some(previous) = &previous_messages {
            assert_eq!(
                &messages, previous,
                "only schemas may change across profiles"
            );
        }
        previous_messages = Some(messages);
        handle.stop().await.expect("stop actor");
        task.await.expect("join actor");
    }
}

struct ModeProfileProviderFactory {
    provider: Arc<haider_provider::FakeProvider>,
}

#[async_trait]
impl ProviderFactory for ModeProfileProviderFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: Arc::clone(&self.provider) as Arc<dyn Provider>,
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: Some(32_000),
            account_alias: None,
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}

const TRACKING_TOOL_NAMES: [&str; 2] = ["todo_write", "task_outcome"];

/// Production profile selection follows the durable session mode at every
/// site that builds a pack: the live turn setup and the manual-compaction
/// summarizer (whose pack must equal the turn pack for cache-prefix parity).
///
/// MUTATION CHECK: pass a fixed mode at the start_turn site. Expected
/// failure: one mode's first request carries the other mode's pack.
/// MUTATION CHECK: pass a fixed mode at the manual-compaction site.
/// Expected failure: the summarizer request's pack differs from the turn's.
#[tokio::test]
async fn session_mode_selects_the_pack_for_turns_and_manual_compaction() {
    assert_session_mode_compaction(false, &TRACKING_TOOL_NAMES).await;
}

#[tokio::test]
async fn durable_tracking_promotions_survive_manual_compaction_without_rediscovery() {
    assert_session_mode_compaction(true, &TRACKING_TOOL_NAMES).await;
}

#[tokio::test]
async fn mode_selected_orchestration_catalog_survives_turns_and_manual_compaction() {
    for discover_before_compaction in [false, true] {
        assert_session_mode_compaction(discover_before_compaction, &["tool_script"]).await;
    }
}

async fn assert_session_mode_compaction(
    discover_before_compaction: bool,
    discovered_tools: &[&str],
) {
    use haider_provider::{FakeProvider, FakeStep};
    const HINT: &str = "filter=\"todo_write,task_outcome\"";
    let discovers_tracking = discovered_tools == TRACKING_TOOL_NAMES.as_slice();
    for mode in [
        SessionInteractionModeV1::Interactive,
        SessionInteractionModeV1::Autonomous,
    ] {
        let label = match (mode.is_interactive(), discovers_tracking) {
            (true, true) => "mode-tui-tracking",
            (true, false) => "mode-tui-orchestration",
            (false, true) => "mode-headless-tracking",
            (false, false) => "mode-headless-orchestration",
        };
        let root = tempfile::tempdir().expect("test profile");
        let store = haider_core::SqliteStoreHandle::open(root.path())
            .await
            .expect("SQLite");
        let answer = |text: &str| {
            vec![
                FakeStep::EmitText { text: text.into() },
                FakeStep::Finish {
                    reason: FinishReason::EndTurn,
                },
            ]
        };
        let discovery = vec![
            FakeStep::EmitToolCall {
                call_id: format!("{label}-discover"),
                name: "list_tools".into(),
                args: serde_json::json!({"filter": discovered_tools.join(",")}),
            },
            FakeStep::Finish {
                reason: FinishReason::ToolUse,
            },
            FakeStep::EmitText {
                text: "after discovery".into(),
            },
            FakeStep::Finish {
                reason: FinishReason::EndTurn,
            },
        ];
        let steps = if discover_before_compaction {
            [
                discovery,
                answer("summary after discovery"),
                answer("next turn without discovery"),
            ]
            .concat()
        } else {
            [
                answer("seed answer"),
                answer("summary of the seed"),
                discovery,
            ]
            .concat()
        };
        let provider = Arc::new(FakeProvider::new(steps));
        let hub = SessionHub::new(
            store.clone(),
            crate::session_hub::SessionHubConfig::default(),
        )
        .expect("hub");
        let manager = WorkerManager::start(
            hub.clone(),
            WorkerDependencies {
                diagnostics: None,
                provider_factory: Arc::new(ModeProfileProviderFactory {
                    provider: provider.clone(),
                }),
                // The production host factory: no injected profile, so the
                // durable session mode alone selects the initial pack.
                tool_factory: Arc::new(BrokerToolFactory),
                delegation: None,
                web_search: None,
            },
            false,
        );
        let manager_handle = manager.handle();
        hub.install_worker_manager(manager_handle.clone())
            .expect("install manager");
        let session_id = SessionId::new(format!("{label}-session"));
        let device_id = DeviceId::new(format!("{label}-device"));
        hub.create_internal_session_with_interaction_mode(
            haider_core::SessionCreateCommand {
                resolved_model: None,
                command_id: format!("create-{label}"),
                request_digest: format!("create-{label}-digest"),
                request_json: format!(r#"{{"session":"{label}"}}"#),
                session_id: session_id.clone(),
                cwd: std::fs::canonicalize(std::env::current_dir().expect("cwd"))
                    .expect("canonical cwd")
                    .to_string_lossy()
                    .into_owned(),
                provider: "fake".into(),
                model_catalog_key: None,
                model: "fake-model".into(),
                max_tokens: 4096,
                max_tokens_source: None,
                permission_overrides: None,
                effort: None,
                fast: false,
                cache_policy: Default::default(),
                system_prompt_version: SystemPromptBuilder::VERSION.into(),
                event_id: EventId::new(format!("created-{label}")),
                device_id: device_id.clone(),
            },
            mode,
            None,
            None,
        )
        .await
        .expect("create session");
        let run_turn = |name: &'static str| {
            let hub = hub.clone();
            let store = store.clone();
            let manager_handle = manager_handle.clone();
            let session_id = session_id.clone();
            let device_id = device_id.clone();
            async move {
                let run_id = RunId::new(format!("{label}-{name}"));
                let accepted = hub
                    .accept_internal_turn(haider_core::TurnAcceptCommand {
                        command_id: format!("submit-{label}-{name}"),
                        request_digest: format!("submit-{label}-{name}-digest"),
                        request_json: format!(r#"{{"turn":"{label}-{name}"}}"#),
                        session_id: session_id.clone(),
                        worker_generation: store.worker_generation(),
                        run_id: run_id.clone(),
                        agent_id: None,
                        branch_id: None,
                        text: format!("{name} turn"),
                        attachments: Vec::new(),
                        mode: DeliveryMode::Queue,
                        queued_event_id: EventId::new(format!("{label}-{name}-queued")),
                        user_event_id: EventId::new(format!("{label}-{name}-user")),
                        active_event_id: EventId::new(format!("{label}-{name}-active")),
                        device_id,
                    })
                    .await
                    .expect("accept turn");
                manager_handle.submit(accepted).await.expect("submit turn");
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let events = store.read(&session_id, 0, 4096).await.expect("events");
                        if events.iter().any(|event| {
                            event.run_id.as_ref() == Some(&run_id)
                                && event.payload.decode_event().is_ok_and(|payload| {
                                    matches!(payload, EventPayload::RunState(RunState::Done))
                                })
                        }) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("turn completes");
            }
        };
        run_turn(if discover_before_compaction {
            "discover"
        } else {
            "seed"
        })
        .await;
        if discover_before_compaction {
            let durable = durable_session_tool_state(&store, &session_id)
                .await
                .expect("durable tools");
            for &name in discovered_tools {
                assert!(
                    durable.promoted_tools.iter().any(|tool| tool == name),
                    "committed discovery: {name}"
                );
            }
        }
        // The Done fact can land a beat before the worker slot releases.
        let mut attempt = 0;
        loop {
            match manager_handle
                .compact(
                    session_id.clone(),
                    format!("compact-{label}"),
                    store.worker_generation(),
                    None,
                )
                .await
            {
                Ok(_) => break,
                Err(error) if error.code == ErrorCode::Busy && attempt < 200 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => panic!("manual compaction failed: {error:?}"),
            }
        }
        run_turn(if discover_before_compaction {
            "next"
        } else {
            "discover"
        })
        .await;

        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            4,
            "{label}: two ordinary turns, one summary, one discovery continuation"
        );
        let names = |index: usize| {
            requests[index]
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        };
        let tracking = |index: usize| {
            TRACKING_TOOL_NAMES
                .iter()
                .filter(|name| names(index).iter().any(|tool| tool == *name))
                .count()
        };
        let hinted = |index: usize| {
            requests[index]
                .tools
                .iter()
                .find(|tool| tool.name == "list_tools")
                .expect("discovery door")
                .description
                .contains(HINT)
        };
        let expected_profile = if mode.is_interactive() {
            ToolCapabilityProfile::Coding
        } else {
            ToolCapabilityProfile::HeadlessCoding
        };
        let mut expected_names = expected_profile
            .initial_tools()
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        expected_names.sort();
        let mut first = names(0);
        first.sort();
        assert_eq!(first, expected_names, "{label}: initial pack follows mode");
        assert_eq!(
            hinted(0),
            !mode.is_interactive(),
            "{label}: hint only headless"
        );
        let expected_tracking = if mode.is_interactive() || discovers_tracking {
            2
        } else {
            0
        };
        if discover_before_compaction {
            assert_eq!(
                tracking(1),
                expected_tracking,
                "discovery exposes only the requested tracking schemas"
            );
            assert_eq!(names(2), names(1), "summarizer retains the promoted pack");
            assert_eq!(
                names(3),
                names(1),
                "next turn retains both without rediscovery"
            );
            assert_eq!(hinted(2), hinted(1), "summarizer preserves the hint state");
            assert_eq!(hinted(3), hinted(1), "next turn preserves the hint state");
        } else {
            assert_eq!(
                names(1),
                names(0),
                "{label}: summarizer equals the turn pack"
            );
            assert_eq!(names(2), names(0), "{label}: post-compaction turn pack");
            assert_eq!(
                hinted(1),
                hinted(0),
                "{label}: summarizer keeps the hint state"
            );
        }
        if mode.is_interactive() {
            assert_eq!(tracking(0), 2, "TUI pack keeps both tracking tools");
            if discovers_tracking {
                assert_eq!(names(3), names(0), "TUI pack is unchanged by discovery");
            }
        } else {
            assert_eq!(tracking(0), 0, "headless pack defers both tracking tools");
            if !discover_before_compaction {
                assert_eq!(tracking(1), 0, "headless summarizer defers both");
            }
            assert_eq!(
                tracking(3),
                expected_tracking,
                "one list_tools call exposes only the requested schemas"
            );
        }
        let mut expected_after_discovery = expected_names.clone();
        expected_after_discovery.extend(discovered_tools.iter().map(|name| (*name).to_owned()));
        expected_after_discovery.sort();
        expected_after_discovery.dedup();
        let promoted_requests: &[usize] = if discover_before_compaction {
            &[1, 2, 3]
        } else {
            &[3]
        };
        for &index in promoted_requests {
            let mut actual = names(index);
            actual.sort();
            assert_eq!(actual, expected_after_discovery, "{label}: request {index}");
            if !discovers_tracking {
                // Observe the schema delivered by the real turn/compaction
                // callers, not only the helper's selected-profile argument.
                let script = requests[index]
                    .tools
                    .iter()
                    .find(|tool| tool.name == "tool_script")
                    .expect("discovered orchestration schema");
                let children = script.input_schema["x-haider-orchestration"]["wrappers"]
                    .as_array()
                    .expect("orchestration wrappers")
                    .iter()
                    .map(|wrapper| wrapper["tool"].as_str().expect("child name").to_owned())
                    .collect::<BTreeSet<_>>();
                let expected_children = expected_profile
                    .initial_tools()
                    .iter()
                    .filter(|name| {
                        registered_tool_by_name(name)
                            .is_some_and(|entry| orchestration_bindable(entry.route))
                    })
                    .map(|name| (*name).to_owned())
                    .collect::<BTreeSet<_>>();
                assert_eq!(
                    children, expected_children,
                    "{label}: request {index} child catalog follows durable mode"
                );
                assert_eq!(children.contains("todo_write"), mode.is_interactive());
                assert!(!children.contains("task_outcome"));
            }
        }
        let events = store.read(&session_id, 0, 4096).await.expect("events");
        let discoveries = events.iter().filter(|event| {
            event.payload.decode_event().is_ok_and(|payload| matches!(payload,
                EventPayload::Item(ItemEvent::Started { item: TurnItem::ToolCall { name, .. }, .. }) if name == "list_tools"
            ))
        }).count();
        assert_eq!(
            discoveries, 1,
            "compaction and the next turn must not rediscover"
        );
        manager.shutdown().await.expect("manager shutdown");
        hub.shutdown().await.expect("hub shutdown");
        store.close().await.expect("store close");
    }
}
