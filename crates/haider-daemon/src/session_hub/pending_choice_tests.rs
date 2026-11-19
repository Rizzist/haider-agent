#![allow(clippy::expect_used)]
//! Interrupt the production RPC after durable admission, then retry through a
//! new store/worker generation. Receipt bytes and ownership are never invented.
use super::*;
use crate::worker::provider_rebind::automatic_switch_rebind_tests::{
    BoundaryMode, ordering_rebind,
};
use crate::worker::provider_rebind::quota_choice_admission_tests::{
    create_choice_session, fallback_pending_choice, park_newer_pending_run,
    recover_pending_choice_budget, start_alias_run,
};
use crate::worker::provider_rebind::quota_wait_choice_tests::{park, resume};

#[derive(Default)]
struct Capture(Mutex<Vec<WireFrame>>);

impl FrameSink for Capture {
    fn try_send(&self, frame: WireFrame) -> Result<(), FrameSendError> {
        self.0.lock().expect("capture").push(frame);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Door {
    OriginalRpc,
    RefreshedRpc,
    Command,
    ProviderCommand,
    ModelMenu,
    ProviderMenu,
}

fn install_catalog(hub: &SessionHub) {
    install_catalog_with_key(hub, "pending-catalog");
}

fn install_catalog_with_key(hub: &SessionHub, key: &str) {
    let profiles = ["fake", "fake-next", "fallback-provider"].into_iter().map(|provider| {
        serde_json::from_value(serde_json::json!({
            "provider":provider, "api_family":"openai_chat_completions",
            "availability":"available", "enabled":true, "trust":"full",
            "inventory":{"state":"static"},
            "catalog_scope":{"key":key},
            "models":["initial-model", "PUBLIC_ALIAS", "next-model", "small-model", "peer-model"],
            "default_model":"next-model",
            "model_details": (["initial-model", "PUBLIC_ALIAS", "next-model", "small-model", "peer-model"].into_iter().map(|model|serde_json::json!({
                "name":model,"max_output_tokens":if model=="small-model" {2000} else {30000},
                "max_output_tokens_source":"declared","context_window":1048576
            })).collect::<Vec<_>>())
        })).expect("catalog")
    }).collect();
    if let Some(accounts) = hub.inner.accounts.lock().expect("accounts lock").as_mut() {
        accounts.management =
            crate::accounts::ManagementSnapshot::with_declared_catalogs(2, Vec::new(), profiles);
        return;
    }
    hub.install_accounts(crate::accounts::AccountsFacade {
        login: None,
        oauth: None,
        snapshot: Arc::new(Mutex::new(Vec::new())),
        management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
            1,
            Vec::new(),
            profiles,
        ),
        vault_supported: false,
        discovery_disabled: true,
        device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
        sources: Arc::new(Mutex::new(Vec::new())),
        vault: None,
    })
    .expect("accounts");
    hub.install_creatable_providers(
        ["fake", "fake-next", "fallback-provider"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
    .expect("providers");
}

async fn connect(hub: &SessionHub, sid: &SessionId) -> (Arc<HubConnection>, Arc<Capture>) {
    connect_with_kind(hub, sid, haider_rpc::ClientKind::Cli).await
}

async fn connect_with_kind(
    hub: &SessionHub,
    sid: &SessionId,
    kind: haider_rpc::ClientKind,
) -> (Arc<HubConnection>, Arc<Capture>) {
    let capture = Arc::new(Capture::default());
    let connection = Arc::new(
        hub.open_connection_with_client_kind(
            [
                haider_rpc::Capability::View,
                haider_rpc::Capability::Control,
            ]
            .into_iter()
            .collect(),
            capture.clone(),
            kind,
            crate::accounts::ConnectionTransport::LocalSameUid,
        )
        .expect("connection"),
    );
    connection
        .request(
            RequestId::new("attach"),
            RequestBody::SessionAttach {
                session_id: sid.clone(),
                after_seq: 0,
                mode: haider_rpc::AttachMode::Control,
                sealed_replay: false,
            },
        )
        .await
        .expect("attach");
    (connection, capture)
}

async fn execute(
    connection: &HubConnection,
    capture: &Capture,
    sid: &SessionId,
    door: Door,
    body: serde_json::Value,
    opening_generation: u64,
) -> ResponseBody {
    if matches!(door, Door::ModelMenu | Door::ProviderMenu) {
        // This is the deterministic continuation used after MenuAnswered,
        // including its real operation command ID and receipt lookup.
        let continuation = if matches!(door, Door::ModelMenu) {
            ParkedCommandContinuation::Model("next-model".into())
        } else {
            ParkedCommandContinuation::Provider("fake-next".into())
        };
        return connection
            .execute_parked_command(
                sid.clone(),
                &MenuId::new("pending-menu"),
                continuation,
                opening_generation,
                false,
            )
            .await
            .expect("menu continuation")
            .0;
    }
    let request = if matches!(door, Door::Command) {
        serde_json::json!({"method":"command.invoke", "command_id":"pending-choice", "session_id":sid, "command":"/model next-model"})
    } else if matches!(door, Door::ProviderCommand) {
        serde_json::json!({"method":"command.invoke", "command_id":"pending-choice", "session_id":sid, "command":"/provider fake-next"})
    } else {
        body
    };
    let request: RequestBody = serde_json::from_value(request).expect("real client request");
    connection
        .request(RequestId::new("select"), request)
        .await
        .expect("RPC request");
    capture
        .0
        .lock()
        .expect("capture")
        .iter()
        .rev()
        .find_map(|frame| match frame {
            WireFrame::Response { request_id, body } if request_id.as_str() == "select" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("RPC response")
}

fn receipt(root: &std::path::Path, door: Door) -> (String, String, Option<String>) {
    let id = if matches!(door, Door::ModelMenu | Door::ProviderMenu) {
        "command-menu-pending-menu-execute"
    } else {
        "pending-choice"
    };
    rusqlite::Connection::open(root.join("store.sqlite"))
        .expect("profile database")
        .query_row(
            "SELECT request_json, state, recovery_json FROM command_receipts WHERE command_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("durable receipt")
}

fn selected(body: &ResponseBody) -> bool {
    matches!(body, ResponseBody::SessionSelectModel { .. })
        || matches!(body, ResponseBody::CommandInvoke { outcome: haider_rpc::CommandInvokeOutcomeWire::Receipt { receipt } } if matches!(receipt.as_ref(), ResponseBody::SessionSelectModel { .. }))
}

async fn restart_matrix(
    doors: &[Door],
    variants: &[&str],
    restart: bool,
    default_change: Option<&str>,
) -> usize {
    let mut rows = 0;
    for &door in doors {
        for &variant in variants {
            for timing in [
                "ordinary",
                "same-wait",
                "later-wait",
                "wait-ends",
                "fallback",
                "new-switch",
                "newer-run",
            ] {
                for mode in [
                    BoundaryMode::Native,
                    BoundaryMode::Headless,
                    BoundaryMode::Legacy,
                ] {
                    let root = tempfile::tempdir().expect("profile");
                    let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
                    install_catalog(&hub);
                    if default_change == Some("first-model") {
                        update_provider_default(&hub, "first-original");
                    }
                    let sid = SessionId::new("pending-choice");
                    let run = RunId::new("rebind-test-run");
                    create_choice_session(&hub, &sid, root.path()).await;
                    let generation = store.worker_generation();
                    start_alias_run(&hub, &sid, generation, mode).await;
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    if matches!(
                        timing,
                        "same-wait" | "later-wait" | "wait-ends" | "new-switch" | "newer-run"
                    ) {
                        park(&lease, "initial-model", "weekly", 1).await;
                    }
                    let owner = hub
                        .capture_quota_wait_choice(&sid)
                        .await
                        .expect("original ownership");
                    let (provider, model, budget, catalog) = match variant {
                        "provider" => (Some("fake-next"), "next-model", Some(24000), None),
                        "model" => (None, "next-model", None, None),
                        "budget" => (None, "initial-model", Some(24000), None),
                        "small" => (Some("fake-next"), "small-model", Some(2000), None),
                        "catalog" => (
                            Some("fake-next"),
                            "next-model",
                            Some(24000),
                            Some("pending-catalog"),
                        ),
                        _ => panic!("unknown variant"),
                    };
                    let mut body = serde_json::json!({"method":"session.select_model", "command_id":"pending-choice", "session_id":sid, "worker_generation":generation, "provider":provider, "model":model, "max_tokens":budget, "expected_catalog_key":catalog, "confirm_new_epoch":true});
                    // Android negotiates `gui`; the TUI and headless clients
                    // retain these same JSON coordinates on reconnect.
                    let kind = match mode {
                        BoundaryMode::Native => haider_rpc::ClientKind::Tui,
                        BoundaryMode::Headless => haider_rpc::ClientKind::Headless,
                        BoundaryMode::Legacy => haider_rpc::ClientKind::Gui,
                    };
                    let (connection, capture) = connect_with_kind(&hub, &sid, kind).await;
                    let pause = Arc::new(ModelSelectionBudgetPause {
                        reached: tokio::sync::Notify::new(),
                        release: tokio::sync::Notify::new(),
                    });
                    hub.inner
                        .model_selection_budget_pauses
                        .lock()
                        .await
                        .insert(sid.clone(), pause.clone());
                    let attempt = {
                        let connection = connection.clone();
                        let capture = capture.clone();
                        let sid = sid.clone();
                        let body = body.clone();
                        tokio::spawn(async move {
                            execute(&connection, &capture, &sid, door, body, generation).await
                        })
                    };
                    tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                        .await
                        .expect("production RPC reached pending admission");
                    let before = receipt(root.path(), door);
                    assert_eq!(before.1, "pending");
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&before.0).expect("request")["worker_generation"],
                        generation
                    );
                    assert_eq!(
                        before.2.as_deref(),
                        Some(serde_json::to_string(&owner).expect("owner").as_str())
                    );
                    attempt.abort();
                    assert!(attempt.await.expect_err("interrupted RPC").is_cancelled());
                    if matches!(timing, "later-wait" | "wait-ends") {
                        resume(&lease).await;
                    }
                    if matches!(timing, "ordinary" | "later-wait" | "fallback") {
                        if timing == "fallback" {
                            fallback_pending_choice(&lease, &run).await;
                        }
                        park(&lease, "initial-model", "weekly", 2).await;
                    }
                    if timing == "new-switch" {
                        ordering_rebind(&hub, &sid, generation, 1, "fallback-provider", "reset")
                            .await;
                    }
                    let active_run = if timing == "newer-run" {
                        park_newer_pending_run(&hub, &sid, generation).await
                    } else {
                        run.clone()
                    };
                    let admitted_active_budget = hub
                        .run_output_pair(&sid, &active_run)
                        .await
                        .expect("active pair")
                        .expect("active witness")
                        .max_tokens;
                    drop(lease);
                    drop(connection);
                    drop(capture);
                    hub.inner.model_selection_budget_pauses.lock().await.clear();
                    let (store, hub) = if restart {
                        hub.shutdown().await.expect("shutdown");
                        store.close().await.expect("close");
                        let pair = open_retention_test_hub(root.path()).await.expect("restart");
                        install_catalog(&pair.1);
                        assert!(
                            pair.0.worker_generation() > generation,
                            "real generation advance"
                        );
                        pair
                    } else {
                        (store, hub)
                    };
                    assert_eq!(
                        receipt(root.path(), door),
                        before,
                        "pending receipt is retained"
                    );
                    if let Some(change) = default_change {
                        update_provider_default(&hub, change);
                    }
                    let (connection, capture) = connect_with_kind(&hub, &sid, kind).await;
                    if matches!(door, Door::RefreshedRpc) {
                        body["worker_generation"] = store.worker_generation().into();
                    }
                    let response =
                        execute(&connection, &capture, &sid, door, body.clone(), generation).await;
                    assert!(
                        selected(&response),
                        "{door:?}/{variant}/{timing}/{mode:?}: {response:?}"
                    );
                    let after = receipt(root.path(), door);
                    assert_eq!(
                        after.0, before.0,
                        "request bytes retain downgrade compatibility"
                    );
                    assert_eq!(after.1, "committed");
                    assert_eq!(after.2, before.2, "retry must not recapture ownership");
                    let events = store.read(&sid, 0, 1000).await.expect("journal");
                    let fact = events
                        .iter()
                        .rev()
                        .find(|e| {
                            e.payload.get("type").and_then(serde_json::Value::as_str)
                                == Some("model_selected")
                                && e.payload
                                    .get("route_only")
                                    .and_then(serde_json::Value::as_bool)
                                    != Some(true)
                        })
                        .expect("selection fact");
                    assert_eq!(
                        fact.payload.get("quota_wait"),
                        Some(&serde_json::json!(owner)),
                        "original admission survives RPC retry"
                    );
                    let mut active = hub
                        .session_metadata(&sid)
                        .await
                        .expect("metadata")
                        .expect("typed");
                    let next_budget = if matches!(door, Door::OriginalRpc | Door::RefreshedRpc) {
                        budget.unwrap_or(30000)
                    } else {
                        30000
                    };
                    assert_eq!(
                        active.max_tokens, next_budget,
                        "{door:?}/{variant}/{timing}/{mode:?}: next-turn budget"
                    );
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    recover_pending_choice_budget(&lease, &active_run, &mut active).await;
                    let active_budget = if timing == "same-wait" && variant == "small" {
                        admitted_active_budget.min(2000)
                    } else {
                        admitted_active_budget
                    };
                    assert_eq!(
                        active.max_tokens, admitted_active_budget,
                        "recovery retains the original run ceiling, never a saved model clamp"
                    );
                    let dispatch_budget = if timing == "same-wait" {
                        hub.quota_dispatch_budget(
                            &active,
                            active.account_alias.as_deref(),
                            admitted_active_budget,
                            0,
                        )
                        .await
                        .expect("current pending-choice dispatch facts")
                    } else {
                        // These rows retain the ordinary active run; its
                        // next-turn catalog does not own a quota dispatch.
                        active.max_tokens
                    };
                    assert_eq!(
                        dispatch_budget, active_budget,
                        "{door:?}/{variant}/{timing}/{mode:?}: only the current wait's model ceiling may clamp this run"
                    );
                    drop(lease);
                    let expected = if timing == "same-wait" {
                        if matches!(door, Door::ProviderMenu | Door::ProviderCommand) {
                            ("fake-next", "next-model")
                        } else if matches!(door, Door::Command | Door::ModelMenu) {
                            ("fake", "next-model")
                        } else {
                            (provider.unwrap_or("fake"), model)
                        }
                    } else if matches!(timing, "fallback" | "new-switch") {
                        ("fallback-provider", "initial-model")
                    } else {
                        ("fake", "initial-model")
                    };
                    assert_eq!(
                        (active.provider.as_str(), active.model_coordinate()),
                        expected,
                        "{door:?}/{variant}/{timing}/{mode:?}: current wait ownership"
                    );
                    let replay = execute(&connection, &capture, &sid, door, body, generation).await;
                    assert_eq!(
                        serde_json::to_value(replay).expect("replay"),
                        serde_json::to_value(response).expect("response"),
                        "completed receipt replays exactly"
                    );
                    rows += 1;
                    drop(connection);
                    drop(capture);
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                }
            }
        }
    }
    rows
}

#[tokio::test]
async fn pending_choice_rpc_restart_preserves_original_ownership_and_semantic_identity() {
    let rows = restart_matrix(
        &[Door::OriginalRpc, Door::RefreshedRpc],
        &["provider", "model", "budget", "small", "catalog"],
        true,
        None,
    )
    .await;
    assert_eq!(rows, 210);
    println!("PENDING-RPC rows={rows}");
}

#[tokio::test]
async fn pending_choice_command_and_menu_restart_complete_the_same_operation() {
    let rows = restart_matrix(
        &[Door::Command, Door::ModelMenu, Door::ProviderMenu],
        &["model"],
        true,
        None,
    )
    .await;
    assert_eq!(rows, 63);
    println!("PENDING-COMMAND-MENU rows={rows}");
}

async fn interrupt_rpc(hub: &SessionHub, sid: &SessionId, body: serde_json::Value) {
    let (connection, capture) = connect(hub, sid).await;
    let pause = Arc::new(ModelSelectionBudgetPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    hub.inner
        .model_selection_budget_pauses
        .lock()
        .await
        .insert(sid.clone(), pause.clone());
    let sid = sid.clone();
    let generation = hub.worker_generation();
    let attempt = tokio::spawn(async move {
        execute(
            &connection,
            &capture,
            &sid,
            Door::OriginalRpc,
            body,
            generation,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
        .await
        .expect("pending RPC");
    attempt.abort();
    assert!(attempt.await.expect_err("interrupted RPC").is_cancelled());
}

#[tokio::test]
async fn pending_choice_retries_refuse_changed_coordinates_and_stale_fresh_commands() {
    let root = tempfile::tempdir().expect("profile");
    let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
    install_catalog(&hub);
    let sid = SessionId::new("pending-controls");
    create_choice_session(&hub, &sid, root.path()).await;
    let generation = store.worker_generation();
    let body = serde_json::json!({"method":"session.select_model", "command_id":"pending-choice", "session_id":sid, "worker_generation":generation, "provider":"fake-next", "model":"next-model", "max_tokens":24000, "expected_catalog_key":"pending-catalog", "confirm_new_epoch":true});
    interrupt_rpc(&hub, &sid, body.clone()).await;
    let before = receipt(root.path(), Door::OriginalRpc);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    let (store, hub) = open_retention_test_hub(root.path()).await.expect("restart");
    install_catalog(&hub);
    let current = store.worker_generation();
    assert!(current > generation);
    let (connection, capture) = connect(&hub, &sid).await;
    for (field, value) in [
        ("provider", serde_json::json!("fake")),
        ("model", serde_json::json!("small-model")),
        ("max_tokens", serde_json::json!(2000)),
        (
            "expected_catalog_key",
            serde_json::json!("different-catalog"),
        ),
        ("confirm_new_epoch", serde_json::json!(false)),
    ] {
        for worker_generation in [generation, current] {
            let mut changed = body.clone();
            changed[field] = value.clone();
            changed["worker_generation"] = worker_generation.into();
            let response = execute(
                &connection,
                &capture,
                &sid,
                Door::OriginalRpc,
                changed,
                generation,
            )
            .await;
            assert!(
                matches!(response, ResponseBody::Error { ref code, .. } if code == ERROR_CODE_INVALID_ARGUMENT),
                "changed {field}: {response:?}"
            );
            assert_eq!(
                receipt(root.path(), Door::OriginalRpc),
                before,
                "refusal leaves pending admission intact"
            );
        }
    }
    let mut fresh = body.clone();
    fresh["command_id"] = "fresh-choice".into();
    let response = execute(
        &connection,
        &capture,
        &sid,
        Door::OriginalRpc,
        fresh.clone(),
        generation,
    )
    .await;
    assert!(
        matches!(response, ResponseBody::Error { ref code, .. } if code == ERROR_CODE_STALE_GENERATION),
        "fresh stale request: {response:?}"
    );
    fresh["worker_generation"] = current.into();
    assert!(selected(
        &execute(
            &connection,
            &capture,
            &sid,
            Door::OriginalRpc,
            fresh,
            generation
        )
        .await
    ));
    let response = execute(
        &connection,
        &capture,
        &sid,
        Door::OriginalRpc,
        body.clone(),
        generation,
    )
    .await;
    assert!(selected(&response), "pending original body: {response:?}");
    let mut refreshed = body;
    refreshed["worker_generation"] = current.into();
    let replay = execute(
        &connection,
        &capture,
        &sid,
        Door::OriginalRpc,
        refreshed,
        generation,
    )
    .await;
    assert_eq!(
        serde_json::to_value(replay).expect("replay"),
        serde_json::to_value(response).expect("receipt")
    );
    drop(connection);
    drop(capture);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    println!("PENDING-CONTROLS changed=10 stale-fresh=1 fresh=1 completed-replay=1");
}

#[tokio::test]
async fn pending_choice_restart_revalidates_the_catalog_without_losing_admission() {
    let root = tempfile::tempdir().expect("profile");
    let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
    install_catalog(&hub);
    let sid = SessionId::new("pending-catalog");
    create_choice_session(&hub, &sid, root.path()).await;
    let generation = store.worker_generation();
    let body = serde_json::json!({"method":"session.select_model", "command_id":"pending-choice", "session_id":sid, "worker_generation":generation, "provider":"fake-next", "model":"next-model", "max_tokens":24000, "expected_catalog_key":"pending-catalog", "confirm_new_epoch":true});
    interrupt_rpc(&hub, &sid, body.clone()).await;
    let before = receipt(root.path(), Door::OriginalRpc);
    hub.shutdown().await.expect("shutdown");
    store.close().await.expect("close");
    for catalog in ["replacement-catalog", "pending-catalog"] {
        let (store, hub) = open_retention_test_hub(root.path()).await.expect("restart");
        install_catalog_with_key(&hub, catalog);
        assert!(store.worker_generation() > generation);
        let (connection, capture) = connect(&hub, &sid).await;
        let response = execute(
            &connection,
            &capture,
            &sid,
            Door::OriginalRpc,
            body.clone(),
            generation,
        )
        .await;
        if catalog == "replacement-catalog" {
            assert!(
                matches!(response, ResponseBody::Error { ref code, .. } if code == ERROR_CODE_REVISION_CONFLICT),
                "retired catalog: {response:?}"
            );
            assert_eq!(receipt(root.path(), Door::OriginalRpc), before);
        } else {
            assert!(
                selected(&response),
                "valid catalog after another restart: {response:?}"
            );
        }
        drop(connection);
        drop(capture);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn astra_pending_provider_continuation_keeps_original_request_after_default_update() {
    let mut failures = Vec::new();
    for restart in [false, true] {
        for menu in [false, true] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
            install_catalog(&hub);
            let sid = SessionId::new("astra-pending-provider");
            create_choice_session(&hub, &sid, root.path()).await;
            let generation = store.worker_generation();
            let (connection, capture) = connect(&hub, &sid).await;
            let pause = Arc::new(ModelSelectionBudgetPause {
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            hub.inner
                .model_selection_budget_pauses
                .lock()
                .await
                .insert(sid.clone(), pause.clone());
            let sid1 = sid.clone();
            let attempt = tokio::spawn(async move {
                if menu {
                    execute(
                        &connection,
                        &capture,
                        &sid1,
                        Door::ProviderMenu,
                        serde_json::Value::Null,
                        generation,
                    )
                    .await
                } else {
                    execute(&connection, &capture, &sid1, Door::OriginalRpc,
                        serde_json::json!({"method":"command.invoke", "command_id":"pending-choice", "session_id":sid1, "command":"/provider fake-next"}), generation).await
                }
            });
            tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                .await
                .expect("pending admission");
            attempt.abort();
            assert!(
                attempt
                    .await
                    .expect_err("cancel pending selection")
                    .is_cancelled()
            );
            let before = receipt(
                root.path(),
                if menu {
                    Door::ProviderMenu
                } else {
                    Door::OriginalRpc
                },
            );
            assert_eq!(before.1, "pending");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&before.0).expect("request")["model"],
                "next-model"
            );
            hub.inner.model_selection_budget_pauses.lock().await.clear();
            let (store, hub) = if restart {
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                let pair = open_retention_test_hub(root.path()).await.expect("restart");
                assert!(pair.0.worker_generation() > generation);
                install_catalog(&pair.1);
                pair
            } else {
                (store, hub)
            };
            let accounts = hub.accounts().expect("accounts").expect("facade");
            let view = accounts.management.read().expect("view");
            let mut providers = view.providers;
            providers
                .iter_mut()
                .find(|p| p.provider == "fake-next")
                .expect("provider")
                .default_model = Some("small-model".into());
            hub.inner
                .accounts
                .lock()
                .expect("accounts lock")
                .as_mut()
                .expect("facade")
                .management = crate::accounts::ManagementSnapshot::with_declared_catalogs(
                2,
                Vec::new(),
                providers,
            );
            let (connection, capture) = connect(&hub, &sid).await;
            let response = if menu {
                execute(
                    &connection,
                    &capture,
                    &sid,
                    Door::ProviderMenu,
                    serde_json::Value::Null,
                    generation,
                )
                .await
            } else {
                execute(&connection, &capture, &sid, Door::OriginalRpc,
                    serde_json::json!({"method":"command.invoke", "command_id":"pending-choice", "session_id":sid, "command":"/provider fake-next"}), generation).await
            };
            println!("ASTRA provider continuation restart={restart} menu={menu}: {response:?}");
            if !selected(&response) {
                failures.push(format!("restart={restart} menu={menu}: {response:?}"));
            }
            // A direct retry of the unchanged admitted coordinates is a control:
            // the model remains valid; only the continuation derived new bytes.
            let mut saved: serde_json::Value =
                serde_json::from_str(&before.0).expect("saved original request");
            saved["method"] = "session.select_model".into();
            saved["command_id"] = if menu {
                "command-menu-pending-menu-execute"
            } else {
                "pending-choice"
            }
            .into();
            let control = execute(
                &connection,
                &capture,
                &sid,
                Door::OriginalRpc,
                saved,
                generation,
            )
            .await;
            println!("ASTRA original request control restart={restart} menu={menu}: {control:?}");
            assert!(selected(&control), "unchanged original request is valid");
            assert_eq!(
                hub.session_metadata(&sid)
                    .await
                    .expect("metadata")
                    .expect("typed")
                    .model,
                "next-model"
            );
            let after = receipt(
                root.path(),
                if menu {
                    Door::ProviderMenu
                } else {
                    Door::OriginalRpc
                },
            );
            assert_eq!(after.0, before.0);
            assert_eq!(after.2, before.2);
            drop(connection);
            drop(capture);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
        }
    }
    assert!(
        failures.is_empty(),
        "pending provider continuations refused: {failures:?}"
    );
}

fn update_provider_default(hub: &SessionHub, change: &str) {
    let accounts = hub.accounts().expect("accounts").expect("facade");
    let view = accounts.management.read().expect("view");
    let mut providers = view.providers;
    for provider in providers
        .iter_mut()
        .filter(|p| matches!(p.provider.as_str(), "fake" | "fake-next"))
    {
        match change {
            "changed" => provider.default_model = Some("small-model".into()),
            "removed" | "first-model" => {
                provider.default_model = None;
                provider.models.retain(|m| m != "small-model");
                provider.models.insert(0, "small-model".into());
            }
            "first-original" => {
                provider.default_model = None;
                provider.models.retain(|m| m != "next-model");
                provider.models.insert(0, "next-model".into());
            }
            _ => panic!("unknown provider default change"),
        }
    }
    hub.inner
        .accounts
        .lock()
        .expect("accounts lock")
        .as_mut()
        .expect("facade")
        .management =
        crate::accounts::ManagementSnapshot::with_declared_catalogs(2, Vec::new(), providers);
}

#[tokio::test]
async fn pending_provider_default_command_and_menu_keep_original_choice_and_ownership() {
    let mut rows = 0;
    let mut explicit_model_controls = 0;
    for restart in [false, true] {
        for change in ["changed", "removed", "first-model"] {
            explicit_model_controls += restart_matrix(
                &[Door::Command, Door::ModelMenu],
                &["model"],
                restart,
                Some(change),
            )
            .await;
            rows += restart_matrix(
                &[Door::ProviderCommand, Door::ProviderMenu],
                &["model"],
                restart,
                Some(change),
            )
            .await;
        }
    }
    assert_eq!(rows, 252);
    assert_eq!(explicit_model_controls, 252);
    println!("PROVIDER-DEFAULT rows={rows} explicit-model-controls={explicit_model_controls}");
}

#[tokio::test]
async fn pending_provider_default_retired_catalog_refuses_without_losing_admission() {
    let mut rows = 0;
    for door in [Door::ProviderCommand, Door::ProviderMenu] {
        for restart in [false, true] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
            install_catalog(&hub);
            let sid = SessionId::new("provider-retired-catalog");
            create_choice_session(&hub, &sid, root.path()).await;
            let generation = store.worker_generation();
            let (connection, capture) = connect(&hub, &sid).await;
            let pause = Arc::new(ModelSelectionBudgetPause {
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            hub.inner
                .model_selection_budget_pauses
                .lock()
                .await
                .insert(sid.clone(), pause.clone());
            let attempt = {
                let connection = connection.clone();
                let capture = capture.clone();
                let sid = sid.clone();
                tokio::spawn(async move {
                    execute(
                        &connection,
                        &capture,
                        &sid,
                        door,
                        serde_json::Value::Null,
                        generation,
                    )
                    .await
                })
            };
            tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                .await
                .expect("pending admission");
            attempt.abort();
            assert!(
                attempt
                    .await
                    .expect_err("cancelled selection")
                    .is_cancelled()
            );
            let before = receipt(root.path(), door);
            assert_eq!(before.1, "pending");
            drop(connection);
            drop(capture);
            hub.inner.model_selection_budget_pauses.lock().await.clear();
            let (store, hub) = if restart {
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                let pair = open_retention_test_hub(root.path()).await.expect("restart");
                assert!(pair.0.worker_generation() > generation);
                pair
            } else {
                (store, hub)
            };
            install_catalog_with_key(&hub, "replacement-catalog");
            update_provider_default(&hub, "changed");
            let (connection, capture) = connect(&hub, &sid).await;
            let response = execute(
                &connection,
                &capture,
                &sid,
                door,
                serde_json::Value::Null,
                generation,
            )
            .await;
            assert!(
                matches!(response, ResponseBody::Error { ref code, .. } if code == ERROR_CODE_REVISION_CONFLICT),
                "retired catalog: {response:?}"
            );
            assert_eq!(
                receipt(root.path(), door),
                before,
                "refusal retains admission"
            );
            install_catalog(&hub);
            update_provider_default(&hub, "changed");
            assert!(selected(
                &execute(
                    &connection,
                    &capture,
                    &sid,
                    door,
                    serde_json::Value::Null,
                    generation
                )
                .await
            ));
            let after = receipt(root.path(), door);
            assert_eq!(after.0, before.0);
            assert_eq!(after.2, before.2);
            assert_eq!(after.1, "committed");
            rows += 1;
            drop(connection);
            drop(capture);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
        }
    }
    assert_eq!(rows, 4);
    println!("PROVIDER-DEFAULT retired-catalog={rows}");
}

#[tokio::test]
async fn pending_provider_default_reuses_budget_catalog_confirmation_and_refuses_changed_choices() {
    let mut rows = 0;
    for restart in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
        install_catalog(&hub);
        let sid = SessionId::new("provider-canonical-coordinates");
        create_choice_session(&hub, &sid, root.path()).await;
        let generation = store.worker_generation();
        let body = serde_json::json!({"method":"session.select_model", "command_id":"pending-choice", "session_id":sid, "worker_generation":generation, "provider":"fake-next", "model":"next-model", "max_tokens":24000, "expected_catalog_key":"pending-catalog", "confirm_new_epoch":true});
        interrupt_rpc(&hub, &sid, body.clone()).await;
        let before = receipt(root.path(), Door::OriginalRpc);
        hub.inner.model_selection_budget_pauses.lock().await.clear();
        let (store, hub) = if restart {
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
            let pair = open_retention_test_hub(root.path()).await.expect("restart");
            assert!(pair.0.worker_generation() > generation);
            install_catalog(&pair.1);
            pair
        } else {
            (store, hub)
        };
        update_provider_default(&hub, "changed");
        let (connection, capture) = connect(&hub, &sid).await;
        for committed in [false, true] {
            if committed {
                update_provider_default(&hub, "removed");
            }
            // Both models support the unchanged requested budget. A refusal
            // must come from request identity rather than budget validation.
            for worker_generation in [generation, store.worker_generation()] {
                let mut changed_model = body.clone();
                changed_model["model"] = "peer-model".into();
                changed_model["worker_generation"] = worker_generation.into();
                let response = execute(
                    &connection,
                    &capture,
                    &sid,
                    Door::OriginalRpc,
                    changed_model,
                    generation,
                )
                .await;
                assert!(
                    matches!(response, ResponseBody::Error { ref code, ref message, .. }
                        if code == ERROR_CODE_INVALID_ARGUMENT
                            && message.contains("different method or semantic request body")),
                    "changed valid model committed={committed}: {response:?}"
                );
                let after = receipt(root.path(), Door::OriginalRpc);
                assert_eq!(after.0, before.0);
                assert_eq!(after.2, before.2);
                assert_eq!(after.1, if committed { "committed" } else { "pending" });
            }
            for (continuation, confirm) in [
                (ParkedCommandContinuation::Provider("fake".into()), true),
                (
                    ParkedCommandContinuation::Provider("fake-next".into()),
                    false,
                ),
                (ParkedCommandContinuation::Model("small-model".into()), true),
            ] {
                let response = connection
                    .execute_command_continuation(
                        RequestId::new("changed"),
                        CommandId::new("pending-choice"),
                        sid.clone(),
                        continuation,
                        generation,
                        confirm,
                    )
                    .await
                    .expect("continuation");
                assert!(
                    matches!(response,ResponseBody::Error {ref code,..} if code == ERROR_CODE_INVALID_ARGUMENT),
                    "changed continuation committed={committed}: {response:?}"
                );
                let after = receipt(root.path(), Door::OriginalRpc);
                assert_eq!(after.0, before.0);
                assert_eq!(after.2, before.2);
                assert_eq!(after.1, if committed { "committed" } else { "pending" });
            }
            let response = connection
                .execute_command_continuation(
                    RequestId::new("retry"),
                    CommandId::new("pending-choice"),
                    sid.clone(),
                    ParkedCommandContinuation::Provider("fake-next".into()),
                    generation,
                    true,
                )
                .await
                .expect("provider continuation");
            assert!(
                matches!(response,ResponseBody::SessionSelectModel {ref model,ref model_catalog_key,ref output_budget,..} if model=="next-model" && model_catalog_key.as_deref()==Some("pending-catalog") && output_budget.as_ref().is_some_and(|budget|budget.max_tokens==24000)),
                "original canonical choice: {response:?}"
            );
            let after = receipt(root.path(), Door::OriginalRpc);
            assert_eq!(after.0, before.0);
            assert_eq!(after.2, before.2);
            assert_eq!(after.1, "committed");
            rows += 1;
        }
        let fresh_model = serde_json::json!({"method":"session.select_model", "command_id":"fresh-peer-choice", "session_id":sid, "worker_generation":store.worker_generation(), "provider":"fake-next", "model":"peer-model", "max_tokens":24000, "expected_catalog_key":"pending-catalog", "confirm_new_epoch":true});
        let response = execute(
            &connection,
            &capture,
            &sid,
            Door::OriginalRpc,
            fresh_model,
            generation,
        )
        .await;
        assert!(
            matches!(response, ResponseBody::SessionSelectModel { ref model, ref output_budget, .. }
                if model == "peer-model"
                    && output_budget.as_ref().is_some_and(|budget| budget.max_tokens == 24000)),
            "fresh valid model: {response:?}"
        );
        drop(connection);
        drop(capture);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
    assert_eq!(rows, 4);
    println!(
        "PROVIDER-DEFAULT canonical=4 changed-continuation=12 changed-valid-model=8 fresh-valid-model=2"
    );
}
