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
        for refusal in ["wrong-provider", "missing-binding"] {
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
                        crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
                            &lease,
                            &run,
                            &selection,
                            factory.as_ref(),
                        )
                        .await
                        .map(|_| ())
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
                    let error = result.expect_err("refuse before quota admission");
                    assert_eq!(
                        error.code,
                        if refusal == "wrong-provider" {
                            ErrorCode::ProviderError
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
    assert_eq!(count, 18);
    println!("QUOTA-ADMISSION-REFUSAL rows={count}");
}
