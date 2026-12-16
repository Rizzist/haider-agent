#![allow(clippy::expect_used)]
use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
use super::tests::{
    RecordingRebindFactory, create_rebind_test_session, select_rotation_test_model,
};
use super::*;
use haider_core::ProviderRebindResolver as _;
use haider_protocol::state::{
    LimitResetSource, RunParkedV1, RunResumeCauseV1, RunResumedV1, WaitReason,
};

static FIXTURE_EVENT_ID: AtomicU64 = AtomicU64::new(0);

fn fixture_events(prefix: &str) -> EventIdGenerator {
    EventIdGenerator::new(format!(
        "{prefix}-{}",
        FIXTURE_EVENT_ID.fetch_add(1, Ordering::Relaxed)
    ))
}

pub(crate) async fn park(lease: &HubStoreHandle, model: &str, window: &str, ordinal: u64) {
    let parked = RunParkedV1 {
        until_ms: Some(0),
        window: window.into(),
        provider: "fake".into(),
        account: "active-account".into(),
        model: Some(model.into()),
        source: LimitResetSource::BodyTyped,
        credit_offer: false,
    };
    append_payloads(
        lease,
        &DeviceId::new("quota-choice"),
        &RunId::new("rebind-test-run"),
        None,
        &fixture_events(&format!("quota-park-{ordinal}")),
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
    .expect("park run");
}

pub(crate) async fn resume(lease: &HubStoreHandle) {
    append_payloads(
        lease,
        &DeviceId::new("quota-choice"),
        &RunId::new("rebind-test-run"),
        None,
        &fixture_events("quota-resume"),
        vec![
            EventPayload::RunResumed(RunResumedV1 {
                cause: RunResumeCauseV1::Switch,
                until_ms: Some(0),
                window: "weekly".into(),
                source: LimitResetSource::BodyTyped,
                provider: "fake".into(),
                account: "active-account".into(),
            }),
            EventPayload::RunState(RunState::Thinking),
        ],
    )
    .await
    .expect("resume run");
}

#[tokio::test]
async fn ordinary_choice_before_a_quota_wait_stays_next_turn_in_every_launch_mode() {
    let mut count = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for (provider, model, window) in [
            ("fake-next", "next-model", "weekly"),
            ("fake", "claude-opus-4", "weekly_opus"),
            ("fake", "claude-sonnet-4", "weekly_opus"),
            ("fake", "initial-model", "weekly"),
        ] {
            for restart in [false, true] {
                for cycle in [1, 2] {
                    let root = tempfile::tempdir().expect("profile");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("hub");
                    let sid = SessionId::new("prewait-choice");
                    let run = RunId::new("rebind-test-run");
                    create_rebind_test_session(&hub, &sid).await;
                    start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let initial = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    if cycle == 2 {
                        park(&lease, "initial-model", "weekly", 0).await;
                        lease
                            .commit_quota_resolved_route(
                                &run,
                                &initial,
                                Some("active-account"),
                                0,
                                4096,
                            )
                            .await
                            .expect("prior quota admission");
                        resume(&lease).await;
                    }
                    select_rotation_test_model(
                        &hub,
                        &sid,
                        store.worker_generation(),
                        "ordinary",
                        provider,
                        model,
                        None,
                        Some(24000),
                    )
                    .await;
                    park(&lease, "initial-model", window, cycle).await;
                    let resolver = DaemonProviderRebindResolver::new(
                        lease.clone(),
                        run.clone(),
                        Arc::new(RecordingRebindFactory::default()),
                        initial.clone(),
                        WebCapabilityDegrade::default(),
                    );
                    assert!(
                        !resolver
                            .parked_selection_changed("initial-model", None, window)
                            .await
                            .expect("selection"),
                        "ordinary pre-wait choice mode={mode:?} provider={provider} window={window}"
                    );
                    assert!(!resolver.parked_selection_pending.load(Ordering::Acquire));
                    drop(resolver);
                    drop(lease);
                    let (store, hub) = if restart {
                        hub.shutdown().await.expect("shutdown");
                        store.close().await.expect("close");
                        crate::session_hub::open_retention_test_hub(root.path())
                            .await
                            .expect("restart")
                    } else {
                        (store, hub)
                    };
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let mut metadata = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    budget_recovered_quota_selection(&lease, &run, &mut metadata)
                        .await
                        .expect("recover quota choice");
                    assert_eq!(
                        (
                            metadata.provider.as_str(),
                            metadata.model.as_str(),
                            metadata.max_tokens
                        ),
                        ("fake", "initial-model", 4096)
                    );
                    let selection = (
                        "fake".into(),
                        "active-account".into(),
                        Some("initial-model".into()),
                        window.into(),
                        false,
                    );
                    assert!(
                        crate::worker::worker_limit_wait_tests::resume_quota_choice_test(
                            &lease, &run, &selection
                        )
                        .await
                    );
                    let pair = hub
                        .run_output_pair(&sid, &run)
                        .await
                        .expect("pair")
                        .expect("active");
                    assert_eq!(
                        (pair.provider.as_str(), pair.model.as_str(), pair.max_tokens),
                        ("fake", "initial-model", 4096)
                    );
                    let next = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    assert_eq!(
                        (next.provider.as_str(), next.model.as_str(), next.max_tokens),
                        (provider, model, 24000)
                    );
                    count += 1;
                    drop(lease);
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                }
            }
        }
    }
    assert_eq!(count, 48);
    println!("QUOTA-NEXT-TURN rows={count}");
}

#[tokio::test]
async fn checked_quota_choice_survives_resume_next_turn_choice_and_restart_before_refresh() {
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for provider in ["fake", "fake-next"] {
            for stage in ["checked", "resumed", "refreshed"] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                let sid = SessionId::new("checked-quota-choice");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &sid).await;
                start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let initial = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                hub.bind_lockdown_turn(
                    &sid,
                    &run,
                    "fake",
                    crate::auto_hermetic::ProviderLockdownPolicy::Full,
                )
                .expect("bind");
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory {
                        alternate: Some("quota-served".into()),
                        ..Default::default()
                    }),
                    initial,
                    WebCapabilityDegrade::default(),
                );
                park(&lease, "initial-model", "weekly", 1).await;
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "quota",
                    provider,
                    "quota-model",
                    None,
                    Some(24000),
                )
                .await;
                assert_eq!(
                    resolver
                        .parked_selection_changed("initial-model", None, "weekly")
                        .await
                        .expect("choice"),
                    provider != "fake"
                );
                assert!(resolver.parked_selection_pending.load(Ordering::Acquire));
                resolver
                    .revalidate_resume()
                    .await
                    .expect("check and durably adopt");
                if stage != "checked" {
                    resume(&lease).await;
                }
                select_rotation_test_model(
                    &hub,
                    &sid,
                    store.worker_generation(),
                    "ordinary-after-check",
                    "ordinary-next",
                    "next-model",
                    None,
                    Some(24000),
                )
                .await;
                if stage == "refreshed" {
                    let target = resolver
                        .refresh("initial-model", "{}")
                        .await
                        .expect("refresh")
                        .expect("target");
                    assert_eq!(target.provider_name, provider);
                    assert_eq!(target.model.as_deref(), Some("quota-model"));
                    assert_eq!(target.max_tokens, 4096);
                }
                drop(resolver);
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("restart");
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let mut restored = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                budget_recovered_quota_selection(&lease, &run, &mut restored)
                    .await
                    .expect("restore checked choice");
                assert_eq!(
                    (
                        restored.provider.as_str(),
                        restored.model.as_str(),
                        restored.max_tokens,
                        restored.resolved_route_alias.as_deref()
                    ),
                    (provider, "quota-model", 4096, Some("quota-served")),
                    "stage={stage} mode={mode:?}"
                );
                assert_eq!(
                    lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed")
                        .provider,
                    "ordinary-next"
                );
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
}

#[tokio::test]
async fn ordinary_choice_before_a_fallback_quota_wait_keeps_the_fallback_route() {
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for choice_before_fallback in [false, true] {
            for restart in [false, true] {
                let root = tempfile::tempdir().expect("profile");
                let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("hub");
                let sid = SessionId::new("fallback-prewait-choice");
                let run = RunId::new("rebind-test-run");
                create_rebind_test_session(&hub, &sid).await;
                start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let initial = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                let context = Arc::new(tokio::sync::Mutex::new(initial));
                if choice_before_fallback {
                    select_rotation_test_model(
                        &hub,
                        &sid,
                        store.worker_generation(),
                        "ordinary",
                        "next-provider",
                        "next-model",
                        None,
                        Some(24000),
                    )
                    .await;
                }
                let committer = DaemonProviderPairSwitchCommitter {
                    store: lease.clone(),
                    branch_id: None,
                    device_id: DeviceId::new("fallback"),
                    event_ids: Arc::new(EventIdGenerator::new("fallback")),
                    turn_selection: context.clone(),
                };
                haider_core::ProviderPairSwitchCommitter::commit(
                    &committer,
                    &haider_core::ProviderPairSwitch {
                        model_catalog_key: None,
                        output_budget: None,
                        run_id: run.clone(),
                        switch_ordinal: 0,
                        source_rebind_seq: 0,
                        target_account: "fallback-account".into(),
                        from_provider: "fake".into(),
                        from_model: "initial-model".into(),
                        to_provider: "fallback-provider".into(),
                        to_model: "fallback-model".into(),
                        cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                    },
                )
                .await
                .expect("fallback");
                if !choice_before_fallback {
                    select_rotation_test_model(
                        &hub,
                        &sid,
                        store.worker_generation(),
                        "ordinary",
                        "next-provider",
                        "next-model",
                        None,
                        Some(24000),
                    )
                    .await;
                }
                park(&lease, "fallback-model", "weekly", 1).await;
                let resolver = DaemonProviderRebindResolver::new(
                    lease.clone(),
                    run.clone(),
                    Arc::new(RecordingRebindFactory::default()),
                    context.lock().await.clone(),
                    WebCapabilityDegrade::default(),
                )
                .with_turn_selection(context.clone());
                assert!(
                    !resolver
                        .parked_selection_changed(
                            "fallback-model",
                            Some(&haider_protocol::ids::CredentialAlias::new(
                                "fallback-account"
                            )),
                            "weekly"
                        )
                        .await
                        .expect("choice")
                );
                drop(resolver);
                drop(committer);
                drop(lease);
                let (store, hub) = if restart {
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                    crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("restart")
                } else {
                    (store, hub)
                };
                let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                let mut metadata = lease
                    .session_metadata()
                    .await
                    .expect("metadata")
                    .expect("typed");
                budget_recovered_quota_selection(&lease, &run, &mut metadata)
                    .await
                    .expect("quota route");
                assert_eq!(
                    (
                        metadata.provider.as_str(),
                        metadata.model.as_str(),
                        metadata.max_tokens
                    ),
                    ("fallback-provider", "fallback-model", 4096)
                );
                assert_eq!(
                    lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed")
                        .provider,
                    "next-provider"
                );
                drop(lease);
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
            }
        }
    }
}

#[tokio::test]
async fn a_newer_explicit_provider_switch_replaces_the_checked_quota_route() {
    use super::automatic_switch_rebind_tests::ordering_rebind;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let sid = SessionId::new("checked-quota-newer-rebind");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &sid).await;
        start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        let initial = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        let resolver = DaemonProviderRebindResolver::new(
            lease.clone(),
            run.clone(),
            Arc::new(RecordingRebindFactory::default()),
            initial,
            WebCapabilityDegrade::default(),
        );
        park(&lease, "initial-model", "weekly", 1).await;
        select_rotation_test_model(
            &hub,
            &sid,
            store.worker_generation(),
            "quota",
            "quota-provider",
            "quota-model",
            None,
            Some(24000),
        )
        .await;
        assert!(
            resolver
                .parked_selection_changed("initial-model", None, "weekly")
                .await
                .expect("choice")
        );
        resolver
            .revalidate_resume()
            .await
            .expect("checked quota choice");
        resume(&lease).await;
        ordering_rebind(
            &hub,
            &sid,
            store.worker_generation(),
            1,
            "explicit-provider",
            "reset",
        )
        .await;
        select_rotation_test_model(
            &hub,
            &sid,
            store.worker_generation(),
            "next",
            "ordinary-provider",
            "next-model",
            None,
            Some(24000),
        )
        .await;
        let target = resolver
            .refresh("initial-model", "{}")
            .await
            .expect("refresh")
            .expect("target");
        assert_eq!(
            (
                target.provider_name.as_str(),
                target.model.as_deref(),
                target.max_tokens
            ),
            ("explicit-provider", Some("quota-model"), 4096)
        );
        let pair = hub
            .run_output_pair(&sid, &run)
            .await
            .expect("pair")
            .expect("active");
        assert_eq!(
            (pair.provider.as_str(), pair.model.as_str()),
            ("explicit-provider", "quota-model")
        );
        assert_eq!(
            lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed")
                .provider,
            "ordinary-provider"
        );
        drop(target);
        drop(resolver);
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn pre_wait_choice_keeps_the_active_public_alias_catalog_and_served_account() {
    use super::tests::create_rebind_test_session_with_model;
    for mode in [BoundaryMode::Native, BoundaryMode::Legacy] {
        for restart in [false, true] {
            let root = tempfile::tempdir().expect("profile");
            let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                .await
                .expect("hub");
            let sid = SessionId::new("quota-alias-owner");
            let run = RunId::new("rebind-test-run");
            create_rebind_test_session_with_model(
                &hub,
                &sid,
                "PUBLIC_ALIAS",
                Some("claude-opus-4"),
                Some("active-catalog"),
            )
            .await;
            start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
            let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
            let initial = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            lease
                .commit_turn_resolved_route(&run, &initial, Some("active-served"))
                .await
                .expect("served route");
            select_rotation_test_model(
                &hub,
                &sid,
                store.worker_generation(),
                "next",
                "fake",
                "claude-sonnet-4",
                None,
                Some(24000),
            )
            .await;
            park(&lease, "claude-opus-4", "weekly_opus", 1).await;
            drop(lease);
            let (store, hub) = if restart {
                hub.shutdown().await.expect("shutdown");
                store.close().await.expect("close");
                crate::session_hub::open_retention_test_hub(root.path())
                    .await
                    .expect("restart")
            } else {
                (store, hub)
            };
            let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
            let mut metadata = lease
                .session_metadata()
                .await
                .expect("metadata")
                .expect("typed");
            budget_recovered_quota_selection(&lease, &run, &mut metadata)
                .await
                .expect("quota route");
            assert_eq!(
                (
                    metadata.model.as_str(),
                    metadata.model_coordinate(),
                    metadata.model_catalog_key.as_deref(),
                    metadata.resolved_route_alias.as_deref(),
                    metadata.max_tokens
                ),
                (
                    "PUBLIC_ALIAS",
                    "claude-opus-4",
                    Some("active-catalog"),
                    Some("active-served"),
                    4096
                )
            );
            let resolver = DaemonProviderRebindResolver::new(
                lease.clone(),
                run,
                Arc::new(RecordingRebindFactory::default()),
                metadata,
                WebCapabilityDegrade::default(),
            );
            assert!(
                !resolver
                    .parked_selection_changed("claude-opus-4", None, "weekly_opus")
                    .await
                    .expect("unchanged coordinate")
            );
            select_rotation_test_model(
                &hub,
                &sid,
                store.worker_generation(),
                "parked",
                "fake",
                "claude-sonnet-4",
                None,
                Some(24000),
            )
            .await;
            assert!(
                resolver
                    .parked_selection_changed("claude-opus-4", None, "weekly_opus")
                    .await
                    .expect("parked choice outside window")
            );
            drop(resolver);
            drop(lease);
            hub.shutdown().await.expect("shutdown");
            store.close().await.expect("close");
        }
    }
}

#[tokio::test]
async fn older_quota_choices_use_their_historical_route_witness() {
    for (parked_choice, tagged) in [(false, false), (true, false), (true, true)] {
        let root = tempfile::tempdir().expect("profile");
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("hub");
        let sid = SessionId::new("older-quota-choice");
        let run = RunId::new("rebind-test-run");
        create_rebind_test_session(&hub, &sid).await;
        start_ordering_run(&hub, &sid, store.worker_generation(), BoundaryMode::Legacy).await;
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        if parked_choice {
            park(&lease, "initial-model", "weekly", 1).await;
        }
        select_rotation_test_model(
            &hub,
            &sid,
            store.worker_generation(),
            "older-choice",
            "quota-provider",
            "quota-model",
            None,
            Some(24000),
        )
        .await;
        if !parked_choice {
            park(&lease, "initial-model", "weekly", 1).await;
        }
        let events = haider_core::StoreHandle::read(&lease, &sid, 0, 256)
            .await
            .expect("journal");
        let selected = events
            .into_iter()
            .find(|event| {
                haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                    .is_some_and(|selected| !selected.route_only)
            })
            .expect("choice fact");
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
        let connection =
            rusqlite::Connection::open(root.path().join("store.sqlite")).expect("owned profile");
        let triggers = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='trigger' AND tbl_name='events'")
            .expect("triggers")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("names")
            .collect::<Result<Vec<_>, _>>()
            .expect("triggers");
        for name in triggers {
            connection
                .execute_batch(&format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")))
                .expect("owned fixture trigger");
        }
        let mut event = serde_json::to_value(&selected).expect("event");
        assert!(
            event["payload"]
                .as_object_mut()
                .expect("choice")
                .remove("route_snapshot")
                .is_some()
        );
        if !tagged {
            event["payload"]
                .as_object_mut()
                .expect("choice")
                .remove("quota_wait");
        }
        connection
            .execute(
                "UPDATE events SET envelope_json=?1 WHERE session_id=?2 AND seq=?3",
                rusqlite::params![
                    serde_json::to_string(&event).expect("older event"),
                    sid.as_str(),
                    i64::try_from(selected.seq).expect("seq")
                ],
            )
            .expect("older fact shape");
        drop(connection);
        let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
            .await
            .expect("restart");
        let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
        let mut metadata = lease
            .session_metadata()
            .await
            .expect("metadata")
            .expect("typed");
        budget_recovered_quota_selection(&lease, &run, &mut metadata)
            .await
            .expect("historical choice");
        assert_eq!(
            (
                metadata.provider.as_str(),
                metadata.model.as_str(),
                metadata.max_tokens
            ),
            if parked_choice && tagged {
                ("quota-provider", "quota-model", 4096)
            } else {
                ("fake", "initial-model", 4096)
            }
        );
        drop(lease);
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
    }
}
