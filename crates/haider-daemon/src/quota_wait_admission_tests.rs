#![allow(clippy::expect_used)]
use super::automatic_switch_rebind_tests::{BoundaryMode, start_ordering_run};
use super::quota_wait_choice_tests::park;
use super::tests::{
    RecordingRebindFactory, create_rebind_test_session, create_unbound_rebind_test_session,
    select_rotation_test_model,
};
use super::*;
use haider_core::ProviderRebindResolver as _;

struct AdmissionFactory(bool);

#[async_trait]
impl ProviderFactory for AdmissionFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let mut resolved = RecordingRebindFactory::default()
            .resolve_for_turn(metadata)
            .await?;
        resolved.account_alias = Some("alternate-account".into());
        if self.0 {
            resolved.provider_name = "unexpected-provider".into();
        }
        Ok(resolved)
    }
}

#[tokio::test]
async fn quota_admission_refuses_wrong_provider_or_missing_binding_before_durable_write() {
    let mut count = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for refusal in ["wrong-provider", "missing-binding", "frozen-policy"] {
            for restart in [false, true] {
                // Recovery already owns a durable authority restoration path.
                // The new live admission must retain refresh's stricter guard.
                if restart && refusal == "missing-binding" {
                    continue;
                }
                for choice in [false, true] {
                    let root = tempfile::tempdir().expect("profile");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
                        .await
                        .expect("hub");
                    let sid = SessionId::new("quota-admission-refusal");
                    let run = RunId::new("rebind-test-run");
                    if refusal == "missing-binding" {
                        create_unbound_rebind_test_session(&hub, &sid, "initial-model", None, None)
                            .await;
                    } else {
                        create_rebind_test_session(&hub, &sid).await;
                    }
                    start_ordering_run(&hub, &sid, store.worker_generation(), mode).await;
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let initial = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    park(&lease, "initial-model", "weekly", 0).await;
                    if choice {
                        select_rotation_test_model(
                            &hub,
                            &sid,
                            store.worker_generation(),
                            "quota-choice",
                            "fake-next",
                            "quota-model",
                            None,
                            None,
                        )
                        .await;
                    }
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
                    if refusal == "frozen-policy" {
                        hub.bind_lockdown_turn(
                            &sid,
                            &run,
                            "fake",
                            crate::auto_hermetic::ProviderLockdownPolicy::Full,
                        )
                        .expect("frozen policy");
                        hub.activate_lockdown_turn(&sid, &run)
                            .expect("active policy");
                        let profiles = ["fake", "fake-next"].into_iter().map(|provider| {
                            serde_json::from_value(serde_json::json!({
                                "provider": provider, "api_family":"openai_chat_completions",
                                "availability":"available", "enabled":true, "trust":"lockdown",
                                "models":["initial-model", "quota-model"], "default_model":"initial-model",
                                "model_details":(["initial-model", "quota-model"].into_iter().map(|model|serde_json::json!({
                                    "name":model,"context_window":1048576,"max_output_tokens":32768,
                                    "max_output_tokens_source":"declared"
                                })).collect::<Vec<_>>())
                            })).expect("changed policy")
                        }).collect();
                        hub.install_accounts(crate::accounts::AccountsFacade {
                            login: None,
                            oauth: None,
                            snapshot: Arc::new(std::sync::Mutex::new(Vec::new())),
                            management: crate::accounts::ManagementSnapshot::with_declared_catalogs(
                                1,
                                Vec::new(),
                                profiles,
                            ),
                            vault_supported: false,
                            discovery_disabled: true,
                            device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(true),
                            sources: Arc::new(std::sync::Mutex::new(Vec::new())),
                            vault: None,
                        })
                        .expect("registry trust changed while parked");
                    }
                    let lease = hub.acquire_worker_lease(sid.clone()).await.expect("lease");
                    let before = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    let factory = Arc::new(AdmissionFactory(refusal == "wrong-provider"));
                    let result = if restart {
                        let selection = (
                            "fake".into(),
                            "active-account".into(),
                            Some("initial-model".into()),
                            "weekly".into(),
                            false,
                        );
                        let resumed = crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
                            &lease,
                            &run,
                            &selection,
                            factory.as_ref(),
                        )
                        .await;
                        match resumed {
                            Ok(false) if refusal == "frozen-policy" => {
                                // Recovery refuses this transition durably,
                                // then returns false so no request is sent.
                                let events = haider_core::StoreHandle::read(&lease, &sid, 0, 256)
                                    .await
                                    .expect("refusal journal");
                                assert!(events.iter().any(|event| event.run_id.as_ref()
                                    == Some(&run)
                                    && matches!(
                                        event.payload.decode_event(),
                                        Ok(EventPayload::RunState(RunState::Errored))
                                    )));
                                let error = events
                                    .iter()
                                    .filter(|event| event.run_id.as_ref() == Some(&run))
                                    .find_map(|event| match event.payload.decode_event() {
                                        Ok(EventPayload::RunFailed {
                                            code,
                                            message,
                                            retryable,
                                            ..
                                        }) => Some(HaiderError::new(code, message, retryable)),
                                        _ => None,
                                    })
                                    .expect("persisted refusal reason");
                                Err(error)
                            }
                            other => other.map(|_| ()),
                        }
                    } else {
                        let resolver = DaemonProviderRebindResolver::new(
                            lease.clone(),
                            run.clone(),
                            factory,
                            initial,
                            WebCapabilityDegrade::default(),
                        );
                        if choice {
                            assert!(
                                resolver
                                    .parked_selection_changed("initial-model", None, "weekly")
                                    .await
                                    .expect("quota choice")
                            );
                        } else {
                            resolver
                                .record_usage_park(
                                    &haider_protocol::ids::CredentialAlias::new("active-account"),
                                    &haider_provider::UsageLimitInfo {
                                        window: "weekly".into(),
                                        resets_at_ms: Some(0),
                                        source: haider_provider::UsageLimitSource::BodyTyped,
                                        credit_offer: false,
                                    },
                                    None,
                                )
                                .await
                                .expect("park account");
                            resolver
                                .parked_selection_pending
                                .store(true, Ordering::Release);
                            resolver
                                .parked_alternate_pending
                                .store(true, Ordering::Release);
                        }
                        resolver.revalidate_resume().await
                    };
                    assert!(
                        result.is_err(),
                        "refuse before quota admission mode={mode:?} refusal={refusal} restart={restart} choice={choice} policy={:?} frozen={:?}",
                        hub.provider_lockdown_policy_for_active(
                            if choice { "fake-next" } else { "fake" },
                            false
                        )
                        .expect("policy"),
                        hub.bound_session_lockdown(&sid).expect("frozen")
                    );
                    let error = result.expect_err("refused admission");
                    assert_eq!(
                        error.code,
                        if refusal == "wrong-provider" {
                            ErrorCode::ProviderError
                        } else if refusal == "frozen-policy" {
                            ErrorCode::PermissionDenied
                        } else {
                            ErrorCode::Busy
                        }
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
                    assert!(
                        !pair.quota_budget_owned,
                        "refused quota route was durably adopted"
                    );
                    let after = lease
                        .session_metadata()
                        .await
                        .expect("metadata")
                        .expect("typed");
                    assert_eq!(
                        serde_json::to_value(before).expect("before"),
                        serde_json::to_value(after).expect("after")
                    );
                    count += 1;
                    drop(lease);
                    hub.shutdown().await.expect("shutdown");
                    store.close().await.expect("close");
                }
            }
        }
    }
    assert_eq!(count, 30);
    println!("QUOTA-ADMISSION-REFUSAL rows={count}");
}
