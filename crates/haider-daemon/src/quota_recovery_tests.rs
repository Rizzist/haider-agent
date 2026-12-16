#![allow(clippy::expect_used)]
use super::tests::{
    RecordingRebindFactory, commit_test_rebind, create_rebind_test_session,
    rebound_recovery_headless_spec, select_rotation_test_model, start_legacy_rebind_test_run,
};
use super::*;
use haider_core::ProviderRebindResolver as _;

// Positive recovery fixtures with a catalog coordinate need a matching
// authority; missing current facts must remain a refusal in production.
fn install_quota_coordinate_catalog(
    hub: &SessionHub,
    provider: &str,
    key: Option<&str>,
    models: &[&str],
) {
    let summary = serde_json::from_value(serde_json::json!({
        "provider": provider, "api_family": "openai_chat_completions",
        "availability": "available", "enabled": true, "trust": "full",
        "inventory": {"state": "static"},
        "catalog_scope": key.map(|key| serde_json::json!({"key": key})),
        "models": models,
        "model_details": models.iter().map(|model| serde_json::json!({
            "name": model, "max_output_tokens": 8192,
            "max_output_tokens_source": "declared", "context_window": 1048576
        })).collect::<Vec<_>>()
    }))
    .expect("coordinate catalog");
    hub.install_accounts(crate::accounts::AccountsFacade {
        login: None,
        oauth: None,
        snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
        management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
            1,
            Vec::new(),
            vec![summary],
        ),
        vault_supported: false,
        discovery_disabled: true,
        device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
        sources: Arc::new(std::sync::Mutex::new(Vec::new())),
        vault: None,
    })
    .expect("coordinate accounts");
    hub.install_creatable_providers(std::collections::BTreeSet::from([provider.to_owned()]))
        .expect("coordinate provider");
}

#[tokio::test]
async fn quota_refresh_uses_the_admitted_model_coordinate_and_retains_the_public_alias() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    use super::tests::create_rebind_test_session_with_model;

    for public_model in ["PUBLIC_ALIAS", "claude-sonnet-4"] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        install_quota_coordinate_catalog(
            &hub,
            "fake",
            Some("catalog-owner"),
            &["PUBLIC_ALIAS", "claude-sonnet-4"],
        );
        let session = SessionId::new("quota-model-coordinate");
        let run = RunId::new("rebind-test-run");
        let coordinate = (public_model != "claude-sonnet-4").then_some("claude-sonnet-4");
        create_rebind_test_session_with_model(
            &hub,
            &session,
            public_model,
            coordinate,
            Some("catalog-owner"),
        )
        .await;
        start_ordering_run(
            &hub,
            &session,
            store.worker_generation(),
            BoundaryMode::Native,
        )
        .await;
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("lease");
        let metadata = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        let factory = Arc::new(RecordingRebindFactory {
            alternate: Some("quota-account".into()),
            ..Default::default()
        });
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            factory.clone(),
            metadata,
            WebCapabilityDegrade::default(),
        );
        assert!(
            !resolver
                .parked_selection_changed("claude-sonnet-4", None, "weekly")
                .await
                .expect("compare admitted model"),
            "an unchanged public alias is not a new quota choice: {public_model}"
        );
        assert!(
            resolver
                .refresh("claude-sonnet-4", "{}")
                .await
                .expect("unchanged alias refresh")
                .is_none(),
            "an unchanged public alias must not replace the active adapter: {public_model}"
        );
        assert!(
            !resolver.parked_selection_pending.load(Ordering::Acquire),
            "an unchanged public alias must not queue quota selection: {public_model}"
        );
        assert!(
            resolver
                .parked_selection_changed("claude-opus-4", None, "weekly_opus")
                .await
                .expect("outside limited model family"),
            "the admitted Sonnet coordinate is outside an Opus window: {public_model}"
        );
        assert!(
            resolver.parked_selection_pending.load(Ordering::Acquire),
            "a real model change outside the limit window must queue selection: {public_model}"
        );
        assert!(
            !resolver
                .parked_selection_changed("claude-haiku-4", None, "weekly_sonnet")
                .await
                .expect("inside limited model family"),
            "the admitted Sonnet coordinate retains its own window: {public_model}"
        );
        assert!(
            resolver.parked_selection_pending.load(Ordering::Acquire),
            "a real model change inside the limit window must remain queued: {public_model}"
        );
        resolver
            .parked_selection_pending
            .store(true, Ordering::Release);
        let target = resolver
            .refresh("claude-sonnet-4", "{}")
            .await
            .expect("quota refresh")
            .expect("target");
        assert_eq!(target.model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(target.max_tokens, 4096);
        assert_eq!(
            resolver
                .dispatch_budget("fake", "claude-sonnet-4", target.account.as_ref(), 4096, 0)
                .await
                .expect("coordinate dispatch"),
            4096
        );
        let pair = hub
            .run_output_pair(&session, &run)
            .await
            .expect("pair")
            .expect("active");
        assert_eq!(pair.model, public_model);
        assert_eq!(pair.resolved_model.as_deref(), coordinate);
        assert_eq!(pair.model_coordinate(), "claude-sonnet-4");
        assert_eq!(pair.model_catalog_key.as_deref(), Some("catalog-owner"));
        assert_eq!(pair.max_tokens, 4096);
        let observed = factory
            .calls
            .lock()
            .expect("calls")
            .last()
            .expect("resolution")
            .clone();
        assert_eq!(observed.model, public_model);
        assert_eq!(observed.model_coordinate(), "claude-sonnet-4");
        assert_eq!(
            factory
                .limited_model_calls
                .lock()
                .expect("limit models")
                .last()
                .map(String::as_str),
            Some("claude-sonnet-4")
        );
        println!("QUOTA-COORDINATE public={public_model} request=claude-sonnet-4 active=4096");
        drop(target);
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn quota_adoption_restores_its_catalog_owner_and_model_coordinate_after_restart() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};

    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for owner in [None, Some("quota-owner")] {
            for coordinate in [None, Some("quota-canonical")] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                install_quota_coordinate_catalog(
                    &hub,
                    "fake-next",
                    owner,
                    &["quota-public", "quota-canonical"],
                );
                let session = SessionId::new("quota-catalog-owner");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &session).await;
                start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("lease");
                let mut metadata = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                metadata.model_catalog_key = Some("prior-owner".into());
                metadata.resolved_model = Some("prior-coordinate".into());
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("prior-account"), 0, 4096)
                    .await
                    .expect("initial quota owner");
                let initial = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                assert_eq!(initial.model_catalog_key.as_deref(), Some("prior-owner"));
                assert_eq!(initial.model_coordinate(), "prior-coordinate");

                append_payloads(
                    &lease,
                    &DeviceId::new("quota-catalog"),
                    &run,
                    None,
                    &EventIdGenerator::new("quota-catalog-wait"),
                    vec![EventPayload::RunParked(
                        haider_protocol::state::RunParkedV1 {
                            until_ms: Some(60000),
                            window: "weekly".into(),
                            provider: "fake".into(),
                            account: "prior-account".into(),
                            model: Some("initial-model".into()),
                            source: haider_protocol::state::LimitResetSource::Header,
                            credit_offer: false,
                        },
                    )],
                )
                .await
                .expect("park before quota adoption");

                metadata.provider = "fake-next".into();
                metadata.model = "quota-public".into();
                metadata.model_catalog_key = owner.map(str::to_owned);
                metadata.resolved_model = coordinate.map(str::to_owned);
                lease
                    .commit_quota_resolved_route(&run, &metadata, Some("quota-account"), 0, 4096)
                    .await
                    .expect("adopt quota coordinates");
                hub.select_session_model(haider_store::SessionSelectModelCommand {
                    command_id: "next-choice".into(),
                    request_digest: "next-choice".into(),
                    request_json: "{}".into(),
                    session_id: session.clone(),
                    worker_generation: store.worker_generation(),
                    provider: "next-provider".into(),
                    model: "next-model".into(),
                    model_catalog_key: Some("next-owner".into()),
                    expected_pair: None,
                    quota_wait: None,
                    automatic_run: None,
                    account_alias: None,
                    output_budget: Some(
                        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                            requested: 16384,
                        }
                        .apply(16384, 16384),
                    ),
                    event_id: EventId::new("next-choice"),
                    device_id: DeviceId::new("quota-catalog"),
                })
                .await
                .expect("ordinary next-turn choice");

                let verify = |pair: &crate::session_hub::ActiveRunOutputPairSnapshot,
                              next: SessionMetadataV1| {
                    assert_eq!(next.model, "next-model");
                    assert_eq!(next.model_catalog_key.as_deref(), Some("next-owner"));
                    assert_eq!(next.max_tokens, 16384);
                    assert_eq!(pair.provider, "fake-next");
                    assert_eq!(pair.model, "quota-public");
                    assert_eq!(pair.resolved_model.as_deref(), coordinate);
                    assert_eq!(pair.model_catalog_key.as_deref(), owner);
                    assert_eq!(
                        pair.model_coordinate(),
                        coordinate.unwrap_or("quota-public")
                    );
                    assert_eq!(pair.max_tokens, 4096);
                    assert!(pair.quota_resume_pending);
                    let mut restored = next;
                    pair.restore_metadata(&mut restored)
                        .expect("restore active metadata");
                    assert_eq!(restored.provider, "fake-next");
                    assert_eq!(restored.model, "quota-public");
                    assert_eq!(restored.resolved_model.as_deref(), coordinate);
                    assert_eq!(restored.model_catalog_key.as_deref(), owner);
                    assert_eq!(
                        restored.resolved_route_alias.as_deref(),
                        Some("quota-account")
                    );
                    assert_eq!(restored.max_tokens, 4096);
                    restored
                };
                let pair = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                let mut recovered = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                let expected = verify(&pair, recovered.clone());
                budget_recovered_quota_selection(&lease, &run, &mut recovered)
                    .await
                    .expect("recover admitted quota metadata");
                assert_eq!(recovered, expected);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");

                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("reopen hub");
                install_quota_coordinate_catalog(
                    &hub,
                    "fake-next",
                    owner,
                    &["quota-public", "quota-canonical"],
                );
                let pair = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("reopened pair")
                    .expect("active");
                let mut recovered = hub
                    .session_metadata(&session)
                    .await
                    .expect("metadata")
                    .expect("typed");
                let expected = verify(&pair, recovered.clone());
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("reopened lease");
                budget_recovered_quota_selection(&lease, &run, &mut recovered)
                    .await
                    .expect("recover after reopen");
                assert_eq!(recovered, expected);
                println!(
                    "QUOTA-CATALOG mode={mode:?} owner={owner:?} coordinate={coordinate:?} active=4096 next=16384"
                );
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
}

#[tokio::test]
async fn astra_r7_quota_adoption_ignores_delayed_automatic_confirmations() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    let mut failures = Vec::new();
    for (mode, legacy_headless) in [
        (BoundaryMode::Native, false),
        (BoundaryMode::Headless, false),
        (BoundaryMode::Legacy, false),
        (BoundaryMode::Legacy, true),
    ] {
        for (variant, quota_provider, quota_model) in [
            ("model", "fake-next", "quota-model"),
            ("provider", "fake-third", "switched-model"),
            ("both", "fake-third", "quota-model"),
            ("alias", "fake-next", "switched-model"),
        ] {
            for reference in ["generation", "selection", "legacy"] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                let session = SessionId::new("quota-late-confirmation");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &session).await;
                start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
                if legacy_headless {
                    configure_legacy_headless(&store, &hub, &session, &run).await;
                }
                let original = hub
                    .session_metadata(&session)
                    .await
                    .expect("metadata")
                    .expect("typed");
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("lease");
                let committer = DaemonProviderPairSwitchCommitter {
                    store: lease.clone(),
                    branch_id: None,
                    device_id: DeviceId::new("old-automatic"),
                    event_ids: Arc::new(EventIdGenerator::new("old-automatic")),
                    turn_selection: Arc::new(tokio::sync::Mutex::new(original.clone())),
                };
                // Production commits the prepared target before Core can
                // dispatch B. Its later confirmation crosses another await.
                let _old_selection_epoch = haider_core::ProviderPairSwitchCommitter::commit(
                    &committer,
                    &haider_core::ProviderPairSwitch {
                        model_catalog_key: None,
                        output_budget: None,
                        run_id: run.clone(),
                        switch_ordinal: 0,
                        source_rebind_seq: 0,
                        target_account: "automatic-B".into(),
                        from_provider: "fake".into(),
                        from_model: "initial-model".into(),
                        to_provider: "fake-next".into(),
                        to_model: "switched-model".into(),
                        cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                    },
                )
                .await
                .expect("prepared B");
                let old_selection = store
                    .read(&session, 0, 4096)
                    .await
                    .expect("journal")
                    .into_iter()
                    .rev()
                    .find(|event| {
                        event.run_id.as_ref() == Some(&run)
                            && event.payload.get("automatic_rebind_seq").is_some()
                    })
                    .expect("B selection receipt")
                    .seq;
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory {
                        alternate: Some("quota-C".into()),
                        ..Default::default()
                    }),
                    original,
                    WebCapabilityDegrade::default(),
                );
                super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
                select_rotation_test_model(
                    &hub,
                    &session,
                    store.worker_generation(),
                    "quota-C",
                    quota_provider,
                    quota_model,
                    None,
                    Some(8192),
                )
                .await;
                resolver
                    .parked_selection_pending
                    .store(true, Ordering::Release);
                let target = resolver
                    .refresh("switched-model", "{}")
                    .await
                    .expect("quota")
                    .expect("target");
                assert_eq!(target.max_tokens, 4096);
                let confirmation = |label: &str,
                                    from: (&str, &str),
                                    to: (&str, &str, &str),
                                    selection: u64| {
                    let mut data = serde_json::json!({"from_provider":from.0, "from_model":from.1,
                        "to_provider":to.0, "to_model":to.1, "resolved_alias":to.2, "why":"fallback_chain"});
                    match reference {
                        "generation" => data["source_rebind_seq"] = serde_json::json!(0),
                        "selection" => data["selection_seq"] = serde_json::json!(selection),
                        _ => {}
                    }
                    EventPayload::Item(ItemEvent::Completed {
                        item_id: haider_protocol::ids::ItemId::new(label),
                        item: TurnItem::Extension {
                            kind: "provider_pair_switch_v1".into(),
                            data,
                        },
                    })
                };
                append_payloads(
                    &lease,
                    &DeviceId::new("old-confirmation"),
                    &run,
                    None,
                    &EventIdGenerator::new("old-confirmation"),
                    vec![confirmation(
                        "old-B",
                        ("fake", "initial-model"),
                        ("fake-next", "switched-model", "automatic-B"),
                        old_selection,
                    )],
                )
                .await
                .expect("delayed B confirmation");
                let pair = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                let mut metadata = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                pair.restore_route(&mut metadata).expect("route");
                println!(
                    "QUOTA-CONFIRM mode={mode:?} legacy_headless={legacy_headless} variant={variant} reference={reference} durable={}/{} alias={:?} budget={}",
                    pair.provider, pair.model, metadata.resolved_route_alias, pair.max_tokens
                );
                if pair.provider != quota_provider
                    || pair.model != quota_model
                    || metadata.resolved_route_alias.as_deref() != Some("quota-C")
                    || pair.max_tokens != 4096
                {
                    failures.push(format!("{mode:?}/{legacy_headless}/{variant}/{reference}: old confirmation restored {}/{} {:?}", pair.provider, pair.model, metadata.resolved_route_alias));
                }
                // A genuinely later prepared automatic target remains valid,
                // including the older confirmation reference shapes.
                metadata.provider.clone_from(&pair.provider);
                metadata.model.clone_from(&pair.model);
                metadata.max_tokens = pair.max_tokens;
                metadata.max_tokens_source = pair.source;
                let future = DaemonProviderPairSwitchCommitter {
                    store: lease.clone(),
                    branch_id: None,
                    device_id: DeviceId::new("future-automatic"),
                    event_ids: Arc::new(EventIdGenerator::new("future-automatic")),
                    turn_selection: Arc::new(tokio::sync::Mutex::new(metadata)),
                };
                let future_source = (pair.provider.clone(), pair.model.clone());
                let _future_selection_epoch = haider_core::ProviderPairSwitchCommitter::commit(
                    &future,
                    &haider_core::ProviderPairSwitch {
                        model_catalog_key: None,
                        output_budget: None,
                        run_id: run.clone(),
                        switch_ordinal: 1,
                        source_rebind_seq: pair.latest_rebind_seq,
                        target_account: "future-D".into(),
                        from_provider: pair.provider,
                        from_model: pair.model,
                        to_provider: "fake".into(),
                        to_model: "future-model".into(),
                        cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                    },
                )
                .await
                .expect("future prepared D");
                let future_selection = store
                    .read(&session, 0, 4096)
                    .await
                    .expect("journal")
                    .into_iter()
                    .rev()
                    .find(|event| {
                        event.run_id.as_ref() == Some(&run)
                            && event.payload.get("automatic_rebind_seq").is_some()
                    })
                    .expect("D selection receipt")
                    .seq;
                append_payloads(
                    &lease,
                    &DeviceId::new("future-confirmation"),
                    &run,
                    None,
                    &EventIdGenerator::new("future-confirmation"),
                    vec![
                        confirmation(
                            "future-D",
                            (&future_source.0, &future_source.1),
                            ("fake", "future-model", "future-D"),
                            future_selection,
                        ),
                        confirmation(
                            "old-B-again",
                            ("fake", "initial-model"),
                            ("fake-next", "switched-model", "automatic-B"),
                            old_selection,
                        ),
                    ],
                )
                .await
                .expect("fresh D and old B confirmations");
                let pair = hub
                    .run_output_pair(&session, &run)
                    .await
                    .expect("pair")
                    .expect("active");
                let mut restored = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                pair.restore_route(&mut restored).expect("future route");
                if pair.provider != "fake"
                    || pair.model != "future-model"
                    || restored.resolved_route_alias.as_deref() != Some("future-D")
                    || pair.max_tokens != 4096
                {
                    failures.push(format!(
                        "{mode:?}/{legacy_headless}/{variant}/{reference}: fresh D lost after old B"
                    ));
                }
                drop(future);
                drop(committer);
                drop(target);
                drop(resolver);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
    assert!(
        failures.is_empty(),
        "quota adoption supersedes earlier automatic confirmations without blocking fresh prepared targets: {failures:#?}"
    );
}

#[tokio::test]
async fn astra_r7_quota_pair_matches_the_installed_route() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    let mut failures = Vec::new();
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for (variant, provider, model) in [
            ("model", "fake", "quota-model"),
            ("provider", "fake-next", "initial-model"),
            ("both", "fake-next", "quota-model"),
            ("budget-only", "fake", "initial-model"),
            ("unchanged-control", "fake", "initial-model"),
        ] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            let session = SessionId::new("quota-pair-consistency");
            let run = RunId::new("rebind-test-run");
            create_rebind_test_session(&hub, &session).await;
            let original = hub
                .session_metadata(&session)
                .await
                .expect("metadata")
                .expect("typed");
            start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
            let lease = hub
                .acquire_worker_lease(session.clone())
                .await
                .expect("lease");
            let resolver = DaemonProviderRebindResolver::new(
                lease.clone(),
                run.clone(),
                Arc::new(RecordingRebindFactory {
                    alternate: Some("quota-C".into()),
                    ..Default::default()
                }),
                original.clone(),
                WebCapabilityDegrade::default(),
            );
            super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                "quota-new-pair",
                provider,
                model,
                None,
                if variant == "unchanged-control" {
                    None
                } else {
                    Some(8192)
                },
            )
            .await;
            resolver
                .parked_selection_pending
                .store(true, Ordering::Release);
            let target = resolver
                .refresh("initial-model", "{}")
                .await
                .expect("quota refresh")
                .expect("target");
            let saved = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            let pair = hub
                .run_output_pair(&session, &run)
                .await
                .expect("pair lookup")
                .expect("active pair");
            println!(
                "R7-QUOTA-PAIR mode={mode:?} variant={variant} installed={}/{:?}/{} durable={}/{}/{} session={}/{}/{}",
                target.provider_name,
                target.model,
                target.max_tokens,
                pair.provider,
                pair.model,
                pair.max_tokens,
                saved.provider,
                saved.model,
                saved.max_tokens
            );
            assert_eq!(saved.provider, provider);
            assert_eq!(saved.model, model);
            assert_eq!(saved.resolved_route_alias.as_deref(), Some("quota-C"));
            assert_eq!(target.max_tokens, 4096);
            let mut restored = saved.clone();
            pair.restore_route(&mut restored).expect("durable route");
            println!(
                "R7-QUOTA-ALIAS mode={mode:?} variant={variant} installed={:?} durable={:?}",
                target.account.as_ref().map(|a| a.as_str()),
                restored.resolved_route_alias
            );
            if pair.provider != target.provider_name
                || target.model.as_deref() != Some(pair.model.as_str())
                || restored.resolved_route_alias.as_deref()
                    != target.account.as_ref().map(|a| a.as_str())
            {
                failures.push(format!(
                    "{mode:?}/{variant}: installed={}/{:?}, durable={}/{}",
                    target.provider_name, target.model, pair.provider, pair.model
                ));
            }
            // A migration checkpoint may mix old coordinates with next-turn
            // tuning. It cannot rewind the quota-owned pair or observation.
            let checkpoint = haider_protocol::session::RunOutputPairPinnedV1 {
                model_catalog_key: None,
                resolved_model: None,
                provider: original.provider.clone(),
                model: original.model.clone(),
                max_tokens: saved.max_tokens,
                source: haider_protocol::output_budget::SessionOutputBudgetSourceV1::classify(
                    saved.max_tokens_source,
                    saved.max_tokens,
                ),
                provider_route: haider_protocol::session::RunOutputProviderRouteV1::capture(
                    &original,
                ),
                route_snapshot: Some(haider_protocol::session::RunOutputRouteSnapshotV1::capture(
                    &original,
                )),
            };
            append_payloads(
                &lease,
                &DeviceId::new("late-checkpoint"),
                &run,
                None,
                &EventIdGenerator::new("late-checkpoint"),
                vec![checkpoint.to_event(&run).expect("checkpoint")],
            )
            .await
            .expect("migration checkpoint");
            let pair = hub
                .run_output_pair(&session, &run)
                .await
                .expect("pair after migration")
                .expect("run");
            pair.restore_route(&mut restored)
                .expect("route after migration");
            if pair.provider != target.provider_name
                || Some(pair.model.as_str()) != target.model.as_deref()
                || pair.max_tokens != target.max_tokens
                || restored.resolved_route_alias.as_deref() != Some("quota-C")
            {
                failures.push(format!(
                    "{mode:?}/{variant}: migration checkpoint rewound quota adoption"
                ));
            }
            // Exercise the implicit child's production selector from exactly
            // the active snapshot consumed by the worker spawn path.
            restored.provider.clone_from(&pair.provider);
            restored.model.clone_from(&pair.model);
            restored.max_tokens = pair.max_tokens;
            restored.max_tokens_source = pair.source;
            let request = haider_tools::SpawnSubagent::from_tool_args(
                serde_json::json!({"task":"child", "prompt":"continue"}),
            )
            .expect("implicit child");
            let child = DelegationHandle::new(hub.clone())
                .resolve_child_metadata(&restored, &request)
                .expect("child infrastructure")
                .expect("implicit child selection");
            if child.provider != target.provider_name
                || Some(child.model.as_str()) != target.model.as_deref()
                || child.max_tokens != target.max_tokens
            {
                failures.push(format!(
                    "{mode:?}/{variant}: implicit child inherited a stale pair"
                ));
            }
            // Ordinary rotation must continue from the quota-owned epoch and
            // selectors, including the same-pair/budget-only transition.
            let selection = Arc::new(tokio::sync::Mutex::new(saved));
            let committer = DaemonProviderRouteCommitter {
                store: lease.clone(),
                run_id: run.clone(),
                selection,
            };
            haider_core::ProviderRouteCommitter::commit(
                &committer,
                &target.provider_name,
                target.model.as_deref().expect("quota model"),
                &haider_protocol::ids::CredentialAlias::new("rotated-D"),
            )
            .await
            .expect("ordinary rotation");
            let rotated = hub
                .run_output_pair(&session, &run)
                .await
                .expect("pair")
                .expect("active");
            rotated.restore_route(&mut restored).expect("rotated route");
            if restored.resolved_route_alias.as_deref() != Some("rotated-D")
                || rotated.provider != target.provider_name
                || Some(rotated.model.as_str()) != target.model.as_deref()
                || rotated.max_tokens != target.max_tokens
            {
                failures.push(format!(
                    "{mode:?}/{variant}: ordinary rotation lost the quota pair/route"
                ));
            }
            drop(committer);
            drop(target);
            drop(resolver);
            drop(lease);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
        }
    }
    assert!(
        failures.is_empty(),
        "quota-resumed active route must be recoverable by later consumers: {failures:#?}"
    );
}

#[tokio::test]
async fn astra_r7_repeated_quota_choice_and_later_rebind_keep_active_budget() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    let mut results = Vec::new();
    for variant in [
        "second-quota-choice",
        "rebind-then-next-choice",
        "repeat-current-quota-model",
        "unchanged-model-control",
    ] {
        for mode in [
            BoundaryMode::Native,
            BoundaryMode::Headless,
            BoundaryMode::Legacy,
        ] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            let session = SessionId::new("live-quota-budget");
            let run = RunId::new("rebind-test-run");
            create_rebind_test_session(&hub, &session).await;
            let metadata = hub
                .session_metadata(&session)
                .await
                .expect("metadata")
                .expect("typed");
            start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
            let lease = hub
                .acquire_worker_lease(session.clone())
                .await
                .expect("lease");
            let resolver = DaemonProviderRebindResolver::new(
                lease.clone(),
                run.clone(),
                Arc::new(RecordingRebindFactory {
                    alternate: Some("quota-C".into()),
                    ..Default::default()
                }),
                metadata,
                WebCapabilityDegrade::default(),
            );
            let first_model = if variant == "unchanged-model-control" {
                "initial-model"
            } else {
                "selected-while-parked"
            };
            super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                "parked-model-budget",
                "fake",
                first_model,
                None,
                Some(8192),
            )
            .await;
            resolver
                .parked_selection_pending
                .store(true, Ordering::Release);
            let target = resolver
                .refresh("initial-model", "{}")
                .await
                .expect("refresh")
                .expect("target");
            let saved = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            assert_eq!(target.model.as_deref(), Some(first_model));
            assert_eq!(saved.max_tokens, 8192, "next-turn budget remains selected");
            assert_eq!(saved.resolved_route_alias.as_deref(), Some("quota-C"));
            println!(
                "LIVE-QUOTA-BUDGET mode={mode:?} active={} next={}",
                target.max_tokens, saved.max_tokens
            );
            assert_eq!(
                target.max_tokens, 4096,
                "first recovery retains active budget"
            );
            let pair_before = hub
                .run_output_pair(&session, &run)
                .await
                .expect("pair lookup")
                .expect("run pair");
            if variant == "rebind-then-next-choice" {
                commit_test_rebind(&hub, &session, store.worker_generation(), 7).await;
            }
            let selected_model = if variant == "second-quota-choice" {
                "second-quota-model"
            } else {
                first_model
            };
            if variant != "rebind-then-next-choice" {
                super::quota_wait_choice_tests::park(&lease, first_model, "weekly", 2).await;
            }
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                "second-budget-choice",
                "fake",
                selected_model,
                None,
                Some(16384),
            )
            .await;
            if variant != "rebind-then-next-choice" {
                resolver
                    .parked_selection_pending
                    .store(true, Ordering::Release);
            }
            let second = resolver
                .refresh(first_model, "{}")
                .await
                .expect("second refresh")
                .expect("second target");
            println!(
                "R7-QUOTA variant={variant} mode={mode:?} first_model={:?} first_budget={} durable_model={} durable_budget={} second_model={:?} second_budget={}",
                target.model,
                target.max_tokens,
                pair_before.model,
                pair_before.max_tokens,
                second.model,
                second.max_tokens
            );
            results.push((format!("{variant}/{mode:?}"), second.max_tokens));
            drop(target);
            drop(resolver);
            drop(lease);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
        }
    }
    assert!(
        results.iter().all(|(_, budget)| *budget == 4096),
        "successive quota choices and explicit rebinds must retain the active run budget: {results:?}"
    );
}

#[tokio::test]
async fn astra_r7_admitted_provider_transitions_survive_restart() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    use haider_protocol::state::{LimitResetSource, RunParkedV1, WaitReason};
    let mut failures = Vec::new();
    for (mode, legacy_headless) in [
        (BoundaryMode::Native, false),
        (BoundaryMode::Headless, false),
        (BoundaryMode::Legacy, false),
        (BoundaryMode::Legacy, true),
    ] {
        for journey in [
            "quota",
            "quota-without-fallback",
            "deadline",
            "ordinary-after-quota",
            "partial-quota",
            "checkpoint",
            "partial-stream",
            "adopted-before-resume",
            "second-park-after-adoption",
        ] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            crate::worker::worker_limit_wait_tests::install_declared_quota_test_catalog(
                &hub,
                &["fake", "fake-next", "fake-third"],
                &[
                    "initial-model",
                    "quota-model",
                    "next-turn-model",
                    "fallback-model",
                    "switched-model",
                ],
            );
            let sid = SessionId::new("admitted-restart");
            let run = RunId::new("rebind-test-run");
            create_rebind_test_session(&hub, &sid).await;
            start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
            if legacy_headless {
                configure_legacy_headless(&store, &hub, &sid, &run).await;
            }
            hub.bind_lockdown_turn(
                &sid,
                &run,
                "fake",
                crate::auto_hermetic::ProviderLockdownPolicy::Full,
            )
            .expect("original authority");
            let original = hub
                .session_metadata(&sid)
                .await
                .expect("metadata")
                .expect("typed");
            let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
            let switched = journey != "quota-without-fallback";
            if switched {
                let committer = DaemonProviderPairSwitchCommitter {
                    store: lease.clone(),
                    branch_id: None,
                    device_id: DeviceId::new("restart"),
                    event_ids: Arc::new(EventIdGenerator::new("restart-switch")),
                    turn_selection: Arc::new(tokio::sync::Mutex::new(original.clone())),
                };
                haider_core::ProviderPairSwitchCommitter::commit(
                    &committer,
                    &haider_core::ProviderPairSwitch {
                        model_catalog_key: None,
                        output_budget: None,
                        run_id: run.clone(),
                        switch_ordinal: 0,
                        source_rebind_seq: 0,
                        target_account: "automatic-B".into(),
                        from_provider: "fake".into(),
                        from_model: "initial-model".into(),
                        to_provider: "fake-next".into(),
                        to_model: "switched-model".into(),
                        cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                    },
                )
                .await
                .expect("admitted automatic transition");
            }
            if journey == "ordinary-after-quota" {
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    original,
                    WebCapabilityDegrade::default(),
                );
                super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "quota-before-crash",
                    "fake-third",
                    "quota-model",
                    None,
                    Some(8192),
                )
                .await;
                resolver
                    .parked_selection_pending
                    .store(true, Ordering::Release);
                resolver
                    .refresh("switched-model", "{}")
                    .await
                    .expect("quota refresh")
                    .expect("target");
                super::quota_wait_choice_tests::resume(&lease).await;
                assert!(
                    matches!(
                        durable_run_state(&lease, &run).await,
                        Some(RunState::Thinking)
                    ),
                    "the ordinary restart control must leave its quota wait"
                );
            } else if matches!(journey, "checkpoint" | "partial-stream") {
                append_payloads(
                    &lease,
                    &DeviceId::new("restart"),
                    &run,
                    None,
                    &EventIdGenerator::new("restart-checkpoint"),
                    restart_checkpoint_payloads(journey == "partial-stream"),
                )
                .await
                .expect("durable recoverable checkpoint");
            } else {
                let parked_provider = if switched { "fake-next" } else { "fake" };
                let parked_model = if switched {
                    "switched-model"
                } else {
                    "initial-model"
                };
                let parked = RunParkedV1 {
                    until_ms: Some(if journey == "adopted-before-resume" {
                        u64::try_from(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .expect("wall clock")
                                .as_millis(),
                        )
                        .expect("timestamp")
                        .saturating_add(60_000)
                    } else {
                        0
                    }),
                    window: "unknown".into(),
                    provider: parked_provider.into(),
                    account: "parked-B".into(),
                    model: Some(parked_model.into()),
                    source: LimitResetSource::BodyTyped,
                    credit_offer: false,
                };
                append_payloads(
                    &lease,
                    &DeviceId::new("restart"),
                    &run,
                    None,
                    &EventIdGenerator::new("restart-park"),
                    vec![
                        EventPayload::RunParked(parked.clone()),
                        EventPayload::RunState(RunState::Waiting {
                            reason: WaitReason::UsageLimit {
                                until_ms: parked.until_ms,
                                window: parked.window,
                                provider: parked.provider,
                                account: parked.account,
                                source: parked.source,
                                credit_offer: false,
                            },
                        }),
                    ],
                )
                .await
                .expect("durable quota wait");
            }
            if matches!(
                journey,
                "adopted-before-resume" | "second-park-after-adoption"
            ) {
                let metadata = hub
                    .session_metadata(&sid)
                    .await
                    .expect("metadata")
                    .expect("typed");
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    metadata,
                    WebCapabilityDegrade::default(),
                );
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "admit-before-resume",
                    "fake-third",
                    "quota-model",
                    None,
                    Some(8192),
                )
                .await;
                resolver
                    .parked_selection_pending
                    .store(true, Ordering::Release);
                resolver
                    .refresh("switched-model", "{}")
                    .await
                    .expect("admitted quota")
                    .expect("target");
                if journey == "second-park-after-adoption" {
                    let parked = RunParkedV1 {
                        until_ms: Some(0),
                        window: "unknown".into(),
                        provider: "fake-third".into(),
                        account: "quota-C".into(),
                        model: Some("quota-model".into()),
                        source: LimitResetSource::BodyTyped,
                        credit_offer: false,
                    };
                    append_payloads(
                        &lease,
                        &DeviceId::new("restart"),
                        &run,
                        None,
                        &EventIdGenerator::new("second-park"),
                        vec![
                            EventPayload::RunResumed(haider_protocol::state::RunResumedV1 {
                                cause: haider_protocol::state::RunResumeCauseV1::Switch,
                                until_ms: Some(0),
                                window: "unknown".into(),
                                source: LimitResetSource::BodyTyped,
                                provider: "fake-next".into(),
                                account: "parked-B".into(),
                            }),
                            EventPayload::RunState(RunState::Thinking),
                            EventPayload::RunParked(parked.clone()),
                            EventPayload::RunState(RunState::Waiting {
                                reason: WaitReason::UsageLimit {
                                    until_ms: parked.until_ms,
                                    window: parked.window,
                                    provider: parked.provider,
                                    account: parked.account,
                                    source: parked.source,
                                    credit_offer: false,
                                },
                            }),
                        ],
                    )
                    .await
                    .expect("a distinct second quota wait");
                }
                let (next_provider, next_model) = if journey == "adopted-before-resume" {
                    ("fake-next", "switched-model")
                } else {
                    ("fake", "next-turn-model")
                };
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "next-after-admission",
                    next_provider,
                    next_model,
                    None,
                    Some(16384),
                )
                .await;
            }
            drop(lease);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("reopen");
            crate::worker::worker_limit_wait_tests::install_declared_quota_test_catalog(
                &hub,
                &["fake", "fake-next", "fake-third"],
                &[
                    "initial-model",
                    "quota-model",
                    "next-turn-model",
                    "fallback-model",
                    "switched-model",
                ],
            );
            // The library fixture has no process-global lockdown manager.
            // Rehydrate the original frozen identity as the real daemon's
            // durable ledger does; the CLI restart gate exercises that ledger.
            hub.bind_lockdown_turn(
                &sid,
                &run,
                "fake",
                crate::auto_hermetic::ProviderLockdownPolicy::Full,
            )
            .expect("restored frozen authority");
            hub.activate_lockdown_turn(&sid, &run)
                .expect("restored active authority");
            let mut work = if journey == "ordinary-after-quota" {
                Vec::new()
            } else {
                crate::turn_recovery::recover_interrupted_turns(
                    &store,
                    &DeviceId::new("restart-recovery"),
                )
                .await
                .expect("recover journal")
            };
            if journey != "ordinary-after-quota" {
                assert_eq!(work.len(), 1, "one eligible quota wait {mode:?}/{journey}");
            }
            let expected_provider = if journey == "second-park-after-adoption" {
                "fake"
            } else if matches!(journey, "deadline" | "checkpoint" | "partial-stream") {
                "fake-next"
            } else {
                "fake-third"
            };
            let expected_model = if journey == "second-park-after-adoption" {
                "next-turn-model"
            } else if matches!(journey, "deadline" | "checkpoint" | "partial-stream") {
                "switched-model"
            } else {
                "quota-model"
            };
            if !matches!(
                journey,
                "deadline"
                    | "checkpoint"
                    | "partial-stream"
                    | "adopted-before-resume"
                    | "second-park-after-adoption"
            ) {
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "newer-choice",
                    if journey == "ordinary-after-quota" {
                        "fake"
                    } else {
                        expected_provider
                    },
                    if journey == "ordinary-after-quota" {
                        "next-turn-model"
                    } else {
                        expected_model
                    },
                    None,
                    Some(16384),
                )
                .await;
            }
            let provider = Arc::new(haider_provider::FakeProvider::new(vec![
                haider_provider::FakeStep::Finish {
                    reason: haider_protocol::provider::FinishReason::EndTurn,
                },
            ]));
            let factory = Arc::new(RecordingRebindFactory {
                provider: Some(provider.clone()),
                ..Default::default()
            });
            let manager = WorkerManager::start(
                hub.clone(),
                WorkerDependencies {
                    provider_factory: factory.clone(),
                    tool_factory: Arc::new(BrokerToolFactory),
                    delegation: None,
                    web_search: None,
                    diagnostics: None,
                },
                false,
            );
            hub.install_worker_manager(manager.handle())
                .expect("manager");
            if journey == "ordinary-after-quota" {
                let accepted = hub
                    .accept_internal_turn(haider_core::TurnAcceptCommand {
                        command_id: format!("accept-{sid}"),
                        request_digest: format!("accept-{sid}"),
                        request_json: if matches!(mode, BoundaryMode::Headless) {
                            let mut spec = rebound_recovery_headless_spec();
                            spec.max_output_tokens = 4096;
                            serde_json::json!({"headless":spec}).to_string()
                        } else {
                            "{}".into()
                        },
                        session_id: sid.clone(),
                        worker_generation: store.worker_generation(),
                        run_id: run.clone(),
                        agent_id: None,
                        branch_id: None,
                        text: if matches!(mode, BoundaryMode::Headless) {
                            "ordering run"
                        } else {
                            "legacy rebind turn"
                        }
                        .into(),
                        attachments: Vec::new(),
                        mode: haider_protocol::DeliveryMode::Queue,
                        queued_event_id: EventId::new(format!("queued-{sid}")),
                        user_event_id: EventId::new(format!("user-{sid}")),
                        active_event_id: EventId::new(format!("active-{sid}")),
                        device_id: DeviceId::new("rebind-test-device"),
                    })
                    .await
                    .expect("accepted receipt");
                manager
                    .handle()
                    .recover_workflow_continuation(accepted, 1, 1)
                    .await
                    .expect("continuation");
            } else if matches!(journey, "checkpoint" | "partial-stream") {
                let lease = hub
                    .acquire_worker_lease(sid.clone())
                    .await
                    .expect("answer lease");
                let answer = haider_protocol::menu::MenuAnswer {
                    menu: haider_protocol::ids::MenuId::new("restart-checkpoint-menu"),
                    option_key: Some(
                        if journey == "partial-stream" {
                            "continue_partial"
                        } else {
                            "continue"
                        }
                        .into(),
                    ),
                    option_index: 0,
                    value: (journey != "partial-stream").then(|| "Continue".into()),
                    via: haider_protocol::menu::AnswerVia::Rpc,
                };
                let mut envelopes = [supervisor_raw_envelope(
                    &lease,
                    &DeviceId::new("checkpoint-answer"),
                    None,
                    Some(run.clone()),
                    EventId::new("checkpoint-answer"),
                    serde_json::to_value(EventPayload::MenuAnswered(answer)).expect("answer"),
                )];
                haider_core::StoreHandle::append(&store, &mut envelopes)
                    .await
                    .expect("commit answer");
                let answer = Some(envelopes[0].clone());
                match work.pop().expect("eligible checkpoint") {
                    crate::turn_recovery::RecoveredWork::Checkpoint(recovered)
                        if journey == "checkpoint" =>
                    {
                        manager
                            .handle()
                            .recover_checkpoint(
                                recovered.accepted,
                                recovered.checkpoint,
                                answer,
                                recovered.provider_request_ordinal,
                            )
                            .await
                            .expect("checkpoint recovery");
                    }
                    crate::turn_recovery::RecoveredWork::PartialStream(recovered)
                        if journey == "partial-stream" =>
                    {
                        manager
                            .handle()
                            .recover_partial_stream(
                                recovered.accepted,
                                recovered.checkpoint,
                                answer,
                                recovered.provider_request_ordinal,
                            )
                            .await
                            .expect("partial stream recovery");
                    }
                    _ => panic!("expected recoverable {journey} record"),
                }
            } else {
                let Some(crate::turn_recovery::RecoveredWork::LimitWait(mut wait)) = work.pop()
                else {
                    panic!("quota recovery record");
                };
                if journey == "partial-quota" {
                    wait.partial = Some("retained prefix".into());
                }
                manager
                    .handle()
                    .recover_limit_wait(wait)
                    .await
                    .expect("recover wait");
            }
            let terminal = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Some(state) = store
                        .read(&sid, 0, 4096)
                        .await
                        .expect("journal")
                        .iter()
                        .filter_map(|event| {
                            if event.run_id.as_ref() == Some(&run)
                                && let Ok(EventPayload::RunState(state)) =
                                    event.payload.decode_event()
                                && state.is_terminal()
                            {
                                Some(state)
                            } else {
                                None
                            }
                        })
                        .next_back()
                    {
                        break state;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .ok();
            let calls = factory.calls.lock().expect("calls").clone();
            println!(
                "R7-RESTART mode={mode:?} legacy_headless={legacy_headless} journey={journey} terminal={terminal:?} requests={}",
                provider.requests().len()
            );
            if terminal != Some(RunState::Done)
                || provider.requests().len() != 1
                || calls.last().is_none_or(|md| {
                    md.provider != expected_provider
                        || md.model != expected_model
                        || md.max_tokens != 4096
                })
            {
                failures.push(format!(
                    "{mode:?}/{journey}: {terminal:?}, requests={}, calls={calls:?}",
                    provider.requests().len()
                ));
            }
            assert_eq!(
                hub.bound_lockdown_run(&sid, &run)
                    .expect("binding")
                    .expect("original")
                    .0,
                "fake",
                "original authority identity survives"
            );
            if matches!(
                journey,
                "adopted-before-resume" | "second-park-after-adoption"
            ) {
                let next = hub
                    .session_metadata(&sid)
                    .await
                    .expect("metadata")
                    .expect("typed");
                assert_eq!(next.max_tokens, 16384, "next-turn budget stays independent");
                assert_eq!(
                    next.provider,
                    if journey == "adopted-before-resume" {
                        "fake-next"
                    } else {
                        "fake"
                    }
                );
            }
            manager.shutdown().await.expect("manager shutdown");
            hub.shutdown().await.expect("hub shutdown");
            store.close().await.expect("close");
        }
    }
    assert!(
        failures.is_empty(),
        "admitted restart routes must dispatch with the active budget: {failures:#?}"
    );
}

#[tokio::test]
async fn live_quota_model_choice_keeps_the_active_run_budget_with_declared_ceilings() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    let mut results = Vec::new();
    for (mode, legacy_headless) in [
        (BoundaryMode::Native, false),
        (BoundaryMode::Headless, false),
        (BoundaryMode::Legacy, false),
        (BoundaryMode::Legacy, true),
    ] {
        for (scenario, provider, model) in [
            ("model", "fake", "next-model"),
            ("provider", "fake-next", "initial-model"),
            ("both", "fake-next", "next-model"),
            ("unchanged", "fake", "initial-model"),
        ] {
            let caps = if scenario == "unchanged" {
                vec![8192u64]
            } else {
                vec![2048u64, 4096, 8192, 16384]
            };
            for cap in caps {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                hub.install_creatable_providers(std::collections::BTreeSet::from([
                    "fake".to_owned(),
                    "fake-next".to_owned(),
                ]))
                .expect("creatable");
                let providers = ["fake", "fake-next"].into_iter().map(|p| {
                    serde_json::from_value::<haider_rpc::ProviderSummaryWire>(serde_json::json!({
                        "provider":p,"api_family":"openai_responses","availability":"available","enabled":true,
                        "models":["initial-model","next-model"],
                        "model_details":[
                            {"name":"initial-model","max_output_tokens":if p=="fake" {8192} else {cap},"max_output_tokens_source":"declared","context_window":1048576},
                            {"name":"next-model","max_output_tokens":cap,"max_output_tokens_source":"declared","context_window":1048576}
                        ]
                    })).expect("summary")
                }).collect();
                hub.install_accounts(crate::accounts::AccountsFacade {
                    login: None,
                    oauth: None,
                    snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
                    management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
                        1,
                        Vec::new(),
                        providers,
                    ),
                    vault_supported: false,
                    discovery_disabled: true,
                    device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
                    vault: None,
                    sources: Arc::new(std::sync::Mutex::new(Vec::new())),
                })
                .expect("accounts");
                let session = SessionId::new("quota-model-ceiling");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &session).await;
                let original = hub
                    .session_metadata(&session)
                    .await
                    .expect("metadata")
                    .expect("typed");
                start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
                if legacy_headless {
                    configure_legacy_headless(&store, &hub, &session, &run).await;
                }
                let lease = hub
                    .acquire_worker_lease(session.clone())
                    .await
                    .expect("lease");
                let factory = Arc::new(RecordingRebindFactory {
                    alternate: Some("quota-C".into()),
                    ..Default::default()
                });
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run,
                    factory.clone(),
                    original,
                    WebCapabilityDegrade::default(),
                );
                let next = 8192u64.min(cap);
                super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
                select_rotation_test_model(
                    &hub,
                    &session,
                    store.worker_generation(),
                    "quota-ceiling-choice",
                    provider,
                    model,
                    None,
                    Some(next),
                )
                .await;
                resolver
                    .parked_selection_pending
                    .store(true, Ordering::Release);
                let target = resolver
                    .refresh("initial-model", "{}")
                    .await
                    .expect("refresh")
                    .expect("target");
                let saved = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                let expected = 4096u64.min(cap);
                assert_eq!(
                    target.max_tokens, 4096,
                    "route stores admission, not an effective budget"
                );
                let dispatched = resolver
                    .dispatch_budget(
                        provider,
                        model,
                        target.account.as_ref(),
                        target.max_tokens,
                        0,
                    )
                    .await
                    .expect("derive at dispatch");
                assert_eq!(target.provider_name, provider);
                assert_eq!(target.model.as_deref(), Some(model));
                assert_eq!(target.account.as_ref().map(|a| a.as_str()), Some("quota-C"));
                assert_eq!(saved.resolved_route_alias.as_deref(), Some("quota-C"));
                assert_eq!(saved.max_tokens, next, "next-turn budget stays selected");
                assert_eq!(
                    factory
                        .calls
                        .lock()
                        .expect("calls")
                        .last()
                        .expect("factory call")
                        .max_tokens,
                    target.max_tokens
                );
                println!(
                    "QUOTA-CEILING mode={mode:?} legacy_headless={legacy_headless} scenario={scenario} provider={provider} cap={cap} active={} expected={expected} next={next}",
                    target.max_tokens
                );
                results.push((
                    format!("{mode:?}/legacy-headless={legacy_headless}/{scenario}/{cap}"),
                    dispatched,
                    expected,
                ));
                hub.rebind_session_provider(haider_store::SessionProviderRebindCommand {
                    command_id: "legacy-quota-budget-rebind".into(),
                    request_digest: "legacy-quota-budget-rebind".into(),
                    request_json: "{}".into(),
                    session_id: session.clone(),
                    worker_generation: store.worker_generation(),
                    provider: "fake".into(),
                    base_url: None,
                    account: None,
                    max_tokens: 16384,
                    max_tokens_source:
                        haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                            requested: 16384,
                        },
                    clamped: None,
                    active_output_budget: None,
                    event_id: EventId::new("legacy-quota-budget-rebind"),
                    device_id: DeviceId::new("quota-ceiling"),
                })
                .await
                .expect("legacy rebind with a distinct next-turn budget");
                let rebound = resolver
                    .refresh(model, "{}")
                    .await
                    .expect("second declared-ceiling refresh")
                    .expect("rebound target");
                let rebound_expected = if scenario == "provider" {
                    4096
                } else {
                    expected
                };
                assert_eq!(
                    resolver
                        .dispatch_budget(
                            "fake",
                            model,
                            rebound.account.as_ref(),
                            rebound.max_tokens,
                            0
                        )
                        .await
                        .expect("rebound dispatch"),
                    rebound_expected,
                    "rebind must stay within the original derived budget: {mode:?}/{scenario}/{cap}"
                );
                println!(
                    "QUOTA-CEILING-REBIND mode={mode:?} legacy_headless={legacy_headless} scenario={scenario} cap={cap} active={} expected={rebound_expected}",
                    rebound.max_tokens
                );
                drop(rebound);
                drop(target);
                drop(resolver);
                drop(factory);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
    assert_eq!(results.len(), 52);
    assert!(
        results
            .iter()
            .all(|(_, actual, expected)| actual == expected),
        "quota ceiling controls preserve the active budget: {results:?}"
    );
}

#[tokio::test]
async fn astra_r7_quota_clamp_restores_only_the_original_user_budget() {
    for (provider, user_set) in [
        ("fake", false),
        ("fake-next", false),
        ("fake", true),
        ("fake-next", true),
    ] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let session = SessionId::new("quota-clamp-restore");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &session).await;
        if user_set {
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                "original-user-budget",
                "fake",
                "initial-model",
                None,
                Some(6000),
            )
            .await;
        }
        start_legacy_rebind_test_run(&hub, &session, store.worker_generation()).await;
        hub.install_creatable_providers(std::collections::BTreeSet::from([
            "fake".into(),
            "fake-next".into(),
        ]))
        .expect("providers");
        let providers = ["fake", "fake-next"].into_iter().map(|provider| serde_json::from_value::<haider_rpc::ProviderSummaryWire>(serde_json::json!({
            "provider":provider,"api_family":"openai_responses","availability":"available","enabled":true,
            "models":["initial-model","small","large"],"model_details":[
                {"name":"initial-model","max_output_tokens":8192,"max_output_tokens_source":"declared","context_window":1048576},
                {"name":"small","max_output_tokens":2048,"max_output_tokens_source":"declared","context_window":1048576},
                {"name":"large","max_output_tokens":16384,"max_output_tokens_source":"declared","context_window":1048576}
            ]
        })).expect("provider")).collect();
        hub.install_accounts(crate::accounts::AccountsFacade {
            login: None,
            oauth: None,
            snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
            management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
                1,
                Vec::new(),
                providers,
            ),
            vault_supported: false,
            discovery_disabled: true,
            device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
            vault: None,
            sources: Arc::new(std::sync::Mutex::new(Vec::new())),
        })
        .expect("accounts");
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("lease");
        let metadata = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            Arc::new(RecordingRebindFactory::default()),
            metadata,
            WebCapabilityDegrade::default(),
        );
        for (id, current, selected, expected) in [
            ("clamp", "initial-model", "small", 2048),
            (
                "restore",
                "small",
                "large",
                if user_set { 6000 } else { 4096 },
            ),
        ] {
            super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                id,
                provider,
                selected,
                None,
                Some(16384),
            )
            .await;
            resolver
                .parked_selection_pending
                .store(true, Ordering::Release);
            let target = resolver
                .refresh(current, "{}")
                .await
                .expect("quota refresh")
                .expect("target");
            assert_eq!(
                resolver
                    .dispatch_budget(
                        provider,
                        selected,
                        target.account.as_ref(),
                        target.max_tokens,
                        0
                    )
                    .await
                    .expect("current dispatch budget"),
                expected,
                "{provider}/{id}"
            );
            assert_eq!(
                target.max_tokens,
                if user_set { 6000 } else { 4096 },
                "admitted ceiling"
            );
            let pair = hub
                .run_output_pair(&session, &run)
                .await
                .expect("pair")
                .expect("run");
            assert_eq!(pair.max_tokens, if user_set { 6000 } else { 4096 });
            assert_eq!(
                pair.source,
                Some(if user_set {
                    haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                        requested: 6000,
                    }
                } else {
                    haider_protocol::output_budget::SessionOutputBudgetSourceV1::Derived
                })
            );
        }
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn astra_r7_delayed_quota_adoption_keeps_selection_and_rebind_ownership() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    for newer_rebind in [false, true] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let session = SessionId::new("quota-adoption-race");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &session).await;
        start_ordering_run(
            &hub,
            &session,
            store.worker_generation(),
            BoundaryMode::Native,
        )
        .await;
        let original = hub
            .session_metadata(&session)
            .await
            .expect("metadata")
            .expect("typed");
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("lease");
        let resolving = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let resolver = Arc::new(DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            Arc::new(RecordingRebindFactory {
                resolving: Some(resolving.clone()),
                release: Some(release.clone()),
                alternate: Some("quota-C".into()),
                ..Default::default()
            }),
            original,
            WebCapabilityDegrade::default(),
        ));
        super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
        select_rotation_test_model(
            &hub,
            &session,
            store.worker_generation(),
            "quota-choice",
            "fake-next",
            "quota-model",
            None,
            Some(8192),
        )
        .await;
        resolver
            .parked_selection_pending
            .store(true, Ordering::Release);
        let running = resolver.clone();
        let refresh = tokio::spawn(async move { running.refresh("initial-model", "{}").await });
        resolving.notified().await;
        if newer_rebind {
            commit_test_rebind(&hub, &session, store.worker_generation(), 99).await;
        } else {
            select_rotation_test_model(
                &hub,
                &session,
                store.worker_generation(),
                "newer-next",
                "fake",
                "next-model",
                None,
                Some(16384),
            )
            .await;
        }
        let expected = hub
            .session_metadata(&session)
            .await
            .expect("metadata")
            .expect("typed");
        release.notify_one();
        let target = refresh
            .await
            .expect("join")
            .expect("refresh")
            .expect("target");
        let pair = hub
            .run_output_pair(&session, &run)
            .await
            .expect("pair")
            .expect("active");
        let saved = hub
            .session_metadata(&session)
            .await
            .expect("metadata")
            .expect("typed");
        assert_eq!(
            saved, expected,
            "publication never overwrites a newer selection"
        );
        let mut restored = saved.clone();
        pair.restore_route(&mut restored).expect("route");
        if newer_rebind {
            assert_eq!(pair.provider, "fake");
            assert_eq!(pair.model, "initial-model");
            assert_eq!(restored.account_alias.as_deref(), Some("selected-account"));
            assert_eq!(restored.provider_rebind_id, expected.provider_rebind_id);
        } else {
            assert_eq!(pair.provider, "fake-next");
            assert_eq!(pair.model, "quota-model");
            assert_eq!(pair.max_tokens, 4096);
            assert_eq!(restored.resolved_route_alias.as_deref(), Some("quota-C"));
            assert_ne!(
                restored.selection_epoch, saved.selection_epoch,
                "run-only epoch cannot borrow next-turn authority"
            );
        }
        drop(target);
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

fn restart_checkpoint_payloads(partial: bool) -> Vec<EventPayload> {
    use haider_protocol::error::{ErrorAction, ErrorPresentation, ErrorScope};
    use haider_protocol::menu::{ErrorRecoveryCardKind, Menu, MenuKind, MenuOption, MenuScope};
    let presentation = ErrorPresentation::new(
        "synthetic-partial",
        "Interrupted fixture",
        "Synthetic retained output",
        ErrorScope::Turn,
        [ErrorAction::ContinuePartial],
    );
    let item_id = haider_protocol::ids::ItemId::new("restart-checkpoint-item");
    let menu = Menu {
        id: haider_protocol::ids::MenuId::new("restart-checkpoint-menu"),
        kind: if partial {
            MenuKind::ErrorRecovery {
                card: ErrorRecoveryCardKind::PartialStream,
                presentation: presentation.clone(),
                option_actions: vec![ErrorAction::ContinuePartial],
                provider: Some("fake-next".into()),
                account: None,
                source_run: None,
                source_item: Some(item_id.clone()),
            }
        } else {
            MenuKind::Question
        },
        title: "Continue?".into(),
        body: Vec::new(),
        options: vec![MenuOption {
            key: if partial {
                "continue_partial"
            } else {
                "continue"
            }
            .into(),
            label: "Continue".into(),
            detail: None,
            decision: None,
        }],
        blocking: true,
        scope: MenuScope::Session,
        origin: if partial {
            "partial_stream"
        } else {
            "request_input"
        }
        .into(),
        ttl_ms: None,
        timeout_option: None,
    };
    let item = if partial {
        ItemEvent::Completed {
            item_id,
            item: TurnItem::IncompleteAgentMessage {
                text: "retained stream prefix".into(),
                interruption: presentation,
            },
        }
    } else {
        ItemEvent::Started {
            item_id,
            item: TurnItem::ToolCall {
                call_id: "restart-input".into(),
                name: "request_input".into(),
                args: serde_json::json!({}),
                status: haider_protocol::item::ToolStatus::InProgress,
                activity: None,
            },
        }
    };
    let mut payloads = vec![EventPayload::Item(item)];
    if !partial {
        payloads.push(EventPayload::Item(ItemEvent::Delta {
            item_id: haider_protocol::ids::ItemId::new("restart-checkpoint-item"),
            delta: haider_protocol::item::ItemDelta::ToolArgs {
                fragment:
                    serde_json::json!({"kind":"question","title":"Continue?","default":"Continue"})
                        .to_string(),
            },
        }));
    }
    payloads.extend([
        EventPayload::MenuOpened(menu.clone()),
        EventPayload::RunState(RunState::InputRequired { menu: menu.id }),
    ]);
    payloads
}

async fn configure_legacy_headless(
    store: &haider_core::SqliteStoreHandle,
    hub: &SessionHub,
    session: &SessionId,
    run: &RunId,
) {
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("legacy headless lease");
    let mut spec = rebound_recovery_headless_spec();
    spec.max_output_tokens = 4096;
    let mut envelopes = [supervisor_raw_envelope(
        &lease,
        &DeviceId::new("legacy-headless"),
        None,
        Some(run.clone()),
        EventId::new("legacy-headless-config"),
        HeadlessRunEventPayload::HeadlessRunConfigured(spec)
            .to_payload_value()
            .expect("legacy headless configuration"),
    )];
    haider_core::StoreHandle::append(store, &mut envelopes)
        .await
        .expect("legacy headless configuration without an admission pin");
}

#[tokio::test]
async fn astra_r7_legacy_active_receipt_keeps_quota_derived_budget() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    use haider_protocol::output_budget::{SessionOutputBudgetSourceV1, SessionOutputBudgetV1};
    let mut budgets = Vec::new();
    for (mode, legacy_headless) in [
        (BoundaryMode::Native, false),
        (BoundaryMode::Headless, false),
        (BoundaryMode::Legacy, false),
        (BoundaryMode::Legacy, true),
    ] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let session = SessionId::new("legacy-quota-active-receipt");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &session).await;
        start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
        if legacy_headless {
            configure_legacy_headless(&store, &hub, &session, &run).await;
        }
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("lease");
        let metadata = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            Arc::new(RecordingRebindFactory {
                alternate: Some("quota-C".into()),
                ..Default::default()
            }),
            metadata,
            WebCapabilityDegrade::default(),
        );
        resolver
            .parked_selection_pending
            .store(true, Ordering::Release);
        let first = resolver
            .refresh("initial-model", "{}")
            .await
            .expect("quota refresh")
            .expect("target");
        assert_eq!(first.max_tokens, 4096);
        // A pre-fix peer re-derived the active record from the new route's
        // catalog ceiling. Its explicit route remains admitted; its derived
        // budget cannot replace the earlier quota-owned ceiling.
        hub.rebind_session_provider(haider_store::SessionProviderRebindCommand {
            command_id: "legacy-active-receipt".into(),
            request_digest: "legacy-active-receipt".into(),
            request_json: "{}".into(),
            session_id: session.clone(),
            worker_generation: store.worker_generation(),
            provider: "fake-next".into(),
            base_url: None,
            account: None,
            max_tokens: 16384,
            max_tokens_source: SessionOutputBudgetSourceV1::Derived,
            clamped: None,
            active_output_budget: Some(haider_protocol::session::ActiveRunOutputBudgetV1 {
                model_catalog_key: None,
                run_id: run.clone(),
                model: "initial-model".into(),
                budget: SessionOutputBudgetV1 {
                    max_tokens: 16384,
                    source: SessionOutputBudgetSourceV1::Derived,
                    clamped: None,
                },
            }),
            event_id: EventId::new("legacy-active-receipt"),
            device_id: DeviceId::new("legacy-active-receipt"),
        })
        .await
        .expect("admitted legacy receipt");
        let second = resolver
            .refresh("initial-model", "{}")
            .await
            .expect("second refresh")
            .expect("target");
        let pair = hub
            .run_output_pair(&session, &run)
            .await
            .expect("pair")
            .expect("active");
        let saved = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        assert_eq!(
            saved.max_tokens, 16384,
            "next-turn derivation remains intact"
        );
        println!(
            "R7-LEGACY-ACTIVE mode={mode:?} legacy_headless={legacy_headless} pair={} target={}",
            pair.max_tokens, second.max_tokens
        );
        budgets.push((
            format!("{mode:?}/legacy-headless={legacy_headless}"),
            pair.max_tokens,
            second.max_tokens,
        ));
        drop(first);
        drop(second);
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
    assert!(
        budgets
            .iter()
            .all(|(_, pair, target)| *pair == 4096 && *target == 4096),
        "legacy active receipts must retain the quota-owned derived budget: {budgets:?}"
    );
}

#[tokio::test]
async fn astra_r7_quota_budget_survives_a_legacy_current_model_mismatch() {
    use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
    let mut results = Vec::new();
    for (mode, legacy_headless) in [
        (BoundaryMode::Native, false),
        (BoundaryMode::Headless, false),
        (BoundaryMode::Legacy, false),
        (BoundaryMode::Legacy, true),
    ] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let session = SessionId::new("legacy-current-model-budget");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &session).await;
        start_ordering_run(&hub, &session, store.worker_generation(), mode).await;
        if legacy_headless {
            configure_legacy_headless(&store, &hub, &session, &run).await;
        }
        let lease = hub
            .acquire_worker_lease(session.clone())
            .await
            .expect("lease");
        let metadata = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            Arc::new(RecordingRebindFactory::default()),
            metadata,
            WebCapabilityDegrade::default(),
        );
        super::quota_wait_choice_tests::park(&lease, "initial-model", "weekly", 1).await;
        select_rotation_test_model(
            &hub,
            &session,
            store.worker_generation(),
            "quota-choice",
            "fake-next",
            "quota-model",
            None,
            Some(16384),
        )
        .await;
        resolver
            .parked_selection_pending
            .store(true, Ordering::Release);
        let target = resolver
            .refresh("legacy-promoted-model", "{}")
            .await
            .expect("quota refresh")
            .expect("target");
        let pair = hub
            .run_output_pair(&session, &run)
            .await
            .expect("pair")
            .expect("active");
        println!(
            "R7-LEGACY-MODEL mode={mode:?} legacy_headless={legacy_headless} target={} durable={}",
            target.max_tokens, pair.max_tokens
        );
        results.push((
            format!("{mode:?}/legacy-headless={legacy_headless}"),
            target.max_tokens,
            pair.max_tokens,
        ));
        assert_eq!(
            lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed")
                .max_tokens,
            16384,
            "newer next-turn budget stays selected"
        );
        drop(target);
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
    assert!(
        results
            .iter()
            .all(|(_, target, pair)| *target == 4096 && *pair == 4096),
        "a legacy model mismatch cannot donate next-turn intent at a quota boundary: {results:?}"
    );
}
