#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::*;

const EXCLUDED: &[&str] = &[
    "test_run",
    "tool_script",
    "task_output",
    "task_kill",
    "workflow_author",
    "computer",
    "peer_list",
    "peer_send",
    "ssh_list",
    "ssh_shell",
];

#[tokio::test]
async fn android_standalone_inventory_golden_and_route_ceiling() {
    use haider_core::{MemoryStore, StoreHandle};
    let store = MemoryStore::new();
    let session = SessionId::new("android-inventory");
    let inactive = tool_inventory_snapshot(&store, &session).await.unwrap();
    let event = super::mobile_runtime_tests::memory_envelope(
        &session,
        "activation",
        "/mobile-use synthetic",
        None,
    );
    store.append(&mut [event]).await.unwrap();
    let active = tool_inventory_snapshot(&store, &session).await.unwrap();
    let factory: Arc<dyn TurnToolFactory> = Arc::new(AndroidToolFactory);
    let child = default_child_grant();
    let restricted = authorized_tool_definitions(&factory, Some(&child), false);
    let fixture = serde_json::json!({
        "scenario":"root inventory from durable journal, mobile activation, restricted child provider definitions",
        "root_active": active,
        "root_inactive": inactive,
        "restricted_child_definitions": restricted,
    });
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/fixtures/android_standalone_tool_inventory.json");
    if std::env::var_os("HAIDER_GENERATE_ANDROID_FIXTURE").is_some() {
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap()),
        )
        .unwrap();
    }
    let expected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(fixture, expected);
    for name in EXCLUDED {
        assert!(registered_tool_route(name).is_none(), "{name}");
        assert!(registered_tool_by_name(name).is_none(), "{name}");
        assert!(!child.tools.iter().any(|tool| tool == name), "{name}");
    }
    for name in [
        "process_exec",
        "exec",
        "write",
        "edit",
        "fs_path",
        "mobile",
        "monitor",
        "loom_register",
        "session_transcript",
    ] {
        assert!(registered_tool_route(name).is_some(), "retained {name}");
    }
}

#[test]
fn android_session_transcript_catalog_preserves_read_only_and_child_grants() {
    let entry = registered_tool_by_name("session_transcript").expect("retained transcript");
    assert_eq!(entry.route, RegisteredToolRoute::SessionTranscript);
    assert_eq!(entry.default, ToolPermissionDefault::Allow);
    assert!(entry.manifest.effects.is_empty());
    let factory: Arc<dyn TurnToolFactory> = Arc::new(AndroidToolFactory);
    let mut child = default_child_grant();
    assert!(child.tools.iter().any(|name| name == "session_transcript"));
    for mobile_active in [false, true] {
        let definitions = authorized_tool_definitions(&factory, Some(&child), mobile_active);
        assert!(
            definitions
                .iter()
                .any(|tool| tool.name == "session_transcript")
        );
    }
    child.tools.retain(|name| name != "session_transcript");
    assert!(
        !authorized_tool_definitions(&factory, Some(&child), false)
            .iter()
            .any(|tool| tool.name == "session_transcript")
    );
}

#[tokio::test]
async fn android_session_transcript_dispatch_obeys_restricted_child_grant() {
    let mut child = default_child_grant();
    child.tools.retain(|name| name != "session_transcript");
    let fixture = super::mobile_runtime_tests::mobile_dispatcher_fixture_with_grant(
        "android-transcript-child",
        "read a transcript",
        Arc::new(haider_tools::UnavailableMobileBackend),
        Some(child),
    )
    .await;
    assert!(
        fixture
            .dispatcher
            .platform_tool_supported("session_transcript")
    );
    let result = fixture
        .dispatcher
        .execute(
            &fixture.run_id,
            &ItemId::new("transcript-child-denied"),
            "transcript-child-denied",
            "session_transcript",
            serde_json::json!({"session_id":fixture.session_id.as_str()}),
            &CancelToken::new(),
        )
        .await
        .expect("typed denial");
    let ToolDispatchResult::Completed(result) = result else {
        panic!("restricted child must complete immediately");
    };
    assert_eq!(result.status, ToolResultStatus::Rejected);
    assert!(result.effects.is_empty());
    assert!(!result.preview.contains("user: read a transcript"));
    super::mobile_runtime_tests::close_fixture(fixture).await;
}

#[tokio::test]
async fn android_excluded_dispatch_never_journals_an_effect_even_with_auto_allow() {
    let fixture = super::mobile_runtime_tests::mobile_dispatcher_fixture_with_grant(
        "android-denials",
        "use mobile",
        Arc::new(haider_tools::UnavailableMobileBackend),
        None,
    )
    .await;
    for (index, name) in EXCLUDED.iter().enumerate() {
        assert!(!fixture.dispatcher.platform_tool_supported(name));
        fixture
            .dispatcher
            .preflight_tool_call(name)
            .await
            .expect("platform denial precedes workflow preflight");
        let result = fixture
            .dispatcher
            .execute(
                &fixture.run_id,
                &ItemId::new(format!("denied-{index}")),
                &format!("denied-{index}"),
                name,
                serde_json::json!({"command":"touch should-never-exist"}),
                &CancelToken::new(),
            )
            .await
            .expect("typed result");
        let ToolDispatchResult::Completed(result) = result else {
            panic!("excluded dispatch must complete immediately");
        };
        assert!(
            result
                .preview
                .contains(&format!("unsupported tool `{name}`")),
            "{name}: {}",
            result.preview
        );
        assert!(result.effects.is_empty());
    }
    let events = fixture
        .store
        .read(&fixture.session_id, 0, 512)
        .await
        .expect("journal");
    assert!(!events.into_iter().any(|event| {
        event
            .payload
            .decode_event()
            .is_ok_and(|payload| matches!(payload, EventPayload::Effect(_)))
    }));
    super::mobile_runtime_tests::close_fixture(fixture).await;
}

#[tokio::test]
async fn android_recovered_desktop_grants_do_not_reappear_in_inventory() {
    use haider_core::{MemoryStore, StoreHandle};
    use haider_protocol::menu::{AnswerVia, DecisionKind, MenuScope};
    let store = MemoryStore::new();
    let session = SessionId::new("android-recovered-grants");
    for (index, class) in crate::android_policy::HARD_DENIED_EFFECTS
        .iter()
        .chain(std::iter::once(&EffectClass::FsWrite))
        .enumerate()
    {
        let effect = haider_protocol::ids::EffectId::new(format!("recovered-effect-{index}"));
        let menu = MenuId::new(format!("recovered-menu-{index}"));
        let payloads = [
            EventPayload::Effect(EffectPhase::Intent(EffectIntent {
                effect: effect.clone(),
                class: class.clone(),
                summary: "synthetic recovered grant".into(),
                args_digest: format!("synthetic-shape-{index}"),
                workspace_revision: None,
            })),
            EventPayload::Effect(EffectPhase::Authorized {
                effect,
                verdict: AuthorizationVerdict::Ask { menu: menu.clone() },
            }),
            EventPayload::MenuOpened(Menu {
                id: menu.clone(),
                kind: MenuKind::Permission {
                    effect_summary: "synthetic grant".into(),
                    file_review: None,
                },
                title: "Synthetic prior permission".into(),
                body: vec![],
                options: vec![haider_protocol::menu::MenuOption {
                    key: "allow".into(),
                    label: "Allow".into(),
                    detail: None,
                    decision: Some(DecisionKind::AllowAlways),
                }],
                blocking: true,
                scope: MenuScope::Session,
                origin: "synthetic recovery".into(),
                ttl_ms: None,
                timeout_option: None,
            }),
            EventPayload::MenuAnswered(MenuAnswer {
                menu,
                option_index: 0,
                option_key: Some("allow".into()),
                value: None,
                via: AnswerVia::Rpc,
            }),
        ];
        let mut envelopes: Vec<_> = payloads
            .into_iter()
            .enumerate()
            .map(|(offset, payload)| {
                let mut envelope = super::mobile_runtime_tests::memory_envelope(
                    &session,
                    &format!("recovered-{index}-{offset}"),
                    "unused",
                    None,
                );
                envelope.payload =
                    haider_protocol::envelope::RawPayload::from_event(payload).unwrap();
                envelope
            })
            .collect();
        store.append(&mut envelopes).await.unwrap();
    }
    let recovered = durable_session_tool_state(&store, &session).await.unwrap();
    assert_eq!(
        recovered.grants.len(),
        crate::android_policy::HARD_DENIED_EFFECTS.len() + 1,
        "fixture must actually reconstruct every historical grant"
    );
    let inventory = tool_inventory_snapshot(&store, &session).await.unwrap();
    assert_eq!(inventory.remembered_grants.len(), 1);
    assert_eq!(inventory.remembered_grants[0].class, EffectClass::FsWrite);
    assert!(
        !inventory
            .tools
            .iter()
            .any(|tool| EXCLUDED.contains(&tool.manifest.name.as_str()))
    );
}

#[tokio::test]
async fn android_process_exec_is_ask_default_and_rejects_alternate_modes() {
    let entry = registered_tool_by_name("process_exec").expect("process route");
    assert_eq!(entry.default, ToolPermissionDefault::Ask);
    assert_eq!(entry.manifest.effects, vec![EffectClass::ProcessExec]);
    let fixture = super::mobile_runtime_tests::mobile_dispatcher_fixture_with_policy(
        "android-process-ask",
        "ordinary request",
        Arc::new(haider_tools::UnavailableMobileBackend),
        None,
        false,
    )
    .await;
    for args in [
        serde_json::json!({"command":"touch forbidden", "background":true}),
        serde_json::json!({"command":"touch forbidden", "profile":"remote"}),
    ] {
        let result = fixture
            .dispatcher
            .execute(
                &fixture.run_id,
                &ItemId::new("android-alternate"),
                "android-alternate",
                "process_exec",
                args,
                &CancelToken::new(),
            )
            .await;
        let ToolDispatchResult::Completed(result) = result.expect("typed refusal") else {
            panic!("must not dispatch");
        };
        assert!(
            result.preview.contains("foreground local commands only"),
            "{}",
            result.preview
        );
        assert!(result.effects.is_empty());
    }
    let result = fixture
        .dispatcher
        .execute(
            &fixture.run_id,
            &ItemId::new("android-ask"),
            "android-ask",
            "process_exec",
            serde_json::json!({"command":"printf must-ask"}),
            &CancelToken::new(),
        )
        .await
        .expect("ask result");
    assert!(
        matches!(result, ToolDispatchResult::ApprovalRequired(_)),
        "Ask must be real broker authorization"
    );
    super::mobile_runtime_tests::close_fixture(fixture).await;
}

#[test]
fn autobackground_android_interim_wall_and_explicit_timeout_are_kept_local() {
    assert_eq!(
        crate::tasks::foreground_bounds(false, None).wall_timeout,
        std::time::Duration::from_secs(600)
    );
    assert_eq!(
        crate::tasks::foreground_bounds(false, Some(17)).wall_timeout,
        std::time::Duration::from_millis(17)
    );
    let process = registered_tool_by_name("process_exec").expect("process");
    assert_eq!(
        process.manifest.input_schema["properties"]["timeout_ms"]["minimum"],
        1
    );
    assert!(
        process.manifest.input_schema["properties"]
            .get("background")
            .is_none()
    );
    assert!(registered_tool_by_name("task_output").is_none());
}
