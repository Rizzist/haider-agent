#![allow(clippy::expect_used)]
//! Current account facts at the resume, cache and durable-read boundaries.
use super::*;
use crate::session_hub::HubStoreHandle;
use crate::worker::provider_rebind::automatic_switch_rebind_tests::BoundaryMode;
use crate::worker::provider_rebind::quota_choice_admission_tests::{
    astra_park_owned, astra_start_owned, quota_catalog_resolver,
};
use haider_core::ProviderRebindResolver as _;
use haider_protocol::ids::RunId;
use haider_protocol::session::SessionMetadataV1;
use std::future::Future;

#[derive(Debug, Clone, Copy)]
enum Update {
    Smaller,
    Context,
    Grow,
    Same,
    Missing,
    Hidden,
    Rejected,
    Unsupported,
}
impl Update {
    fn catalog(self) -> Result<DiscoveredCatalog, CatalogError> {
        let mut next = catalog(match self {
            Self::Smaller => 128,
            Self::Grow => 16384,
            _ => 8192,
        });
        match self {
            Self::Context => next.models[0].context_window = Some(256),
            Self::Missing => next.models[0].slug = "another-model".into(),
            Self::Hidden => next.models[0].visible = false,
            Self::Rejected => return Err(CatalogError::Unauthorized),
            Self::Unsupported => {
                return Err(CatalogError::Unsupported {
                    reason: "synthetic listing unavailable".into(),
                });
            }
            _ => {}
        }
        Ok(next)
    }
    fn expected(self) -> Option<u64> {
        match self {
            Self::Smaller | Self::Context => Some(128),
            Self::Grow | Self::Same => Some(4096),
            _ => None,
        }
    }
}

async fn fixture(
    update: Update,
    foreign: bool,
    publish_a: bool,
) -> (Fixture, HubStoreHandle, SessionMetadataV1) {
    let mut results = vec![Ok(catalog(16384)), Ok(catalog(8192))];
    if publish_a {
        results.push(Ok(catalog(16384)));
    }
    results.push(update.catalog());
    let mut f = Fixture::new(results, None, foreign).await;
    f.publish_a().await;
    astra_start_owned(
        &f.hub,
        &f.session,
        f.store.worker_generation(),
        BoundaryMode::Native,
    )
    .await;
    let lease = f
        .hub
        .acquire_worker_lease(f.session.clone())
        .await
        .expect("lease");
    let initial = f
        .hub
        .session_metadata(&f.session)
        .await
        .expect("read")
        .expect("metadata");
    astra_park_owned(
        &lease,
        if foreign {
            OPENAI_PROVIDER_NAME
        } else {
            PROVIDER
        },
        INITIAL_MODEL,
        "b",
    )
    .await;
    let policy = f
        .hub
        .provider_lockdown_policy_for_active(&initial.provider, false)
        .expect("policy");
    f.hub
        .bind_lockdown_turn(
            &f.session,
            &RunId::new("rebind-test-run"),
            &initial.provider,
            policy,
        )
        .expect("frozen policy");
    let request = f.selection(foreign, None);
    assert!(matches!(
        f.admit(request).await,
        ResponseBody::SessionSelectModel { .. }
    ));
    if publish_a {
        f.publish_a().await;
    }
    (f, lease, initial)
}

async fn publish_b(f: &Fixture) {
    let refresh = f.begin_refresh_for("b").await;
    f.discoverer.release.notify_one();
    let _ = refresh.await.expect("actor completion");
}

fn pair_state(
    pair: &crate::session_hub::ActiveRunOutputPairSnapshot,
    initial: &SessionMetadataV1,
) -> serde_json::Value {
    let mut metadata = initial.clone();
    pair.restore_metadata(&mut metadata).expect("durable route");
    serde_json::json!({"metadata": metadata, "ceiling": pair.budget_ceiling(), "quota_budget_owned": pair.quota_budget_owned, "quota_resume_pending": pair.quota_resume_pending, "latest_rebind_seq": pair.latest_rebind_seq})
}

async fn check_case(
    update: Update,
    foreign: bool,
    publish_a: bool,
    alternate: bool,
    cached: bool,
    recovery: bool,
) {
    let (f, lease, initial) = fixture(update, foreign, publish_a).await;
    let before = f
        .hub
        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
        .await
        .expect("read")
        .expect("pair");
    let mut before_update = pair_state(&before, &initial);
    let result = if cached {
        let resolver =
            quota_catalog_resolver(lease.clone(), initial.clone(), None, alternate).await;
        resolver
            .revalidate_resume()
            .await
            .expect("initial current facts");
        let adopted = f
            .hub
            .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
            .await
            .expect("read")
            .expect("adopted pair");
        before_update = pair_state(&adopted, &initial);
        publish_b(&f).await;
        resolver
            .refresh(&initial.model, "{}")
            .await
            .map(|target| target.expect("dispatch").max_tokens)
    } else {
        let resolving = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let work = if recovery {
            let lease = lease.clone();
            let initial = initial.clone();
            let resolving = resolving.clone();
            let release = release.clone();
            tokio::spawn(async move {
                crate::worker::provider_rebind::quota_choice_admission_tests::astra_r13_resume_paused(lease, initial, true, resolving, release).await
            })
        } else {
            let resolver = quota_catalog_resolver(
                lease.clone(),
                initial.clone(),
                Some((resolving.clone(), release.clone())),
                alternate,
            )
            .await;
            let adopted_lease = lease.clone();
            let dispatch_model = initial.model.clone();
            tokio::spawn(async move {
                resolver.revalidate_resume().await?;
                let adopted = adopted_lease
                    .hub()
                    .run_output_pair(adopted_lease.session_id(), &RunId::new("rebind-test-run"))
                    .await?
                    .expect("adopted pair");
                assert_eq!(
                    Some(adopted.max_tokens),
                    update.expected(),
                    "budget at adoption uses current account facts"
                );
                resolver
                    .refresh(&dispatch_model, "{}")
                    .await
                    .map(|target| target.expect("dispatch").max_tokens)
            })
        };
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, resolving.notified())
            .await
            .expect("factory resolution boundary");
        publish_b(&f).await;
        release.notify_one();
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, work)
            .await
            .expect("bounded resume")
            .expect("task")
    };
    let after = f
        .hub
        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
        .await
        .expect("read")
        .expect("pair");
    match update.expected() {
        Some(expected) => {
            assert_eq!(
                result.expect("valid current facts"),
                expected,
                "{update:?} cached={cached} foreign={foreign} alternate={alternate}"
            );
            assert_eq!(
                after.max_tokens, expected,
                "durable budget matches dispatch"
            );
        }
        None => {
            let error = result.expect_err("current account catalog must refuse");
            assert!(
                error.message.contains("catalog"),
                "clear catalog refusal: {error:?}"
            );
            assert_eq!(
                pair_state(&after, &initial),
                before_update,
                "refusal precedes durable adoption"
            );
        }
    }
    println!(
        "QUOTA-CURRENT {update:?} foreign={foreign} A={publish_a} alternate={alternate} cached={cached} recovery={recovery} pass"
    );
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn quota_catalog_removed_models_during_live_and_recovered_resolution() {
    for update in [
        Update::Missing,
        Update::Hidden,
        Update::Rejected,
        Update::Unsupported,
    ] {
        for recovery in [false, true] {
            for publish_a in [false, true] {
                check_case(update, false, publish_a, false, false, recovery).await;
            }
        }
    }
}

#[tokio::test]
async fn quota_catalog_cross_provider_and_alternate_resolution_use_current_facts() {
    for update in [
        Update::Smaller,
        Update::Context,
        Update::Grow,
        Update::Same,
        Update::Missing,
        Update::Unsupported,
    ] {
        for foreign in [false, true] {
            for alternate in [false, true] {
                check_case(update, foreign, false, alternate, false, false).await;
            }
        }
    }
}

#[tokio::test]
async fn quota_catalog_cached_dispatch_recalculates_budget_and_membership() {
    for update in [
        Update::Smaller,
        Update::Context,
        Update::Grow,
        Update::Same,
        Update::Missing,
        Update::Hidden,
        Update::Rejected,
        Update::Unsupported,
    ] {
        for foreign in [false, true] {
            for alternate in [false, true] {
                check_case(update, foreign, true, alternate, true, false).await;
            }
        }
    }
}

#[test]
fn quota_catalog_publication_during_provider_models_await_restarts_validation() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        for update in [Update::Smaller, Update::Grow] {
            let (f, lease, _) = fixture(update, false, true).await;
            let accounts = f.hub.accounts().expect("facade").expect("accounts");
            let old = accounts.management.read().expect("A snapshot");
            let mut metadata = f
                .hub
                .session_metadata(&f.session)
                .await
                .expect("read")
                .expect("metadata");
            publish_b(&f).await;
            let new = accounts.management.read().expect("new B snapshot");
            let key = new
                .catalog_key_for_account(PROVIDER, Some("b"))
                .expect("B cache key");
            let stale = catalog(if matches!(update, Update::Grow) {
                128
            } else {
                8192
            });
            f.store
                .put_provider_models(
                    key.into(),
                    serde_json::to_string(&stale.models).expect("stale cache"),
                    None,
                    1,
                )
                .await
                .expect("old cache read fixture");
            // Publish A's earlier summary at the same durable revision. This
            // also proves that content publication, not identity/revision, fences the read.
            accounts.management.publish(
                new.revision,
                old.descriptors,
                old.providers,
                old.catalog_owners,
                old.catalog_profiles,
            );
            let (entered, blocked) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                entered.send(()).expect("entered");
                wait.recv().expect("release");
            });
            blocked
                .recv_timeout(haider_platform::TEST_WAIT_TIMEOUT)
                .expect("blocking pool held");
            let mut validation = Box::pin(f.hub.revalidate_quota_budget(
                &mut metadata,
                Some("b"),
                4096,
            ));
            std::future::poll_fn(|cx| {
                assert!(
                    validation.as_mut().poll(cx).is_pending(),
                    "provider_models read is awaiting the blocked pool"
                );
                std::task::Poll::Ready(())
            })
            .await;
            accounts.management.publish(
                new.revision,
                new.descriptors,
                new.providers,
                new.catalog_owners,
                new.catalog_profiles,
            );
            release.send(()).expect("unblock durable read");
            blocker.await.expect("blocker");
            let result = validation.await;
            match update.expected() {
                Some(expected) => {
                    result.expect("current B");
                    assert_eq!(metadata.max_tokens, expected);
                }
                None => {
                    assert!(
                        result
                            .expect_err("current rejection wins")
                            .message
                            .contains("catalog")
                    );
                }
            }
            drop(lease);
            f.close().await;
        }
    });
}
