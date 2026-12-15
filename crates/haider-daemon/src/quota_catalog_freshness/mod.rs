#![allow(clippy::expect_used)]
//! Current account facts at the resume, cache and durable-read boundaries.
use super::accounts_tests::{ModelDiscoveryFixture, TuningRecordingBuilder};
use super::catalog_ownership::{
    CUSTOM, Fixture, INITIAL_MODEL, MODEL, PROVIDER, catalog, response_for,
};
use super::*;
use crate::session_hub::HubStoreHandle;
use crate::worker::provider_rebind::automatic_switch_rebind_tests::BoundaryMode;
use crate::worker::provider_rebind::quota_choice_admission_tests::{
    astra_park_owned, astra_start_owned, quota_catalog_resolver, quota_pair_dispatch,
};
use haider_core::ProviderRebindResolver as _;
use haider_protocol::ids::RunId;
use haider_protocol::session::SessionMetadataV1;
use haider_rpc::{CommandId, RequestBody};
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
    Identity,
    MissingLimits,
    MissingOutput,
    MissingContext,
    ZeroOutput,
    ZeroContext,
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
            Self::MissingLimits => {
                next.models[0].context_window = None;
                next.models[0].max_output_tokens = None;
            }
            Self::MissingOutput => next.models[0].max_output_tokens = None,
            Self::MissingContext => next.models[0].context_window = None,
            Self::ZeroOutput => next.models[0].max_output_tokens = Some(0),
            Self::ZeroContext => next.models[0].context_window = Some(0),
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
            Self::Grow
            | Self::Same
            | Self::MissingOutput
            | Self::MissingContext
            | Self::MissingLimits => Some(4096),
            _ => None,
        }
    }
}

async fn fixture(
    update: Update,
    foreign: bool,
    publish_a: bool,
) -> (Fixture, HubStoreHandle, SessionMetadataV1) {
    fixture_mode(update, foreign, publish_a, BoundaryMode::Native).await
}
async fn fixture_mode(
    update: Update,
    foreign: bool,
    publish_a: bool,
    mode: BoundaryMode,
) -> (Fixture, HubStoreHandle, SessionMetadataV1) {
    let mut results = vec![Ok(catalog(16384)), Ok(catalog(8192))];
    if publish_a {
        results.push(Ok(catalog(16384)));
    }
    results.push(update.catalog());
    results.push(Ok(catalog(16384))); // optional foreign publication after B changes
    fixture_mode_catalogs(results, foreign, publish_a, mode).await
}

async fn fixture_mode_catalogs(
    results: Vec<Result<DiscoveredCatalog, CatalogError>>,
    foreign: bool,
    publish_a: bool,
    mode: BoundaryMode,
) -> (Fixture, HubStoreHandle, SessionMetadataV1) {
    let f = Fixture::new(results, None, foreign).await;
    admit_fixture(f, foreign, publish_a, mode).await
}

async fn admit_fixture(
    mut f: Fixture,
    foreign: bool,
    publish_a: bool,
    mode: BoundaryMode,
) -> (Fixture, HubStoreHandle, SessionMetadataV1) {
    f.publish_a().await;
    astra_start_owned(&f.hub, &f.session, f.store.worker_generation(), mode).await;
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
    let admitted = if initial.provider == CUSTOM
        || matches!(
            haider_provider::provider_catalog_definition(&initial.provider),
            haider_provider::ProviderCatalogDefinition::Public { .. }
        ) {
        // Custom advisory catalogs permit configured literals immediately.
        // Publish B explicitly so this test admits B's own model listing.
        publish_b(&f).await;
        f.connection
            .request(haider_rpc::RequestId::new("admit"), request)
            .await
            .expect("admission");
        response_for(&mut f.frames, "admit").await
    } else {
        f.admit(request).await
    };
    assert!(
        matches!(admitted, ResponseBody::SessionSelectModel { .. }),
        "{admitted:?}"
    );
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

async fn refresh_b_with(
    f: &Fixture,
    result: Result<DiscoveredCatalog, CatalogError>,
) -> Result<haider_rpc::ProviderSummaryWire, ProviderModelsRefreshFailure> {
    f.discoverer
        .results
        .lock()
        .expect("results")
        .push_front(ModelDiscoveryFixture::Return(result));
    let refresh = f.begin_refresh_for("b").await;
    f.discoverer.release.notify_one();
    refresh.await.expect("B completion")
}

// Use the discovery parser even when the endpoint advertises token limits.
// A custom endpoint supplies model IDs only, including for configured models.
fn compatible_listing(
    family: ProviderApiFamilyWire,
    model: &str,
    limits: bool,
) -> DiscoveredCatalog {
    let origin = "http://127.0.0.1:32113".to_owned();
    let source = match family {
        ProviderApiFamilyWire::OpenAiChatCompletions => CatalogSource::OpenAiCompatible { origin },
        ProviderApiFamilyWire::AnthropicMessages => CatalogSource::AnthropicCompatible { origin },
        _ => panic!("expected a custom endpoint"),
    };
    let mut entry = serde_json::json!({"id": model});
    if limits {
        entry["context_window"] = 256.into();
        entry["max_output_tokens"] = 128.into();
    }
    let models = haider_provider::parse_catalog(source, &serde_json::json!({"data": [entry]}))
        .expect("custom model listing");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].context_window, None);
    assert_eq!(models[0].max_output_tokens, None);
    DiscoveredCatalog { models, etag: None }
}

fn custom_listings() -> Vec<Result<DiscoveredCatalog, CatalogError>> {
    [false, true]
        .map(|limits| {
            Ok(compatible_listing(
                ProviderApiFamilyWire::OpenAiChatCompletions,
                MODEL,
                limits,
            ))
        })
        .into()
}

fn custom_listings_with(
    update: Result<DiscoveredCatalog, CatalogError>,
) -> Vec<Result<DiscoveredCatalog, CatalogError>> {
    let mut listings = custom_listings();
    listings.push(update);
    listings
}

fn refreshed_custom_listings(update: Update) -> Vec<Result<DiscoveredCatalog, CatalogError>> {
    custom_listings_with(Ok(compatible_listing(
        ProviderApiFamilyWire::OpenAiChatCompletions,
        MODEL,
        matches!(update, Update::Grow),
    )))
}

#[tokio::test]
async fn quota_dispatch_missing_limits_respects_each_bound_and_ignores_the_default_account() {
    use haider_protocol::output_budget::SessionOutputBudgetSourceV1;
    for (provider, source, fields, expected) in [
        (
            DEEPSEEK_PROVIDER_NAME,
            CatalogSource::DeepSeekApi,
            serde_json::json!({}),
            12000,
        ),
        (
            HAIDER_CODE_PROVIDER_NAME,
            CatalogSource::HaiderCodeApi,
            serde_json::json!({"max_output_tokens": 777}),
            777,
        ),
        (
            XAI_PROVIDER_NAME,
            CatalogSource::XaiApi,
            serde_json::json!({"context_window": 2048}),
            1024,
        ),
    ] {
        let listing = |mut entry: serde_json::Value| {
            entry["id"] = MODEL.into();
            let models = haider_provider::parse_catalog(
                source.clone(),
                &serde_json::json!({"data": [entry]}),
            )
            .expect("built-in model listing");
            Ok(DiscoveredCatalog { models, etag: None })
        };
        let f = Fixture::builtin_credentials(
            provider,
            vec![
                listing(fields),
                listing(serde_json::json!({"max_output_tokens": 128})),
            ],
        )
        .await;
        publish_b(&f).await;
        let mut route = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("read")
            .expect("metadata");
        route.model = MODEL.into();
        route.account_alias = Some("b".into());
        route.max_tokens = 12000;
        route.max_tokens_source = Some(SessionOutputBudgetSourceV1::UserSet { requested: 16000 });
        let mut view = f
            .hub
            .accounts()
            .expect("facade")
            .expect("accounts")
            .management
            .read()
            .expect("B listing");
        view.scope_catalog_for_account(provider, Some("b"));
        let authority =
            crate::model_select::ModelSelectionAuthority::new(None, Some(view.providers));
        route.model_catalog_key = Some(
            authority
                .quota_account_catalog_key(provider, MODEL)
                .expect("B owns this listing"),
        );
        // Public model listings are shared. A private refresh on A must
        // never supply a limit missing from B's listing.
        if provider != HAIDER_CODE_PROVIDER_NAME {
            f.publish_a().await;
        }
        assert_eq!(
            f.hub
                .quota_dispatch_budget(&route, Some("b"), 12000, 0)
                .await
                .expect("current B budget"),
            expected
        );
        if expected == 1024 {
            assert_eq!(
                f.hub
                    .quota_dispatch_budget(&route, Some("b"), 12000, 2000)
                    .await
                    .expect("remaining context"),
                47
            );
        }
        let pending = catalog_scope(&f, provider);
        f.store
            .begin_account_lifecycle_change_blocking(&pending)
            .expect("pending change");
        let error = f
            .hub
            .quota_dispatch_budget(&route, Some("b"), 12000, 0)
            .await
            .expect_err("pending account must refuse");
        assert!(
            error.message.contains("pending account change"),
            "{error:?}"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_keyless_custom_uses_the_run_budget_for_listed_models() {
    let mut rows = 0;
    let mut admission = None;
    let family = ProviderApiFamilyWire::OpenAiChatCompletions;
    for (label, listing, listed) in [
        (
            "no limits",
            Ok(compatible_listing(family, MODEL, false)),
            true,
        ),
        (
            "ignored limits",
            Ok(compatible_listing(family, MODEL, true)),
            true,
        ),
        (
            "unlisted",
            Ok(compatible_listing(family, "another-model", false)),
            false,
        ),
        ("rejected", Update::Rejected.catalog(), false),
        ("unsupported", Update::Unsupported.catalog(), false),
    ] {
        let f = Fixture::keyless_custom(vec![listing]).await;
        let refresh = f.begin_refresh_for("not-a-public-account").await;
        f.discoverer.release.notify_one();
        let _ = refresh.await.expect("current public catalog completion");
        // A fresh public admission retains its serving source, with no
        // private account coordinate. Current limits still bound each request.
        let mut metadata = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("metadata")
            .expect("typed");
        metadata.model = MODEL.into();
        metadata.resolved_model = None;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let view = facade.management.read().expect("view");
        let summary = view
            .providers
            .iter()
            .find(|row| row.provider == CUSTOM)
            .expect("custom provider");
        metadata.model_catalog_key = summary
            .catalog_scope
            .as_ref()
            .map(|scope| scope.key.clone());
        assert!(
            !summary.catalog_is_account_scoped(),
            "exercise the keyless shared catalog"
        );
        assert_eq!(
            view.catalog_profiles
                .get(CUSTOM)
                .expect("profile")
                .provenance,
            crate::provider_registry::ProviderProvenance::Custom
        );
        let result = f.hub.quota_dispatch_budget(&metadata, None, 4096, 0).await;
        if !listed {
            let error = result.expect_err("negative listing must refuse");
            assert!(error.message.contains("catalog"), "{label}: {error:?}");
            if label == "unlisted" {
                assert!(error.message.contains("no longer lists"), "{error:?}");
            }
        } else {
            assert_eq!(result.expect("listed model"), 4096, "{label}");
            let mut explicit = metadata.clone();
            explicit.max_tokens_source = Some(
                haider_protocol::output_budget::SessionOutputBudgetSourceV1::UserSet {
                    requested: 16000,
                },
            );
            assert_eq!(
                f.hub
                    .quota_dispatch_budget(&explicit, None, 12000, 0)
                    .await
                    .expect("explicit budget above the local fallback"),
                12000
            );
            let mut legacy = metadata.clone();
            legacy.model_catalog_key = None;
            assert!(
                f.hub
                    .quota_dispatch_budget(&legacy, None, 4096, 0)
                    .await
                    .is_err(),
                "an older keyless record cannot prove its serving source"
            );
            let mut alias = metadata.clone();
            alias.model = MODEL.to_ascii_uppercase();
            assert_eq!(
                f.hub
                    .quota_dispatch_budget(&alias, None, 4096, 0)
                    .await
                    .expect("canonical shared model alias keeps its run budget"),
                4096
            );
            let mut other_endpoint = metadata.clone();
            other_endpoint.provider_base_url = Some("http://127.0.0.1:42/v1".into());
            assert!(
                f.hub
                    .quota_dispatch_budget(&other_endpoint, None, 4096, 0)
                    .await
                    .expect_err("another endpoint cannot lend its current limits")
                    .message
                    .contains("catalog")
            );
        }
        admission = Some(metadata);
        rows += 1;
        f.close().await;
    }
    assert_eq!(rows, 5);
    let root = tempfile::tempdir().expect("unavailable catalog root");
    let (store, hub) = crate::session_hub::open_retention_test_hub(root.path())
        .await
        .expect("hub without account authority");
    assert!(hub.accounts().expect("facade state").is_none());
    assert!(
        hub.quota_dispatch_budget(&admission.expect("admitted metadata"), None, 4096, 0)
            .await
            .expect_err("missing authority refuses dispatch")
            .message
            .contains("catalog")
    );
    hub.shutdown().await.expect("shutdown unavailable hub");
    store.close().await.expect("close unavailable store");
    println!("QUOTA-DISPATCH keyless-custom rows={rows} no-authority=1 endpoint=2 alias=2");
}

#[tokio::test]
async fn quota_dispatch_rebind_admits_the_new_catalog_and_keeps_the_run_ceiling() {
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            for update in [
                Update::Smaller,
                Update::Context,
                Update::Grow,
                Update::Same,
                Update::Missing,
                Update::Hidden,
                Update::Rejected,
                Update::Unsupported,
                Update::MissingLimits,
                Update::MissingOutput,
                Update::MissingContext,
                Update::ZeroOutput,
                Update::ZeroContext,
            ] {
                let (mut f, lease, initial) = fixture_mode_catalogs(
                    vec![
                        Ok(catalog(16384)),
                        Ok(catalog(8192)),
                        Ok(catalog(128)),
                        update.catalog(),
                    ],
                    false,
                    false,
                    mode,
                )
                .await;
                let run = RunId::new("rebind-test-run");
                let resolver =
                    quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
                resolver.revalidate_resume().await.expect("admit B");
                resolver
                    .refresh(&initial.model, "{}")
                    .await
                    .expect("resolve B")
                    .expect("B target");
                let b_key = f
                    .hub
                    .run_output_pair(&f.session, &run)
                    .await
                    .expect("read B")
                    .expect("B pair")
                    .model_catalog_key;
                f.publish_a().await;
                f.connection
                    .request(
                        RequestId::new("quota-rebind"),
                        RequestBody::SessionProviderRebind {
                            command_id: CommandId::new("quota-rebind-command"),
                            session_id: f.session.clone(),
                            worker_generation: f.store.worker_generation(),
                            provider: PROVIDER.into(),
                            base_url: None,
                            account: Some("a".into()),
                        },
                    )
                    .await
                    .expect("explicit rebind request");
                let response = response_for(&mut f.frames, "quota-rebind").await;
                let ResponseBody::SessionProviderRebind {
                    active_output_budget: Some(admission),
                    ..
                } = response
                else {
                    panic!("explicit rebind must admit A: {response:?}");
                };
                let mut view = f
                    .hub
                    .accounts()
                    .expect("facade")
                    .expect("accounts")
                    .management
                    .read()
                    .expect("view");
                view.scope_catalog_for_account(PROVIDER, Some("a"));
                let scope = view
                    .providers
                    .iter()
                    .find(|row| row.provider == PROVIDER)
                    .expect("provider")
                    .catalog_scope
                    .as_ref()
                    .expect("A catalog coordinate");
                assert_eq!(scope.account_alias.as_deref(), Some("a"));
                let key = scope.key.clone();
                assert_ne!(b_key.as_deref(), Some(key.as_str()));
                assert_eq!(
                    admission.model_catalog_key.as_deref(),
                    Some(key.as_str()),
                    "explicit rebind records its new producer"
                );
                assert_eq!(
                    admission.budget.max_tokens, 4096,
                    "the record stores admission, never A's current128 clamp"
                );
                let pair = f
                    .hub
                    .run_output_pair(&f.session, &run)
                    .await
                    .expect("read A")
                    .expect("A pair");
                assert_eq!(pair.model_catalog_key.as_deref(), Some(key.as_str()));
                assert_eq!(
                    quota_pair_dispatch(&lease, &initial)
                        .await
                        .expect("initial A facts"),
                    128
                );
                let next_turn = f
                    .hub
                    .session_metadata(&f.session)
                    .await
                    .expect("next turn")
                    .expect("typed");
                let refresh = f.begin_refresh().await;
                f.discoverer.release.notify_one();
                let _ = refresh.await.expect("current A publication");
                let cached = resolver
                    .dispatch_budget(PROVIDER, MODEL, Some(&CredentialAlias::new("a")), 4096, 0)
                    .await;
                drop(resolver);
                let result = if restart {
                    let facade = f.hub.accounts().expect("facade").expect("accounts");
                    let generation = f.store.worker_generation();
                    let sid = f.session.clone();
                    drop(lease);
                    let Fixture {
                        dir,
                        store,
                        mut actor,
                        hub,
                        connection,
                        ..
                    } = f;
                    connection.close().await.expect("close connection");
                    hub.shutdown().await.expect("shutdown");
                    actor.shutdown().await;
                    store.close().await.expect("close store");
                    let (store, hub) = crate::session_hub::open_retention_test_hub(dir.path())
                        .await
                        .expect("reopen");
                    assert!(store.worker_generation() > generation);
                    hub.install_accounts(facade).expect("current account facts");
                    hub.install_creatable_providers(std::collections::BTreeSet::from([
                        PROVIDER.into()
                    ]))
                    .expect("providers");
                    let lease = hub
                        .acquire_worker_lease(sid.clone())
                        .await
                        .expect("new lease");
                    let pair = hub
                        .run_output_pair(&sid, &run)
                        .await
                        .expect("replay")
                        .expect("active pair");
                    assert_eq!(
                        pair.model_catalog_key.as_deref(),
                        Some(key.as_str()),
                        "rebind producer survives restart"
                    );
                    let result = quota_pair_dispatch(&lease, &initial).await;
                    assert_eq!(
                        hub.session_metadata(&sid).await.expect("metadata"),
                        Some(next_turn)
                    );
                    drop(lease);
                    hub.shutdown().await.expect("new hub shutdown");
                    store.close().await.expect("new store close");
                    result
                } else {
                    let result = quota_pair_dispatch(&lease, &initial).await;
                    assert_eq!(
                        f.hub.session_metadata(&f.session).await.expect("metadata"),
                        Some(next_turn)
                    );
                    drop(lease);
                    f.close().await;
                    result
                };
                assert_eq!(
                    cached.as_ref().ok(),
                    result.as_ref().ok(),
                    "cached and restarted routes share current A facts"
                );
                match update.expected() {
                    Some(budget) => assert_eq!(
                        result.expect("current A budget"),
                        budget,
                        "{mode:?}/{restart}/{update:?}"
                    ),
                    None => assert!(
                        result
                            .expect_err("current A facts must refuse")
                            .message
                            .contains("catalog")
                    ),
                }
                rows += 1;
            }
        }
    }
    assert_eq!(rows, 78);
    println!("QUOTA-DISPATCH explicit-rebind rows={rows}");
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
        match resolver.refresh(&initial.model, "{}").await {
            Ok(target) => {
                assert_eq!(
                    target.expect("dispatch").max_tokens,
                    4096,
                    "cached route retains ceiling"
                );
                let pair = lease
                    .hub()
                    .run_output_pair(lease.session_id(), &RunId::new("rebind-test-run"))
                    .await
                    .expect("read")
                    .expect("pair");
                resolver
                    .dispatch_budget(
                        &pair.provider,
                        pair.model_coordinate(),
                        Some(&haider_protocol::ids::CredentialAlias::new("b")),
                        pair.max_tokens,
                        0,
                    )
                    .await
            }
            Err(error) => Err(error),
        }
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
            let dispatch_initial = initial.clone();
            tokio::spawn(async move {
                resolver.revalidate_resume().await?;
                let adopted = adopted_lease
                    .hub()
                    .run_output_pair(adopted_lease.session_id(), &RunId::new("rebind-test-run"))
                    .await?
                    .expect("adopted pair");
                assert_eq!(
                    adopted.max_tokens, 4096,
                    "admission retains the run ceiling"
                );
                resolver
                    .refresh(&dispatch_model, "{}")
                    .await?
                    .expect("dispatch");
                quota_pair_dispatch(&adopted_lease, &dispatch_initial).await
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
                after.max_tokens, 4096,
                "durable admission keeps the original run ceiling"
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
        for update in [Update::Smaller, Update::Grow, Update::Identity] {
            let (mut f, lease, _) = fixture(update, false, true).await;
            let accounts = f.hub.accounts().expect("facade").expect("accounts");
            let old = accounts.management.read().expect("A snapshot");
            let metadata = f
                .hub
                .session_metadata(&f.session)
                .await
                .expect("read")
                .expect("metadata");
            publish_b(&f).await;
            // The snapshots below are this test's controlled publications.
            // Stop periodic actor publication before injecting their identities.
            f.actor.shutdown().await;
            let mut new = accounts.management.read().expect("new B snapshot");
            let context = accounts
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .clone()
                .expect("bound facts");
            // A cold dispatch has no hydrated facts. Its durable read may
            // race a new exact-account completion as well as publication.
            let current_facts = {
                let mut evidence = context.cache.lock().expect("facts");
                std::mem::take(&mut evidence.facts)
            };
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
            let mut validation =
                Box::pin(f.hub.quota_dispatch_budget(&metadata, Some("b"), 4096, 0));
            std::future::poll_fn(|cx| {
                assert!(
                    validation.as_mut().poll(cx).is_pending(),
                    "provider_models read is awaiting the blocked pool"
                );
                std::task::Poll::Ready(())
            })
            .await;
            if matches!(update, Update::Identity) {
                new.descriptors
                    .iter_mut()
                    .find(|row| row.alias.as_str() == "b")
                    .expect("B descriptor")
                    .incarnation += 1;
            }
            accounts.management.publish(
                new.revision,
                new.descriptors,
                new.providers,
                new.catalog_owners,
                new.catalog_profiles,
            );
            {
                let mut evidence = context.cache.lock().expect("facts");
                evidence.facts = current_facts;
                evidence.generation = evidence.generation.wrapping_add(1);
            }
            let injected = accounts.management.read().expect("injected publication");
            release.send(()).expect("unblock durable read");
            blocker.await.expect("blocker");
            let result = validation.await;
            assert!(
                accounts.management.is_current(&injected),
                "the controlled publication must remain current during dispatch"
            );
            match update.expected() {
                Some(expected) => {
                    assert_eq!(result.expect("current B"), expected);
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

#[tokio::test]
async fn astra_r14_current_catalog_at_route_commit() {
    let mut failures = Vec::new();
    for boundary in ["live-adoption", "cached-dispatch", "recovery-adoption"] {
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
            let (f, lease, initial) = fixture(update, false, true).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            if boundary == "cached-dispatch" {
                resolver
                    .revalidate_resume()
                    .await
                    .expect("initial facts valid");
            }
            let pause = f.hub.install_resolved_route_probe(&f.session, true).await;
            let task_lease = lease.clone();
            let mut work = tokio::spawn(async move {
                if boundary == "recovery-adoption" {
                    let reached = Arc::new(tokio::sync::Notify::new());
                    let release = Arc::new(tokio::sync::Notify::new());
                    release.notify_one();
                    crate::worker::provider_rebind::quota_choice_admission_tests::astra_r13_resume_paused(task_lease, initial, true, reached, release).await
                } else if boundary == "cached-dispatch" {
                    resolver
                        .refresh(&initial.model, "{}")
                        .await?
                        .expect("dispatch target");
                    quota_pair_dispatch(&task_lease, &initial).await
                } else {
                    resolver.revalidate_resume().await?;
                    quota_pair_dispatch(&task_lease, &initial).await
                }
            });
            tokio::select! {
                reached = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified()) => {
                    reached.expect("route commit boundary");
                }
                result = &mut work => panic!("{boundary}/{update:?}: resume ended before route commit: {result:?}"),
            }
            publish_b(&f).await;
            f.hub.install_resolved_route_probe(&f.session, false).await;
            pause.release.notify_one();
            let result = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, work)
                .await
                .expect("resume finished")
                .expect("resume task");
            let pass = match update.expected() {
                Some(expected) => result.as_ref().is_ok_and(|actual| *actual == expected),
                None => result
                    .as_ref()
                    .is_err_and(|error| error.message.contains("catalog")),
            };
            println!(
                "ASTRA-R14-LATE boundary={boundary} update={update:?} expected={:?} result={result:?} pass={pass}",
                update.expected()
            );
            if !pass {
                failures.push(format!("{boundary}/{update:?}: {result:?}"));
            }
            drop(lease);
            f.close().await;
        }
    }
    assert!(
        failures.is_empty(),
        "catalog publication at route commit: {failures:?}"
    );
}

#[tokio::test]
async fn quota_dispatch_rechecks_current_facts_for_every_saved_route() {
    let mut rows = 0;
    let mut publication_gaps = 0;
    let mut negative_publication_gaps = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for foreign in [false, true] {
            for publish_a in [false, true] {
                for alternate in [false, true] {
                    for update in [
                        Update::Smaller,
                        Update::Context,
                        Update::Grow,
                        Update::Same,
                        Update::Missing,
                        Update::Hidden,
                        Update::Rejected,
                        Update::Unsupported,
                        Update::MissingLimits,
                        Update::MissingOutput,
                        Update::MissingContext,
                        Update::ZeroOutput,
                        Update::ZeroContext,
                    ] {
                        let (mut f, lease, initial) =
                            fixture_mode(update, foreign, publish_a, mode).await;
                        let resolver =
                            quota_catalog_resolver(lease.clone(), initial.clone(), None, alternate)
                                .await;
                        resolver
                            .revalidate_resume()
                            .await
                            .expect("admit current choice");
                        resolver
                            .refresh(&initial.model, "{}")
                            .await
                            .expect("cached route")
                            .expect("target");
                        if matches!(mode, BoundaryMode::Legacy) {
                            crate::worker::provider_rebind::quota_choice_admission_tests::append_legacy_quota_clamp(&lease, &initial).await;
                        }
                        if update.expected().is_none() {
                            negative_publication_gaps += 1;
                            let facade = f.hub.accounts().expect("accounts").expect("facade");
                            let pause =
                                catalog_facts::install_publication_probe(&facade.management, false);
                            let refresh = f.begin_refresh_for("b").await;
                            f.discoverer.release.notify_one();
                            tokio::time::timeout(
                                haider_platform::TEST_WAIT_TIMEOUT,
                                pause.reached.notified(),
                            )
                            .await
                            .expect("publication boundary");
                            let pair = f
                                .hub
                                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                                .await
                                .expect("read")
                                .expect("pair");
                            assert!(
                                resolver
                                    .dispatch_budget(
                                        &pair.provider,
                                        pair.model_coordinate(),
                                        Some(&CredentialAlias::new("b")),
                                        4096,
                                        0
                                    )
                                    .await
                                    .is_err(),
                                "{mode:?}/{foreign}/{publish_a}/{alternate}/{update:?}: cached dispatch before publication must refuse"
                            );
                            assert!(
                                quota_pair_dispatch(&lease, &initial).await.is_err(),
                                "{mode:?}/{foreign}/{publish_a}/{alternate}/{update:?}: fresh dispatch before publication must refuse"
                            );
                            pause.release.notify_one();
                            let _ = refresh.await.expect("published");
                        } else {
                            publish_b(&f).await;
                        }
                        if !publish_a && matches!(update, Update::Smaller | Update::Context) {
                            // Model the real interval after raw facts change but before
                            // their summary is published. Preserve membership and identity.
                            f.actor.shutdown().await;
                            let facade = f.hub.accounts().expect("facade").expect("accounts");
                            let mut view = facade.management.read().expect("B view");
                            let summary = view
                                .providers
                                .iter_mut()
                                .find(|row| row.provider == PROVIDER)
                                .expect("B provider");
                            let detail = summary
                                .model_details
                                .iter_mut()
                                .find(|row| row.name == MODEL)
                                .expect("B model limits");
                            detail.max_output_tokens = Some(8192);
                            detail.context_window = Some(32768);
                            facade.management.publish(
                                view.revision,
                                view.descriptors,
                                view.providers,
                                view.catalog_owners,
                                view.catalog_profiles,
                            );
                            publication_gaps += 1;
                        }
                        if publish_a {
                            f.publish_a().await;
                        }
                        // A newly constructed resolver models second resolution and
                        // startup: no parked flag or cached budget can authorize it.
                        let pair = f
                            .hub
                            .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                            .await
                            .expect("read")
                            .expect("pair");
                        let cached = resolver
                            .dispatch_budget(
                                &pair.provider,
                                pair.model_coordinate(),
                                Some(&haider_protocol::ids::CredentialAlias::new("b")),
                                pair.max_tokens,
                                0,
                            )
                            .await;
                        let result = quota_pair_dispatch(&lease, &initial).await;
                        assert_eq!(
                            cached.as_ref().ok(),
                            result.as_ref().ok(),
                            "cached and startup routes use the same current facts"
                        );
                        match update.expected() {
                            Some(budget) => assert_eq!(
                                result.expect("current facts"),
                                budget,
                                "{mode:?}/{foreign}/{publish_a}/{alternate}/{update:?}"
                            ),
                            None => assert!(
                                result
                                    .expect_err("catalog refusal")
                                    .message
                                    .contains("catalog")
                            ),
                        }
                        if matches!(update, Update::Context) {
                            let mut route = initial.clone();
                            pair.restore_metadata(&mut route).expect("route");
                            assert_eq!(
                                f.hub
                                    .quota_dispatch_budget(&route, Some("b"), 4096, 192)
                                    .await
                                    .expect("remaining context room"),
                                63
                            );
                            assert!(
                                f.hub
                                    .quota_dispatch_budget(&route, Some("b"), 4096, 256)
                                    .await
                                    .is_err(),
                                "full context refuses before inference"
                            );
                        }
                        rows += 1;
                        drop(lease);
                        f.close().await;
                    }
                }
            }
        }
    }
    assert_eq!(negative_publication_gaps, 144);
    println!(
        "QUOTA-DISPATCH negative-publication-gap rows={negative_publication_gaps} checks={}",
        negative_publication_gaps * 2
    );
    assert_eq!(publication_gaps, 24);
    println!("QUOTA-DISPATCH raw-publication-gap rows={publication_gaps}");
    assert_eq!(rows, 312);
    println!("QUOTA-DISPATCH saved-route rows={rows}");
}

#[tokio::test]
async fn quota_dispatch_refuses_changed_account_identity_and_route() {
    for change in [
        "identity",
        "issuer",
        "email",
        "auth-method",
        "incarnation",
        "endpoint",
        "removed",
        "alternate",
        "provider",
        "model",
        "missing-coordinate",
    ] {
        let (mut f, lease, initial) = fixture(Update::Same, false, true).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit choice");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("cached");
        // Keep the controlled identity below until both dispatch reads finish.
        f.actor.shutdown().await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let mut view = facade.management.read().expect("snapshot");
        if change == "removed" {
            view.descriptors.retain(|d| d.alias.as_str() != "b");
        }
        if let Some(b) = view
            .descriptors
            .iter_mut()
            .find(|d| d.alias.as_str() == "b")
        {
            if matches!(change, "identity" | "issuer" | "email") {
                let identity = b.account_identity.get_or_insert(
                    haider_protocol::credential::AccountIdentity {
                        subject_hash: None,
                        email: None,
                        display_name: None,
                        account_id: None,
                        plan: None,
                        issuer: None,
                        captured_at: 1,
                        verified: true,
                    },
                );
                if change == "identity" {
                    identity.account_id = Some("synthetic-new-b".into());
                }
                if change == "issuer" {
                    identity.issuer = Some("synthetic-new-issuer".into());
                }
                if change == "email" {
                    identity.email = Some("synthetic-b@example.invalid".into());
                }
            }
            if change == "auth-method" {
                b.auth_method = haider_protocol::credential::AuthMethod::ApiKey;
            }
            if change == "incarnation" {
                b.incarnation += 1;
            }
            if change == "endpoint" {
                b.base_url = Some("http://127.0.0.1:32114".into());
            }
        }
        facade
            .management
            .publish_accounts(view.revision + 1, view.descriptors);
        if change == "missing-coordinate" {
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("read")
                .expect("pair");
            assert_eq!(
                resolver
                    .dispatch_budget(
                        &pair.provider,
                        pair.model_coordinate(),
                        Some(&haider_protocol::ids::CredentialAlias::new("b")),
                        4096,
                        0,
                    )
                    .await
                    .expect("tagged catalog control"),
                4096
            );
            let mut legacy = initial.clone();
            pair.restore_metadata(&mut legacy).expect("legacy route");
            legacy.model_catalog_key = None;
            lease
                .commit_quota_resolved_route(
                    &RunId::new("rebind-test-run"),
                    &legacy,
                    Some("b"),
                    pair.latest_rebind_seq,
                    pair.budget_ceiling(),
                )
                .await
                .expect("old record without an admitted catalog coordinate");
        }
        let pair = f
            .hub
            .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
            .await
            .expect("read")
            .expect("pair");
        let result = resolver
            .dispatch_budget(
                if change == "provider" {
                    "another-provider"
                } else {
                    &pair.provider
                },
                if change == "model" {
                    "another-model"
                } else {
                    pair.model_coordinate()
                },
                Some(&haider_protocol::ids::CredentialAlias::new(
                    if change == "alternate" { "a" } else { "b" },
                )),
                4096,
                0,
            )
            .await;
        assert!(result.is_err(), "{change} must refuse dispatch: {result:?}");
        if matches!(change, "removed" | "endpoint" | "incarnation" | "identity") {
            let error = result.expect_err("changed account");
            let reason = if change == "removed" {
                "no matching account"
            } else {
                "no longer matches"
            };
            assert!(error.message.contains(reason), "{change}: {error:?}");
        }
        if change == "missing-coordinate" {
            assert!(
                quota_pair_dispatch(&lease, &initial).await.is_err(),
                "a fresh resolver cannot invent the old catalog coordinate"
            );
        }
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_uses_the_same_static_context_as_fresh_selection() {
    const STATIC_MODEL: &str = "gpt-5.6-sol";
    let static_context = haider_provider::static_model_limits(PROVIDER, STATIC_MODEL)
        .context_window
        .expect("maintained context");
    for missing in [false, true] {
        for foreign_publication in [false, true] {
            let mut admitted = catalog(8192);
            admitted.models[0].slug = STATIC_MODEL.into();
            let mut updated = admitted.clone();
            updated.models[0].context_window = (!missing).then_some(static_context);
            let mut results = vec![Ok(catalog(16384)), Ok(admitted)];
            if foreign_publication {
                results.push(Ok(catalog(16384)));
            }
            results.push(Ok(updated));
            if foreign_publication {
                results.push(Ok(catalog(16384)));
            }
            let mut f = Fixture::new(results, None, false).await;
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
            astra_park_owned(&lease, PROVIDER, INITIAL_MODEL, "b").await;
            let policy = f
                .hub
                .provider_lockdown_policy_for_active(PROVIDER, false)
                .expect("policy");
            f.hub
                .bind_lockdown_turn(&f.session, &RunId::new("rebind-test-run"), PROVIDER, policy)
                .expect("frozen policy");
            let mut selection = f.selection(false, None);
            if let haider_rpc::RequestBody::SessionSelectModel { model, .. } = &mut selection {
                *model = STATIC_MODEL.into();
            }
            assert!(matches!(
                f.admit(selection).await,
                ResponseBody::SessionSelectModel { .. }
            ));
            if foreign_publication {
                f.publish_a().await;
            }
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admission");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("cache")
                .expect("target");
            let refresh = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            let projected = refresh.await.expect("reply").expect("B refresh");
            assert_eq!(
                projected
                    .model_details
                    .iter()
                    .find(|m| m.name == STATIC_MODEL)
                    .expect("model")
                    .context_window,
                Some(static_context),
                "both wire projections have identical context values"
            );
            if foreign_publication {
                f.publish_a().await;
            }
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("read")
                .expect("pair");
            let cached = resolver
                .dispatch_budget(
                    &pair.provider,
                    pair.model_coordinate(),
                    Some(&haider_protocol::ids::CredentialAlias::new("b")),
                    pair.max_tokens,
                    0,
                )
                .await;
            let restarted = quota_pair_dispatch(&lease, &initial).await;
            for result in [cached, restarted] {
                assert_eq!(result.expect("listed model with maintained context"), 4096);
            }
            drop(lease);
            f.close().await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn quota_dispatch_custom_reset_uses_the_blocking_pool_and_preserves_the_run() {
    // The marker follows this async task, but never a spawn_blocking closure.
    crate::session_hub::QUOTA_RESUME_TASK
        .scope((), custom_reset_routes())
        .await;
}

async fn custom_reset_routes() {
    use crate::worker::ProviderFactory as _;
    use crate::worker::provider_rebind::DaemonProviderRebindResolver;
    let provider = CUSTOM;
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for restart in [false, true] {
            for family in [
                ProviderApiFamilyWire::OpenAiChatCompletions,
                ProviderApiFamilyWire::AnthropicMessages,
            ] {
                for pin in [None, Some("b")] {
                    // The private custom profile has a numeric loopback endpoint;
                    // its account factory builds only the in-process fake adapter.
                    let f = Fixture::start(
                        vec![Ok(compatible_listing(family, INITIAL_MODEL, pin.is_some()))],
                        pin,
                        false,
                        provider,
                        AuthMethod::ApiKey,
                        Fixture::compatible_registry(false, family),
                        None,
                    )
                    .await;
                    publish_b(&f).await;
                    astra_start_owned(&f.hub, &f.session, f.store.worker_generation(), mode).await;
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
                    assert!(
                        initial.model_catalog_key.is_none(),
                        "ordinary explicit budget needs no catalog provenance"
                    );
                    let run = RunId::new("rebind-test-run");
                    let policy = f
                        .hub
                        .provider_lockdown_policy_for_active(provider, false)
                        .expect("policy");
                    f.hub
                        .bind_lockdown_turn(&f.session, &run, provider, policy)
                        .expect("frozen policy");
                    let facade = f.hub.accounts().expect("facade").expect("accounts");
                    let factory = Arc::new(AccountsProviderFactory::new_with_management(
                        facade.snapshot.clone(),
                        facade.management.clone(),
                        VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
                        TuningRecordingBuilder::new(),
                    ));
                    let built = factory
                        .resolve_for_turn(&initial)
                        .await
                        .expect("actual account resolution");
                    let producer = built.model_catalog_key.clone().expect("actual B producer");
                    if pin.is_some() {
                        lease
                            .commit_turn_provider_route(&run, &initial, &built)
                            .await
                            .expect("record the serving account");
                    }
                    drop(built);
                    astra_park_owned(&lease, provider, INITIAL_MODEL, "b").await;
                    if restart {
                        assert!(
                        crate::worker::worker_limit_wait_tests::resume_quota_choice_with_factory(
                            &lease,
                            &run,
                            &(
                                provider.into(),
                                "b".into(),
                                Some(INITIAL_MODEL.into()),
                                "weekly".into(),
                                false
                            ),
                            factory.as_ref()
                        )
                        .await
                        .expect("reset after startup")
                    );
                    } else {
                        let resolver = DaemonProviderRebindResolver::new(
                            lease.clone(),
                            run.clone(),
                            factory.clone(),
                            initial.clone(),
                            crate::worker::WebCapabilityDegrade::default(),
                        );
                        resolver.revalidate_resume().await.expect("reset admission");
                        resolver
                            .refresh(INITIAL_MODEL, "{}")
                            .await
                            .expect("cached route")
                            .expect("target");
                        assert_eq!(
                            resolver
                                .dispatch_budget(
                                    provider,
                                    INITIAL_MODEL,
                                    Some(&haider_protocol::ids::CredentialAlias::new("b")),
                                    4096,
                                    0
                                )
                                .await
                                .expect("cached dispatch"),
                            4096
                        );
                    }
                    let pair = f
                        .hub
                        .run_output_pair(&f.session, &run)
                        .await
                        .expect("read")
                        .expect("pair");
                    assert!(pair.quota_budget_owned);
                    assert_eq!(pair.model_catalog_key.as_deref(), Some(producer.as_str()));
                    assert_eq!(pair.max_tokens, 4096, "save the original ceiling");
                    assert_eq!(
                        quota_pair_dispatch(&lease, &initial)
                            .await
                            .expect("second resolver dispatch"),
                        4096
                    );
                    assert!(
                        f.hub
                            .session_metadata(&f.session)
                            .await
                            .expect("read")
                            .expect("metadata")
                            .model_catalog_key
                            .is_none(),
                        "run admission must preserve the next-turn choice"
                    );
                    // A previously admitted private record without a producer still refuses.
                    let mut old = initial.clone();
                    pair.restore_metadata(&mut old).expect("restore");
                    old.model_catalog_key = None;
                    lease
                        .commit_quota_resolved_route(
                            &run,
                            &old,
                            Some("b"),
                            pair.latest_rebind_seq,
                            4096,
                        )
                        .await
                        .expect("old admission");
                    let old_resolver = DaemonProviderRebindResolver::new(
                        lease.clone(),
                        run.clone(),
                        factory.clone(),
                        initial.clone(),
                        crate::worker::WebCapabilityDegrade::default(),
                    );
                    old_resolver
                        .parked_account_resume_cause(
                            Some(&haider_protocol::ids::CredentialAlias::new("b")),
                            None,
                        )
                        .await
                        .expect("old reset");
                    old_resolver
                        .revalidate_resume()
                        .await
                        .expect("old admission");
                    old_resolver
                        .refresh(INITIAL_MODEL, "{}")
                        .await
                        .expect("old route");
                    assert!(
                        quota_pair_dispatch(&lease, &initial).await.is_err(),
                        "a fresh resolution cannot retag a prior quota admission"
                    );
                    drop(old_resolver);
                    drop(factory);
                    rows += 1;
                    drop(lease);
                    f.close().await;
                }
            }
        }
    }
    assert_eq!(rows, 24);
    println!("QUOTA-DISPATCH same-model-reset rows={rows}");
}

#[tokio::test]
async fn quota_first_wait_rejects_replaced_or_removed_custom_account_before_resolution() {
    use crate::worker::ProviderFactory as _;
    for removed in [false, true] {
        let mut f = Fixture::custom_with_recovery(
            vec![Ok(compatible_listing(
                ProviderApiFamilyWire::OpenAiChatCompletions,
                INITIAL_MODEL,
                false,
            ))],
            None,
            false,
        )
        .await;
        publish_b(&f).await;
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
        let mut initial = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("read")
            .expect("metadata");
        assert!(initial.model_catalog_key.is_none());
        let run = RunId::new("rebind-test-run");
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let factory = AccountsProviderFactory::new_with_management(
            facade.snapshot.clone(),
            facade.management.clone(),
            VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
            TuningRecordingBuilder::new(),
        );
        let built = factory.resolve_for_turn(&initial).await.expect("resolve");
        assert_eq!(built.account_alias.as_deref(), Some("b"));
        assert!(built.model_catalog_key.is_some());
        // A previous turn may already have observed the same default alias.
        initial.resolved_route_seen = true;
        initial.resolved_route_alias = built.account_alias.clone();
        lease
            .commit_turn_provider_route(&run, &initial, &built)
            .await
            .expect("record the serving account");
        astra_park_owned(&lease, CUSTOM, INITIAL_MODEL, "b").await;

        f.actor.shutdown().await;
        let mut view = facade.management.read().expect("snapshot");
        if removed {
            view.descriptors.retain(|d| d.alias.as_str() != "b");
        } else {
            view.descriptors
                .iter_mut()
                .find(|d| d.alias.as_str() == "b")
                .expect("B")
                .incarnation += 1;
        }
        facade
            .management
            .publish_accounts(view.revision + 1, view.descriptors);
        let recovered = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("read")
            .expect("metadata");
        assert!(recovered.model_catalog_key.is_none());
        let resolver = crate::worker::provider_rebind::DaemonProviderRebindResolver::new(
            lease.clone(),
            run,
            Arc::new(factory),
            recovered,
            crate::worker::WebCapabilityDegrade::default(),
        );
        let error = resolver
            .revalidate_resume()
            .await
            .expect_err("the first wait owns the original account");
        drop(resolver);
        assert!(
            error.message.contains(if removed {
                "no matching account"
            } else {
                "no longer matches"
            }),
            "{error:?}"
        );
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_restores_cleared_catalog_only_from_owned_facts() {
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for (label, update) in [
            ("owned-cache", Update::Same),
            ("larger-cache", Update::Grow),
            ("missing-cache", Update::Same),
            ("output-missing", Update::MissingOutput),
            ("context-missing", Update::MissingContext),
            ("hidden", Update::Hidden),
            ("removed", Update::Missing),
            ("rejected", Update::Rejected),
            ("unsupported", Update::Unsupported),
        ] {
            let (mut f, lease, initial) = fixture_mode(update, false, false, mode).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit choice");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("cached route");
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let key = facade
                .management
                .read()
                .expect("view")
                .catalog_key_for_account(PROVIDER, Some("b"))
                .expect("B owner");
            let admitted = f
                .store
                .provider_models(key.clone().into())
                .await
                .expect("read")
                .expect("B cache");
            publish_b(&f).await;
            f.actor.shutdown().await;
            // Model a restarted reader: exact negative evidence remains,
            // while positive facts must be hydrated from the owned durable row.
            let scope = catalog_scope(&f, PROVIDER);
            let context = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .clone()
                .expect("bound facts");
            context.cache.lock().expect("facts").facts.remove(&scope);
            if matches!(update, Update::Rejected | Update::Unsupported) {
                // A previous positive cache cannot outrank current negative evidence.
                f.store
                    .put_provider_models(
                        key.clone().into(),
                        admitted.models_json,
                        admitted.etag,
                        admitted.fetched_at_ms,
                    )
                    .await
                    .expect("old owned cache");
            }
            if label == "missing-cache" {
                f.store
                    .delete_provider_models(key.into())
                    .await
                    .expect("remove cache");
            }
            let source = facade
                .management
                .catalog_models
                .lock()
                .expect("catalog source")
                .clone()
                .expect("bound catalog source");
            source.replace(
                PROVIDER.into(),
                crate::provider_registry::ProviderInventory::NeverFetched,
            );
            let mut view = facade.management.read().expect("view");
            let profile = view
                .catalog_profiles
                .get(PROVIDER)
                .expect("profile")
                .clone();
            let summary = view
                .providers
                .iter_mut()
                .find(|row| row.provider == PROVIDER)
                .expect("provider");
            let scope = summary.catalog_scope.clone();
            *summary = crate::provider_registry::summary_without_discovery(&profile, true);
            summary.catalog_scope = scope;
            assert!(matches!(
                summary.inventory,
                haider_rpc::ModelInventoryWire::Static
            ));
            view.catalog_owners.remove(PROVIDER);
            facade.management.publish(
                view.revision + 1,
                view.descriptors,
                view.providers,
                view.catalog_owners,
                view.catalog_profiles,
            );
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("read")
                .expect("pair");
            let cached = resolver
                .dispatch_budget(
                    &pair.provider,
                    pair.model_coordinate(),
                    Some(&haider_protocol::ids::CredentialAlias::new("b")),
                    4096,
                    0,
                )
                .await;
            let fresh = quota_pair_dispatch(&lease, &initial).await;
            if matches!(
                label,
                "owned-cache" | "larger-cache" | "context-missing" | "output-missing"
            ) {
                assert_eq!(
                    cached.expect("current owned cache"),
                    4096,
                    "{mode:?}/{label}"
                );
                assert_eq!(
                    fresh.expect("fresh resolver owned cache"),
                    4096,
                    "{mode:?}/{label}"
                );
            } else {
                assert!(
                    cached.is_err() && fresh.is_err(),
                    "{mode:?}/{label}: {cached:?}/{fresh:?}"
                );
            }
            rows += 1;
            drop(lease);
            f.close().await;
        }
    }
    assert_eq!(rows, 27);
    println!("QUOTA-DISPATCH cleared-catalog rows={rows}");
}

#[tokio::test]
async fn astra_r16_current_negative_facts_before_summary_publication() {
    let mut failures = Vec::new();
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for publish_a in [false, true] {
            for update in [Update::Unsupported, Update::Rejected] {
                let (f, lease, initial) = fixture_mode(update, false, publish_a, mode).await;
                let resolver =
                    quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
                resolver.revalidate_resume().await.expect("valid admission");
                resolver
                    .refresh(&initial.model, "{}")
                    .await
                    .expect("route")
                    .expect("target");
                let pair = f
                    .hub
                    .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                    .await
                    .expect("pair read")
                    .expect("pair");
                let facade = f.hub.accounts().expect("facade").expect("accounts");
                let pause = catalog_facts::install_publication_probe(&facade.management, false);
                let refresh = f.begin_refresh_for("b").await;
                f.discoverer.release.notify_one();
                tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
                    .await
                    .expect("raw facts changed before summary publication");
                let facade = f.hub.accounts().expect("facade").expect("accounts");
                let raw = facade.management.catalog_inventory(PROVIDER);
                let old_view = facade.management.read().expect("summary");
                let key = old_view
                    .catalog_key_for_account(PROVIDER, Some("b"))
                    .expect("B owner");
                assert!(
                    !old_view.has_negative_catalog_evidence(&key),
                    "summary has not published the new facts"
                );
                let current_evidence = facade
                    .management
                    .project_catalog_evidence(&old_view.descriptors, &old_view.catalog_profiles);
                assert!(
                    current_evidence.contains_key(&key),
                    "the exact account already has current negative evidence"
                );
                let cached = resolver
                    .dispatch_budget(
                        &pair.provider,
                        pair.model_coordinate(),
                        Some(&haider_protocol::ids::CredentialAlias::new("b")),
                        4096,
                        0,
                    )
                    .await;
                let fresh = quota_pair_dispatch(&lease, &initial).await;
                // Use the production primary request builder and record the
                // request delivered to the in-process synthetic provider.
                let recording = Arc::new(haider_provider::FakeProvider::new(vec![
                    haider_provider::FakeStep::Finish {
                        reason: haider_protocol::provider::FinishReason::EndTurn,
                    },
                ]));
                let mut config = haider_core::HarnessConfig::for_session(
                    f.session.clone(),
                    haider_protocol::ids::DeviceId::new("astra-r16"),
                    0,
                    f.store.worker_generation(),
                );
                config.model = pair.model_coordinate().to_owned();
                config.max_tokens = 4096;
                config.reserved_output_tokens = 4096;
                config.context_window = Some(32768);
                config.usage_scope.provider = pair.provider.clone();
                config.usage_scope.model = pair.model_coordinate().to_owned();
                config.usage_account = Some(haider_protocol::ids::CredentialAlias::new("b"));
                config.provider_rebind_resolver = Some(Arc::new(resolver));
                let (actor, handle) = haider_core::HarnessActor::new(
                    config,
                    recording.clone(),
                    Arc::new(haider_core::MemoryStore::new()),
                );
                let task = tokio::spawn(actor.run());
                let turn = handle
                    .submit_committed_turn(haider_core::SubmitCommittedTurn {
                        run_id: RunId::new("rebind-test-run"),
                        messages: vec![haider_provider::Message::user_text(
                            "Check current account catalog",
                        )],
                    })
                    .await
                    .expect("submit");
                let outcome = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, turn.wait())
                    .await
                    .expect("actor finishes")
                    .expect("outcome");
                let requests = recording.requests();
                let sent = requests
                    .iter()
                    .map(|request| request.max_tokens)
                    .collect::<Vec<_>>();
                handle.stop().await.expect("stop actor");
                task.await.expect("actor joins");
                println!(
                    "ASTRA-R16-INFERENCE mode={mode:?} foreign_summary={publish_a} update={update:?} state={:?} sent={sent:?}",
                    outcome.state
                );
                if !requests.is_empty() {
                    failures.push(format!(
                        "{mode:?}/{publish_a}/{update:?}/primary sent={sent:?}"
                    ));
                }
                rows += 1;
                pause.release.notify_one();
                let response = refresh.await.expect("refresh completes");
                let published = quota_pair_dispatch(&lease, &initial).await;
                for (path, result) in [("cached", cached), ("fresh", fresh)] {
                    let pass = result
                        .as_ref()
                        .is_err_and(|error| error.message.contains("catalog"));
                    println!(
                        "ASTRA-R16-PUBLICATION mode={mode:?} foreign_summary={publish_a} update={update:?} path={path} raw={raw:?} result={result:?} published={published:?} response={response:?} pass={pass}"
                    );
                    if !pass {
                        failures.push(format!(
                            "{mode:?}/{publish_a}/{update:?}/{path}: {result:?}"
                        ));
                    }
                    rows += 1;
                }
                assert!(published.is_err(), "published negative facts refuse");
                drop(lease);
                f.close().await;
            }
        }
    }
    println!("ASTRA-R16-PUBLICATION rows={rows} wrong={}", failures.len());
    assert!(
        failures.is_empty(),
        "negative account facts before summary publication: {failures:?}"
    );
}

fn catalog_scope(f: &Fixture, provider: &str) -> String {
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    let view = facade.management.read().expect("view");
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    let descriptor = view
        .descriptors
        .iter()
        .find(|row| row.provider == provider && row.alias.as_str() == "b");
    catalog_evidence_scope(
        &catalog_producer_for_profile(
            &context.profile,
            view.catalog_profiles.get(provider).expect("profile"),
            descriptor,
        )
        .expect("producer"),
    )
}

#[tokio::test]
async fn quota_dispatch_ignores_summary_catalog_facts_in_both_directions() {
    let (mut f, lease, initial) = fixture_mode_catalogs(
        vec![
            Ok(catalog(16384)),
            Ok(catalog(8192)),
            Update::Rejected.catalog(),
            Ok(catalog(8192)),
        ],
        false,
        false,
        BoundaryMode::Native,
    )
    .await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("cached route");
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    let positive_summary = facade.management.read().expect("positive summary");
    publish_b(&f).await;
    let negative_summary = facade.management.read().expect("negative summary");
    // Deliberately disagree, including the summary's frozen evidence map.
    *facade.management.inner.lock().expect("summary") = positive_summary;
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "positive summary must not overrule exact-account rejection"
    );
    publish_b(&f).await;
    f.actor.shutdown().await;
    *facade.management.inner.lock().expect("summary") = negative_summary;
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("positive current facts ignore negative summary"),
        4096
    );
    {
        let mut summary = facade.management.inner.lock().expect("summary");
        let row = summary
            .providers
            .iter_mut()
            .find(|row| row.provider == PROVIDER)
            .expect("provider");
        row.model_details.clear();
        row.models.clear();
        row.default_model = None;
    }
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("summary membership is not dispatch authority"),
        4096
    );
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn quota_dispatch_failed_publication_keeps_current_facts_fenced() {
    for update in [
        Update::Same,
        Update::Missing,
        Update::Hidden,
        Update::MissingLimits,
        Update::Unsupported,
        Update::Rejected,
    ] {
        let (f, lease, initial) = fixture(update, false, true).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("cached route");
        let facade = f.hub.accounts().expect("accounts").expect("facade");
        let pause = catalog_facts::install_publication_probe(&facade.management, true);
        let refresh = f.begin_refresh_for("b").await;
        f.discoverer.release.notify_one();
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
            .await
            .expect("publication pending");
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "{update:?}: pending publication refuses"
        );
        pause.release.notify_one();
        let _ = refresh.await.expect("failed publication completes");
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "{update:?}: failed publication must not enable an old positive catalog"
        );
        if matches!(update, Update::Same) {
            assert!(
                refresh_b_with(&f, Err(CatalogError::NotModified))
                    .await
                    .is_err(),
                "a failed publication cannot recover by reusing retained positive rows"
            );
            assert!(
                quota_pair_dispatch(&lease, &initial).await.is_err(),
                "not-modified cannot complete the failed publication"
            );
        }
        refresh_b_with(&f, Ok(catalog(8192)))
            .await
            .expect("fresh catalog completes recovery");
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("fresh facts recover"),
            4096
        );
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_failed_durable_deletion_keeps_negative_facts_fenced() {
    for publish_a in [false, true] {
        let (f, lease, initial) = fixture(Update::Rejected, false, publish_a).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("cached route");
        let facade = f.hub.accounts().expect("accounts").expect("facade");
        let key = facade
            .management
            .read()
            .expect("view")
            .catalog_key_for_account(PROVIDER, Some("b"))
            .expect("key");
        catalog_facts::install_deletion_failure(key.clone());
        publish_b(&f).await;
        assert!(
            f.store
                .provider_models(key.into())
                .await
                .expect("read")
                .is_some(),
            "fault retains old durable positives"
        );
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "failed deletion cannot resurrect the durable catalog"
        );
        assert!(
            refresh_b_with(&f, Err(CatalogError::NotModified))
                .await
                .is_err(),
            "failed deletion cannot reuse older cache through not-modified"
        );
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "old positive cache must stay refused after not-modified"
        );
        refresh_b_with(&f, Ok(catalog(8192)))
            .await
            .expect("fresh catalog replaces retired rows");
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("fresh facts recover"),
            4096
        );
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_private_catalog_rejection_forms_before_publication() {
    for (label, result) in [
        ("unauthorized", Err(CatalogError::Unauthorized)),
        ("empty", Err(CatalogError::Empty)),
        (
            "unsupported-404",
            Err(CatalogError::Unsupported {
                reason: "HTTP 404".into(),
            }),
        ),
        (
            "unsupported-405",
            Err(CatalogError::Unsupported {
                reason: "HTTP 405".into(),
            }),
        ),
    ] {
        let f = Fixture::custom_with_recovery(custom_listings_with(result), None, false).await;
        let (f, lease, initial) = admit_fixture(f, false, false, BoundaryMode::Native).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("cached route");
        let facade = f.hub.accounts().expect("accounts").expect("facade");
        let pause = catalog_facts::install_publication_probe(&facade.management, false);
        let refresh = f.begin_refresh_for("b").await;
        f.discoverer.release.notify_one();
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
            .await
            .expect("publication pending");
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "{label}: private catalog must refuse before publication"
        );
        pause.release.notify_one();
        let _ = refresh.await.expect("published");
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "{label}: published rejection must still refuse"
        );
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn quota_dispatch_nonretryable_credential_failure_before_publication() {
    let (f, lease, initial) = fixture(Update::Same, false, false).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("cached route");
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    // A malformed synthetic vault entry reaches the production nonretryable
    // credential branch, without asking discovery or any external provider.
    facade
        .vault
        .as_ref()
        .expect("synthetic vault")
        .put(
            &CredentialAlias::new("b"),
            b"invalid-synthetic-oauth-bundle",
        )
        .expect("synthetic credential failure");
    let pause = catalog_facts::install_publication_probe(&facade.management, false);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    f.actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: PROVIDER.into(),
            account_alias: Some(CredentialAlias::new("b")),
            completed: ProviderModelsRefreshCompletion::internal(sender),
        })
        .await
        .expect("refresh");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
        .await
        .expect("credential evidence before publication");
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "nonretryable credential evidence must refuse before publication"
    );
    pause.release.notify_one();
    receiver
        .await
        .expect("completed")
        .expect_err("nonretryable synthetic credential failure");
    assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
    drop(lease);
    f.close().await;
}

#[derive(Debug)]
struct PausedReplayRejection {
    requests: StdMutex<Vec<TurnRequest>>,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl Provider for PausedReplayRejection {
    async fn capabilities(&self) -> haider_protocol::provider::CapabilityDoc {
        haider_provider::FakeProvider::new(Vec::new())
            .capabilities()
            .await
    }
    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().expect("record request").push(request);
        self.reached.notify_one();
        self.release.notified().await;
        Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "synthetic replay rejection",
        ))
    }
}

#[tokio::test]
async fn quota_compaction_replay_and_fallback_refuse_current_negative_before_publication() {
    for fallback in [false, true] {
        for update in [Update::Unsupported, Update::Rejected] {
            let (f, lease, initial) = fixture(update, false, true).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("cached route");
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("read")
                .expect("pair");
            let provider = Arc::new(PausedReplayRejection {
                requests: StdMutex::new(Vec::new()),
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            let work_lease = lease.clone();
            let work_provider = provider.clone();
            let mut start = Some(move || {
                tokio::spawn(async move {
                    crate::worker::quota_compaction_test_support::compact(
                        work_lease,
                        work_provider,
                        &pair.provider,
                        pair.model_coordinate(),
                    )
                    .await
                })
            });
            let mut work = if fallback {
                Some(start.take().expect("start")())
            } else {
                None
            };
            if fallback {
                tokio::time::timeout(
                    haider_platform::TEST_WAIT_TIMEOUT,
                    provider.reached.notified(),
                )
                .await
                .expect("first replay uses valid catalog");
            }
            let facade = f.hub.accounts().expect("accounts").expect("facade");
            let pause = catalog_facts::install_publication_probe(&facade.management, false);
            let refresh = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
                .await
                .expect("negative before publication");
            if fallback {
                provider.release.notify_one();
            } else {
                work = Some(start.take().expect("start")());
            }
            let result =
                tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, work.expect("work"))
                    .await
                    .expect("compaction completes")
                    .expect("join");
            assert!(
                matches!(result, Err(haider_core::ContextCompactionError::Failure(ref error)) if error.message.contains("catalog")),
                "fallback={fallback}/{update:?}: {result:?}"
            );
            assert_eq!(
                provider.requests.lock().expect("requests").len(),
                usize::from(fallback),
                "no compaction request after negative account evidence"
            );
            pause.release.notify_one();
            let _ = refresh.await.expect("published");
            drop(lease);
            f.close().await;
        }
    }
}

#[tokio::test]
async fn quota_primary_delegated_cross_provider_and_private_catalog_refuse_before_publication() {
    for path in ["delegated", "cross-provider", "private-catalog"] {
        for update in [Update::Unsupported, Update::Rejected] {
            let (f, lease, initial) = if path == "private-catalog" {
                let f = Fixture::custom_with_recovery(
                    custom_listings_with(update.catalog()),
                    None,
                    false,
                )
                .await;
                admit_fixture(f, false, false, BoundaryMode::Native).await
            } else {
                fixture(update, path == "cross-provider", true).await
            };
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("cached route");
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("read")
                .expect("pair");
            let facade = f.hub.accounts().expect("accounts").expect("facade");
            let pause = catalog_facts::install_publication_probe(&facade.management, false);
            let refresh = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, pause.reached.notified())
                .await
                .expect("publication pending");
            let recording = Arc::new(haider_provider::FakeProvider::new(vec![
                haider_provider::FakeStep::Finish {
                    reason: haider_protocol::provider::FinishReason::EndTurn,
                },
            ]));
            let mut config = haider_core::HarnessConfig::for_session(
                f.session.clone(),
                haider_protocol::ids::DeviceId::new("quota-sibling"),
                0,
                f.store.worker_generation(),
            );
            if path == "delegated" {
                config.agent_id = Some(haider_protocol::ids::AgentId::new("delegated-worker"));
                config.branch_id = Some(haider_protocol::ids::BranchId::new("delegated-branch"));
            }
            config.model = pair.model_coordinate().to_owned();
            config.max_tokens = 4096;
            config.reserved_output_tokens = 4096;
            config.context_window = Some(32768);
            config.usage_scope.provider = pair.provider.clone();
            config.usage_scope.model = pair.model_coordinate().to_owned();
            config.usage_account = Some(CredentialAlias::new("b"));
            config.provider_rebind_resolver = Some(Arc::new(resolver));
            let (actor, handle) = haider_core::HarnessActor::new(
                config,
                recording.clone(),
                Arc::new(haider_core::MemoryStore::new()),
            );
            let task = tokio::spawn(actor.run());
            let turn = handle
                .submit_committed_turn(haider_core::SubmitCommittedTurn {
                    run_id: RunId::new("rebind-test-run"),
                    messages: vec![Message::user_text("Check current catalog")],
                })
                .await
                .expect("submit");
            let outcome = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, turn.wait())
                .await
                .expect("bounded actor")
                .expect("outcome");
            assert_eq!(
                outcome.state,
                haider_protocol::state::RunState::Errored,
                "{path}/{update:?}"
            );
            assert!(
                recording.requests().is_empty(),
                "{path}/{update:?}: no inference while current catalog refuses"
            );
            handle.stop().await.expect("stop");
            task.await.expect("join");
            pause.release.notify_one();
            let _ = refresh.await.expect("published");
            drop(lease);
            f.close().await;
        }
    }
}

#[path = "restart_tests.rs"]
mod restart;

mod lifecycle_tests;
