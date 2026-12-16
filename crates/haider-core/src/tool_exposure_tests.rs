#![allow(clippy::expect_used)]

use super::*;

fn definition(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: format!("Use {name}"),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

fn config() -> HarnessConfig {
    let mut config = HarnessConfig::for_session(
        SessionId::new("discovery-session"),
        DeviceId::new("discovery-device"),
        1,
        1,
    );
    config.system_prompt = Some("stable policy".into());
    config.tools = [
        "list_tools",
        "todo_write",
        "fs_read",
        "fs_glob",
        "fs_search",
        "fs_write",
        "fs_edit",
        "process_exec",
        "spawn_subagent",
        "computer",
        "monitor",
        "plan",
        "ssh_list",
        "web_fetch",
    ]
    .into_iter()
    .map(definition)
    .collect();
    config.enable_tool_discovery(Vec::new());
    config
}

fn names(config: &HarnessConfig) -> Vec<&str> {
    config
        .tool_definitions()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

#[test]
fn rich_discovery_details_preserve_authorization_and_compact_promotion() {
    let mut config = config();
    let mut details = definition("process_exec");
    details.description = "Detailed teardown: TERM, grace, then KILL".into();
    details.input_schema = serde_json::json!({"type":"object", "properties":{"command":{"type":"string", "maxLength":8192}}});
    let mut forbidden = definition("not_authorized");
    forbidden.description = "Detailed teardown".into();
    let before = config.tool_definitions().to_vec();
    let digest = config.canonical_tool_pack_digest();
    config.install_tool_discovery_details(vec![details.clone(), forbidden].into());
    assert_eq!(config.tool_definitions(), before);
    assert_eq!(config.canonical_tool_pack_digest(), digest);
    for filter in ["process_exec", "teardown"] {
        let result = config.discovered_tool_result(serde_json::json!({"filter":filter}));
        let payload: serde_json::Value = serde_json::from_str(&result.preview).expect("discovery");
        assert_eq!(payload["tools"], serde_json::json!([details]));
        config.promote_committed_tools(&result);
        assert_eq!(
            config.tool_definitions(),
            before,
            "promotion keeps compact schemas"
        );
        assert_eq!(config.canonical_tool_pack_digest(), digest);
    }
    let result = config.discovered_tool_result(serde_json::json!({"filter":"not_authorized"}));
    let payload: serde_json::Value = serde_json::from_str(&result.preview).expect("discovery");
    assert_eq!(payload["tools"], serde_json::json!([]));
}

#[test]
fn rich_discovery_survives_catalog_projection_with_scoped_wrappers() {
    #[derive(Debug)]
    struct Projection;
    impl ToolCatalogProjection for Projection {
        fn project(
            &self,
            authorized: &[ToolDefinition],
            _: &[ToolDefinition],
        ) -> Arc<[ToolDefinition]> {
            let mut projected = authorized.to_vec();
            for tool in &mut projected {
                if tool.name == "custom_tool" {
                    tool.description = "Projected custom contract".into();
                } else if tool.name == "tool_script" {
                    tool.input_schema =
                        serde_json::json!({"type":"object", "properties":{"version":{"const":1}}});
                }
            }
            projected.into()
        }
        fn activate(&self, _: &[ToolDefinition]) {}
        fn install(&self, _: &Arc<dyn ToolCatalogSnapshot>, _: Arc<[ToolDefinition]>) {}
    }
    let mut config = HarnessConfig::for_session(
        SessionId::new("rich-projection"),
        DeviceId::new("test-device"),
        1,
        1,
    );
    let compact = definition("tool_script");
    config.tools = vec![
        definition("list_tools"),
        definition("process_exec"),
        compact.clone(),
        definition("custom_tool"),
    ];
    config.enable_tool_discovery(Vec::new());
    config.tool_catalog_projection = Some(Arc::new(Projection));
    let mut process = definition("process_exec");
    process.description = "Full process lifecycle".into();
    process.input_schema = serde_json::json!({"type":"object", "properties":{"command":{"type":"string", "maxLength":8192}}});
    let mut wrapper = compact.clone();
    wrapper.description = "Unscoped wrapper documentation".into();
    config.install_tool_discovery_details(vec![process.clone(), wrapper].into());
    let result = config.discovered_tool_result(
        serde_json::json!({"filter":"process_exec,tool_script,custom_tool"}),
    );
    let payload: serde_json::Value = serde_json::from_str(&result.preview).expect("discovery");
    let mut scoped = compact;
    scoped.input_schema =
        serde_json::json!({"type":"object", "properties":{"version":{"const":1}}});
    let mut custom = definition("custom_tool");
    custom.description = "Projected custom contract".into();
    assert_eq!(
        payload["tools"],
        serde_json::json!([process, scoped, custom])
    );
}

fn full_spawn_definition() -> ToolDefinition {
    let manifest = haider_tools::spawn_subagent_manifest();
    ToolDefinition {
        name: manifest.name,
        description: manifest.description,
        input_schema: manifest.input_schema,
    }
}

fn spawn_config(promoted: Vec<String>) -> HarnessConfig {
    let mut config = HarnessConfig::for_session(
        SessionId::new("spawn-discovery"),
        DeviceId::new("discovery-device"),
        1,
        1,
    );
    config.tools = vec![
        definition("list_tools"),
        full_spawn_definition(),
        definition("web_fetch"),
    ];
    config.enable_tool_discovery(promoted);
    config
}

fn advertised_spawn(config: &HarnessConfig) -> &ToolDefinition {
    config
        .tool_definitions()
        .iter()
        .find(|tool| tool.name == "spawn_subagent")
        .expect("advertised spawn")
}

#[test]
fn default_spawn_preserves_required_contract_and_full_discovery() {
    let mut config = spawn_config(Vec::new());
    let full = full_spawn_definition();
    let default = advertised_spawn(&config).clone();
    assert_eq!(
        default.input_schema["properties"]
            .as_object()
            .expect("required properties")
            .len(),
        4
    );
    for name in ["task", "prompt", "background", "wait_ms"] {
        assert_eq!(
            default.input_schema["properties"][name],
            full.input_schema["properties"][name]
        );
    }
    for key in ["type", "required", "additionalProperties"] {
        assert_eq!(default.input_schema[key], full.input_schema[key]);
    }
    for guidance in [
        "inherits model/provider",
        "Waits by default",
        "background/wait_ms",
        "list_tools(filter=\"spawn_subagent\")",
    ] {
        assert!(default.description.contains(guidance));
    }
    assert!(default.description.len() <= 125);
    assert!(tool_call_within_advertised_ceiling(
        &config,
        "spawn_subagent"
    ));
    let old_digest = config.canonical_tool_pack_digest();
    let result = config.discovered_tool_result(serde_json::json!({"filter": "spawn_subagent"}));
    let payload: serde_json::Value = serde_json::from_str(&result.preview).expect("discovery JSON");
    let discovered: ToolDefinition =
        serde_json::from_value(payload["tools"][0].clone()).expect("full discovered definition");
    assert_eq!(discovered, full);
    assert_eq!(
        advertised_spawn(&config),
        &default,
        "discovery is not yet committed"
    );
    let mut rejected = result.clone();
    rejected.status = ToolResultStatus::Rejected;
    config.promote_committed_tools(&rejected);
    assert_eq!(advertised_spawn(&config), &default);
    config.promote_committed_tools(&result);
    assert_eq!(advertised_spawn(&config), &full);
    assert_ne!(config.canonical_tool_pack_digest(), old_digest);
    let promoted_digest = config.canonical_tool_pack_digest();
    config.promote_committed_tools(&result);
    assert_eq!(config.canonical_tool_pack_digest(), promoted_digest);
    let restored = spawn_config(vec!["spawn_subagent".into()]);
    assert_eq!(restored.tool_definitions(), config.tool_definitions());
    assert_eq!(restored.canonical_tool_pack_digest(), promoted_digest);
}

#[test]
fn spawn_projection_survives_owned_refresh_and_provider_fallback() {
    for promoted in [false, true] {
        let mut config = spawn_config(if promoted {
            vec!["spawn_subagent".into()]
        } else {
            Vec::new()
        });
        let expected = advertised_spawn(&config).clone();
        config.install_provider_derived_request_state(&ProviderDerivedRequestState::default());
        assert_eq!(advertised_spawn(&config), &expected);
        let full = config
            .tool_exposure
            .as_ref()
            .expect("exposure")
            .current
            .clone();
        assert_eq!(
            full.iter().find(|tool| tool.name == "spawn_subagent"),
            Some(&full_spawn_definition())
        );
        let current: Arc<[ToolDefinition]> = full
            .iter()
            .filter(|tool| tool.name != "web_fetch")
            .cloned()
            .collect::<Vec<_>>()
            .into();
        let state = ProviderDerivedRequestState {
            tool_result_images_supported: false,
            local_web_tool_names: Vec::new(),
            provider_fallback_local_web_tool_names: vec!["web_fetch".into()],
        };
        config.install_shared_tool_packs(
            SharedToolPacks {
                base: full.clone(),
                local_web_tool_names: vec!["web_fetch".into()].into(),
                current_digest: canonical_tool_definitions_digest(&current),
                current,
                fallback: Some((full.clone(), canonical_tool_definitions_digest(&full))),
                variants: Arc::default(),
            },
            &state,
        );
        config.install_provider_derived_request_state(&state);
        assert_eq!(advertised_spawn(&config), &expected);
        config.activate_provider_tool_fallback();
        assert_eq!(advertised_spawn(&config), &expected);
        let discovery =
            config.discovered_tool_result(serde_json::json!({"filter": "spawn_subagent"}));
        config.promote_committed_tools(&discovery);
        assert_eq!(advertised_spawn(&config), &full_spawn_definition());
    }
}

#[test]
fn default_spawn_projection_keeps_unfamiliar_schemas_intact() {
    assert!(default_delegation_definition(&definition("spawn_subagent")).is_none());
    let mut missing = full_spawn_definition();
    missing.input_schema["properties"]
        .as_object_mut()
        .expect("properties")
        .remove("prompt");
    assert!(default_delegation_definition(&missing).is_none());
    let mut additional_required = full_spawn_definition();
    additional_required.input_schema["required"] = serde_json::json!(["task", "prompt", "model"]);
    assert!(default_delegation_definition(&additional_required).is_none());
    let mut conditional = full_spawn_definition();
    conditional.input_schema["if"] = serde_json::json!({"required": ["provider"]});
    conditional.input_schema["then"] = serde_json::json!({"required": ["model"]});
    assert!(default_delegation_definition(&conditional).is_none());
}

#[test]
fn default_coding_surface_and_catalog_read_do_not_promote() {
    let config = config();
    assert_eq!(
        names(&config),
        [
            "list_tools",
            "todo_write",
            "fs_read",
            "fs_glob",
            "fs_search",
            "fs_write",
            "fs_edit",
            "process_exec",
            "spawn_subagent",
        ]
    );
    let before = config.canonical_tool_pack_digest();
    let listing = config.discovered_tool_result(serde_json::json!({}));
    let payload: serde_json::Value = serde_json::from_str(&listing.preview).expect("catalog JSON");
    assert!(
        payload["tools"]
            .as_array()
            .expect("names")
            .contains(&serde_json::json!("monitor"))
    );
    assert!(listing.data.is_none());
    assert_eq!(before, config.canonical_tool_pack_digest());
    assert!(!tool_call_within_advertised_ceiling(&config, "monitor"));
    assert!(tool_call_within_advertised_ceiling(&config, "exec"));
    assert!(tool_call_within_advertised_ceiling(
        &config,
        "spawn_subagent"
    ));
}

#[test]
fn discovery_promotes_once_in_catalog_order_and_keeps_policy_byte_stable() {
    let mut first = config();
    let mut second = config();
    let initial = usage_prefix_digests(&first, &[]);
    for name in ["plan", "monitor", "plan"] {
        let result = first.discovered_tool_result(serde_json::json!({"filter": name}));
        assert!(!names(&first).contains(&"computer"));
        first.promote_committed_tools(&result);
    }
    for name in ["monitor", "plan"] {
        let result = second.discovered_tool_result(serde_json::json!({"filter": name}));
        second.promote_committed_tools(&result);
    }
    assert_eq!(first.tool_definitions(), second.tool_definitions());
    assert_eq!(
        first.canonical_tool_pack_digest(),
        second.canonical_tool_pack_digest()
    );
    assert_eq!(first.system_prompt, second.system_prompt);
    let promoted = usage_prefix_digests(&first, &[]);
    let key = CacheDiagnosticKey::from_bytes([0x71; 32]);
    let old = cache_breakpoint_hashes(&key, &initial);
    let new = cache_breakpoint_hashes(&key, &promoted);
    assert_eq!(old.system, new.system);
    assert_ne!(old.tools, new.tools);
    assert_ne!(old.history, new.history);
    assert!(tool_call_within_advertised_ceiling(&first, "monitor"));
    let stable = first.canonical_tool_pack_digest();
    let repeat = first.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    first.promote_committed_tools(&repeat);
    assert_eq!(stable, first.canonical_tool_pack_digest());
}

#[test]
fn discovery_cannot_promote_outside_catalog_or_from_rejected_results() {
    let mut config = config();
    let original = names(&config)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for args in [
        serde_json::json!({"filter": "mobile"}),
        serde_json::json!({"filter": 7}),
        serde_json::json!({"filter": "x".repeat(129)}),
    ] {
        let result = config.discovered_tool_result(args);
        config.promote_committed_tools(&result);
    }
    assert_eq!(names(&config), original);
    let mut rejected = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    rejected.status = ToolResultStatus::Rejected;
    config.promote_committed_tools(&rejected);
    assert_eq!(names(&config), original);
}

#[test]
fn durable_promotions_cannot_restore_a_disabled_tool_or_widen_a_new_pack() {
    let mut config = config();
    let receipt = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    config.promote_committed_tools(&receipt);
    assert!(tool_call_within_advertised_ceiling(&config, "monitor"));

    // A later turn's authorization/standalone pack is the ceiling even
    // when replay restores the name of a tool discovered on an older pack.
    config.tools = vec![definition("list_tools"), definition("fs_read")];
    config.shared_tools = None;
    config.refresh_tool_exposure();
    assert!(!tool_call_within_advertised_ceiling(&config, "monitor"));
    let denied = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    assert!(matches!(&denied.data,
        Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted })
            if promoted.is_empty()
    ));
    config.promote_committed_tools(&denied);
    config.promote_committed_tools(&receipt);
    assert_eq!(names(&config), ["list_tools", "fs_read"]);
    assert!(!tool_call_within_advertised_ceiling(&config, "monitor"));
}

#[test]
fn broad_discovery_promotes_only_described_rows_with_honest_truncation() {
    let mut config = config();
    let result = config.discovered_tool_result(serde_json::json!({"filter": "use"}));
    assert!(result.truncated);
    let truncation = result.truncation.as_ref().expect("typed truncation");
    assert!(truncation.original_bytes > truncation.payload_bytes);
    assert!(result.preview.contains("[haider:truncated "));
    let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) = &result.data
    else {
        panic!("typed discovery receipt");
    };
    assert_eq!(promoted.len(), DISCOVERY_ROW_CAP);
    let page: serde_json::Value =
        serde_json::from_str(result.payload_text()).expect("bounded page");
    assert_eq!(
        page["tools"].as_array().expect("described rows").len(),
        promoted.len()
    );
    config.promote_committed_tools(&result);
    assert!(
        !names(&config).contains(&"monitor"),
        "an omitted row must remain hidden"
    );
}

#[test]
fn provider_refresh_and_fallback_preserve_the_discovery_tier() {
    let mut config = config();
    let full = config
        .tool_exposure
        .as_ref()
        .expect("exposure")
        .current
        .clone();
    let state = ProviderDerivedRequestState {
        tool_result_images_supported: false,
        local_web_tool_names: Vec::new(),
        provider_fallback_local_web_tool_names: vec!["web_fetch".into()],
    };
    let current: Arc<[ToolDefinition]> = full
        .iter()
        .filter(|tool| tool.name != "web_fetch")
        .cloned()
        .collect::<Vec<_>>()
        .into();
    config.install_shared_tool_packs(
        SharedToolPacks {
            base: full.clone(),
            local_web_tool_names: vec!["web_fetch".into()].into(),
            current_digest: canonical_tool_definitions_digest(&current),
            current,
            fallback: Some((full.clone(), canonical_tool_definitions_digest(&full))),
            variants: Arc::default(),
        },
        &state,
    );
    let result = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    config.promote_committed_tools(&result);
    config.install_provider_derived_request_state(&state);
    assert!(names(&config).contains(&"monitor"));
    assert!(!names(&config).contains(&"computer"));
    assert!(names(&config).contains(&"spawn_subagent"));
    config.activate_provider_tool_fallback();
    let result = config.discovered_tool_result(serde_json::json!({"filter": "web_fetch"}));
    config.promote_committed_tools(&result);
    assert!(names(&config).contains(&"web_fetch"));
    assert!(names(&config).contains(&"monitor"));
    assert!(!names(&config).contains(&"computer"));
    assert!(names(&config).contains(&"spawn_subagent"));
}

#[test]
fn default_delegation_does_not_restore_a_tool_removed_by_provider_refresh() {
    let mut config = config();
    assert!(tool_call_within_advertised_ceiling(
        &config,
        "spawn_subagent"
    ));
    config.tools = vec![definition("list_tools"), definition("fs_read")];
    config.shared_tools = None;
    config.refresh_tool_exposure();
    let result = config.discovered_tool_result(serde_json::json!({"filter": "spawn_subagent"}));
    config.promote_committed_tools(&result);
    assert_eq!(names(&config), ["list_tools", "fs_read"]);
    assert!(!tool_call_within_advertised_ceiling(
        &config,
        "spawn_subagent"
    ));
}

/// VERIFIER F3: the standalone owned tools vector becomes a shared filtered
/// view on enablement. A provider refresh without a base must not discard
/// the full catalog when it resets that shared view.
#[test]
fn owned_catalog_survives_provider_refresh_without_a_provider_base() {
    let mut config = config();
    let initial = config.shared_tool_definitions();
    let digest = config.canonical_tool_pack_digest();
    let state = ProviderDerivedRequestState::default();
    config.install_provider_derived_request_state(&state);
    assert_eq!(config.tool_definitions(), initial.as_ref());
    assert_eq!(config.canonical_tool_pack_digest(), digest);
    let result = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    config.promote_committed_tools(&result);
    assert!(names(&config).contains(&"monitor"));
    let promoted = config.shared_tool_definitions();
    config.install_provider_derived_request_state(&state);
    assert_eq!(config.tool_definitions(), promoted.as_ref());
    assert!(!names(&config).contains(&"computer"));
}

/// VERIFIER F3: public owned provider bases derive owned fallback vectors;
/// exposure must retain those before installing its shared filtered view.
#[test]
fn owned_provider_base_retains_fallback_across_enablement_and_refresh() {
    let mut config = HarnessConfig::for_session(
        SessionId::new("owned-fallback"),
        DeviceId::new("owned-fallback"),
        0,
        1,
    );
    config.provider_tool_base = Some(
        ["list_tools", "fs_read", "monitor", "web_fetch"]
            .into_iter()
            .map(definition)
            .collect(),
    );
    config.provider_local_web_tools = vec![definition("web_fetch")];
    let state = ProviderDerivedRequestState {
        tool_result_images_supported: false,
        local_web_tool_names: Vec::new(),
        provider_fallback_local_web_tool_names: vec!["web_fetch".into()],
    };
    config.install_provider_derived_request_state(&state);
    assert!(!config.provider_tool_fallback_tools.is_empty());
    config.enable_tool_discovery(Vec::new());
    assert!(config.has_provider_tool_fallback());
    let result = config.discovered_tool_result(serde_json::json!({"filter": "monitor"}));
    config.promote_committed_tools(&result);
    config.install_provider_derived_request_state(&state);
    assert!(config.has_provider_tool_fallback());
    assert!(names(&config).contains(&"monitor"));
    config.activate_provider_tool_fallback();
    let result = config.discovered_tool_result(serde_json::json!({"filter": "web_fetch"}));
    config.promote_committed_tools(&result);
    assert!(names(&config).contains(&"web_fetch"));
    assert!(names(&config).contains(&"monitor"));
}

#[tokio::test]
async fn discovery_is_committed_before_the_next_request_advertises_it() {
    use haider_provider::{FakeProvider, FakeStep};
    let provider = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitToolCall {
            call_id: "discover".into(),
            name: "list_tools".into(),
            args: serde_json::json!({"filter": "monitor"}),
        },
        FakeStep::Finish {
            reason: FinishReason::ToolUse,
        },
        FakeStep::ExpectToolResult {
            call_id: "discover".into(),
        },
        FakeStep::EmitText {
            text: "done".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
        FakeStep::EmitText {
            text: "next turn".into(),
        },
        FakeStep::Finish {
            reason: FinishReason::EndTurn,
        },
    ]));
    let store = Arc::new(crate::MemoryStore::new());
    let handle = HarnessActor::spawn(config(), provider.clone(), store.clone());
    for text in ["discover monitor", "continue"] {
        let turn = handle
            .submit_turn(crate::SubmitTurn::new(text))
            .await
            .expect("submit");
        assert_eq!(turn.wait().await.expect("terminal").state, RunState::Done);
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(!requests[0].tools.iter().any(|tool| tool.name == "monitor"));
    assert!(requests[1].tools.iter().any(|tool| tool.name == "monitor"));
    assert_eq!(requests[1].tools, requests[2].tools);
    assert_eq!(requests[0].system_prompt, requests[2].system_prompt);
    let events = store.events(&SessionId::new("discovery-session")).await;
    assert!(events.iter().any(|event| matches!(event.payload.decode_event(), Ok(EventPayload::ToolResult { result: BoundedResult { data: Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }), .. }, .. }) if promoted == ["monitor"])));
}

#[test]
fn capability_profiles_preserve_promotions_across_refresh_and_grant_narrowing() {
    for profile in [
        ToolCapabilityProfile::Coding,
        ToolCapabilityProfile::HeadlessCoding,
        ToolCapabilityProfile::Inspection,
        ToolCapabilityProfile::Automation,
        ToolCapabilityProfile::Discovery,
    ] {
        let mut config = config();
        config.restore_owned_tool_exposure();
        config.shared_tools = None;
        config.enable_tool_discovery_with_profile(profile, vec!["monitor".into(), "mobile".into()]);
        assert!(names(&config).contains(&"monitor"));
        assert!(!names(&config).contains(&"mobile"));
        let result = config.discovered_tool_result(serde_json::json!({"filter": "spawn_subagent"}));
        config.promote_committed_tools(&result);
        let before = config.shared_tool_definitions();
        config.install_provider_derived_request_state(&ProviderDerivedRequestState::default());
        assert_eq!(config.tool_definitions(), before.as_ref());
        // A refreshed grant can remove even a durably promoted name.
        config.tools = vec![definition("list_tools"), definition("fs_read")];
        config.shared_tools = None;
        config.refresh_tool_exposure();
        assert!(!names(&config).contains(&"spawn_subagent"));
        assert!(!names(&config).contains(&"monitor"));
        assert_eq!(
            config.tool_exposure.as_ref().expect("exposure").profile,
            profile
        );
    }
}

#[test]
fn capability_profile_without_discovery_preserves_complete_restricted_catalog() {
    for profile in [
        ToolCapabilityProfile::Automation,
        ToolCapabilityProfile::Discovery,
    ] {
        let mut config = HarnessConfig::for_session(
            SessionId::new("restricted"),
            DeviceId::new("restricted"),
            0,
            1,
        );
        let full = vec![definition("plan"), full_spawn_definition()];
        config.tools = full.clone();
        config.enable_tool_discovery_with_profile(profile, vec!["process_exec".into()]);
        assert_eq!(config.tool_definitions(), full);
        config.install_provider_derived_request_state(&ProviderDerivedRequestState::default());
        assert_eq!(config.tool_definitions(), full);
    }
}

#[test]
fn capability_profile_fallback_reapplies_profile_and_durable_promotions() {
    let mut config = config();
    let full = config
        .tool_exposure
        .as_ref()
        .expect("exposure")
        .current
        .clone();
    config.tools = full.to_vec();
    config.shared_tools = None;
    config.provider_tool_fallback_tools = full.to_vec();
    config.enable_tool_discovery_with_profile(
        ToolCapabilityProfile::Inspection,
        vec!["web_fetch".into()],
    );
    let before = config.shared_tool_definitions();
    config.activate_provider_tool_fallback();
    assert_eq!(config.tool_definitions(), before.as_ref());
    assert!(!names(&config).contains(&"process_exec"));
    assert!(names(&config).contains(&"web_fetch"));
}

#[test]
fn task_outcome_is_initially_visible_only_when_granted() {
    let mut allowed = HarnessConfig::for_session(
        SessionId::new("outcome-discovery"),
        DeviceId::new("discovery-device"),
        1,
        1,
    );
    allowed.tools.push(definition("task_outcome"));
    allowed.enable_tool_discovery(Vec::new());
    assert!(names(&allowed).contains(&"task_outcome"));
    assert!(!names(&config()).contains(&"task_outcome"));
}

#[test]
fn headless_tracking_discovery_preserves_interactive_pack_and_authorization() {
    let mut interactive = config();
    interactive.restore_owned_tool_exposure();
    interactive.shared_tools = None;
    interactive.tools.push(definition("task_outcome"));
    interactive.enable_tool_discovery(Vec::new());
    let full = interactive
        .tool_exposure
        .as_ref()
        .expect("full catalog")
        .current
        .clone();
    let expected = interactive.tool_definitions().to_vec();
    for profile in [
        ToolCapabilityProfile::HeadlessCoding,
        ToolCapabilityProfile::Automation,
    ] {
        let mut headless = interactive.clone();
        headless.tools = full.to_vec();
        headless.shared_tools = None;
        headless.enable_tool_discovery_with_profile(profile, Vec::new());
        assert!(!names(&headless).contains(&"todo_write"));
        assert!(!names(&headless).contains(&"task_outcome"));
        for name in ["todo_write", "task_outcome"] {
            assert!(!tool_call_within_advertised_ceiling(&headless, name));
        }
        let result = headless.discovered_tool_result(
            serde_json::json!({"filter":" TODO_WRITE ,task_OUTCOME,todo_write "}),
        );
        let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) =
            &result.data
        else {
            panic!("discovery receipt")
        };
        assert_eq!(promoted, &["todo_write", "task_outcome"]);
        assert!(
            !names(&headless).contains(&"todo_write"),
            "commit before promotion"
        );
        let mut rejected = result.clone();
        rejected.status = ToolResultStatus::Rejected;
        headless.promote_committed_tools(&rejected);
        assert!(!names(&headless).contains(&"task_outcome"));
        headless.promote_committed_tools(&result);
        assert!(names(&headless).contains(&"todo_write"));
        assert!(names(&headless).contains(&"task_outcome"));
        for name in ["todo_write", "task_outcome"] {
            assert!(tool_call_within_advertised_ceiling(&headless, name));
        }
        let mut restored = headless.clone();
        restored.tools = restored
            .tool_exposure
            .as_ref()
            .expect("exposure")
            .current
            .to_vec();
        restored.shared_tools = None;
        restored.enable_tool_discovery_with_profile(profile, promoted.clone());
        assert_eq!(restored.tool_definitions(), headless.tool_definitions());
        // Refresh narrows the authorization ceiling, even after discovery.
        headless.tools = vec![definition("list_tools"), definition("fs_read")];
        headless.shared_tools = None;
        headless.refresh_tool_exposure();
        assert!(!names(&headless).contains(&"todo_write"));
        assert!(!names(&headless).contains(&"task_outcome"));
        assert!(
            !headless.tool_definitions()[0]
                .description
                .contains("todo_write,task_outcome")
        );
    }
    assert_eq!(
        interactive.tool_definitions(),
        expected,
        "interactive pack unchanged"
    );
    assert_eq!(
        ToolCapabilityProfile::HeadlessCoding.initial_tools(),
        ToolCapabilityProfile::Coding
            .initial_tools()
            .iter()
            .copied()
            .filter(|name| !["todo_write", "task_outcome"].contains(name))
            .collect::<Vec<_>>()
    );
}

#[test]
fn discovery_filter_union_keeps_exact_priority_bounds_and_catalog_order() {
    let original = config();
    let mut config = HarnessConfig::for_session(
        SessionId::new("discovery-union"),
        DeviceId::new("discovery-device"),
        1,
        1,
    );
    config.tools = original
        .tool_exposure
        .as_ref()
        .expect("authorized catalog")
        .current
        .to_vec();
    config.tools.push(definition("monitor_archive"));
    config.enable_tool_discovery(Vec::new());
    for filter in [
        "todo_write,monitor",
        " MONITOR , TODO_WRITE ",
        "todo_write,todo_write,monitor",
        ",monitor,,todo_write,",
        "absent,todo_write,monitor",
    ] {
        let result = config.discovered_tool_result(serde_json::json!({"filter":filter}));
        let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) = result.data
        else {
            panic!("receipt")
        };
        assert_eq!(promoted, ["todo_write", "monitor"], "filter={filter}");
    }
    // An exact term excludes overlapping names, while another term can
    // still use keyword matching in the same union.
    for (filter, expected) in [
        ("monitor", vec!["monitor"]),
        ("monitor_", vec!["monitor_archive"]),
        ("monitor,use web_fetch", vec!["monitor", "web_fetch"]),
    ] {
        let result = config.discovered_tool_result(serde_json::json!({"filter":filter}));
        let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) = result.data
        else {
            panic!("receipt")
        };
        assert_eq!(
            promoted.iter().map(String::as_str).collect::<Vec<_>>(),
            expected,
            "filter={filter}"
        );
    }
    for filter in [",,,", "不存在", "absent,missing", "*", "todo_write monitor"] {
        let result = config.discovered_tool_result(serde_json::json!({"filter":filter}));
        let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) = result.data
        else {
            panic!("receipt")
        };
        assert!(promoted.is_empty());
    }
    let result = config.discovered_tool_result(serde_json::json!({"filter":"use,monitor"}));
    let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) = result.data
    else {
        panic!("receipt")
    };
    assert_eq!(promoted.len(), DISCOVERY_ROW_CAP);
    assert!(result.truncated);
    let result = config.discovered_tool_result(serde_json::json!({"filter":"x".repeat(129)}));
    assert_eq!(result.status, ToolResultStatus::Rejected);
}

#[test]
fn shell_discovery_never_recovers_process_exec_outside_the_installed_catalog() {
    let mut config = HarnessConfig::for_session(
        SessionId::new("android-shell-ceiling"),
        DeviceId::new("fixture"),
        1,
        1,
    );
    config.tools = vec![definition("list_tools"), definition("fs_read")];
    config.enable_tool_discovery_with_profile(
        ToolCapabilityProfile::Coding,
        vec!["process_exec".into()],
    );
    assert!(!names(&config).contains(&"process_exec"));
    let result = config.discovered_tool_result(serde_json::json!({"filter":"process_exec"}));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result.preview).expect("JSON")["tools"],
        serde_json::json!([])
    );
    // Installing an authorized Android ProcessExec exposes it under Coding.
    config.restore_owned_tool_exposure();
    config.tools.push(definition("process_exec"));
    config.shared_tools = None;
    config.enable_tool_discovery_with_profile(ToolCapabilityProfile::Coding, Vec::new());
    assert!(names(&config).contains(&"process_exec"));
}
