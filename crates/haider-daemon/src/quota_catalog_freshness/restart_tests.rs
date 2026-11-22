//! Real SQLite close/reopen, production startup and outbound request regression.
use super::*;

pub(super) struct AstraR17ResolvedFactory;
#[async_trait::async_trait]
impl crate::worker::ProviderFactory for AstraR17ResolvedFactory {
    async fn resolve_for_turn(
        &self,
        _: &SessionMetadataV1,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        Err(HaiderError::new(
            ErrorCode::Internal,
            "restart probe unexpectedly requested a second provider resolution",
            false,
        ))
    }
}

pub(super) fn astra_r17_registry(
    dir: &std::path::Path,
) -> ProviderRegistry<Box<dyn ProviderRegistryStoreLike>> {
    let template = super::accounts_tests::test_provider_registry();
    ProviderRegistry::new(
        Box::new(JsonProviderRegistryStore::new(dir)) as Box<dyn ProviderRegistryStoreLike>,
        template.catalog_profiles().into_values().collect(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("synthetic durable registry")
}

pub(super) async fn astra_r17_reopen(
    f: Fixture,
    lease: HubStoreHandle,
    initial: &SessionMetadataV1,
    registry_dir: &std::path::Path,
    recover: bool,
) -> (Result<u64, HaiderError>, Vec<u64>) {
    reopen_with_routes(f, lease, initial, registry_dir, recover, false).await
}

pub(super) async fn reopen_with_routes(
    f: Fixture,
    lease: HubStoreHandle,
    initial: &SessionMetadataV1,
    registry_dir: &std::path::Path,
    recover: bool,
    all_routes: bool,
) -> (Result<u64, HaiderError>, Vec<u64>) {
    reopen_with_lifecycle(f, lease, initial, registry_dir, recover, all_routes, false).await
}

pub(super) async fn reopen_with_retained_lifecycle(
    f: Fixture,
    lease: HubStoreHandle,
    initial: &SessionMetadataV1,
    registry_dir: &std::path::Path,
) -> (Result<u64, HaiderError>, Vec<u64>) {
    reopen_with_lifecycle(f, lease, initial, registry_dir, false, true, true).await
}

async fn reopen_with_lifecycle(
    f: Fixture,
    lease: HubStoreHandle,
    initial: &SessionMetadataV1,
    registry_dir: &std::path::Path,
    recover: bool,
    all_routes: bool,
    retain_pending: bool,
) -> (Result<u64, HaiderError>, Vec<u64>) {
    use super::accounts_tests::{
        UnreachableGcloud, refresh_oauth_bundle_with_access, refresh_oauth_catalog,
    };
    let old = f.hub.accounts().expect("facade").expect("accounts");
    let mut descriptors = old.snapshot.lock().expect("descriptors").clone();
    if recover {
        for descriptor in &mut descriptors {
            descriptor.active = descriptor.alias.as_str() == "a";
        }
    }
    let provider_names = descriptors
        .iter()
        .map(|row| row.provider.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let descriptor_store = haider_accounts::JsonFileStore::new(f.dir.path());
    descriptor_store
        .save(&descriptors)
        .expect("persist synthetic accounts");
    let old_generation = f.store.worker_generation();
    drop(lease);
    let Fixture {
        dir,
        store,
        mut actor,
        hub,
        connection,
        session,
        discoverer,
        ..
    } = f;
    connection.close().await.expect("close connection");
    hub.shutdown().await.expect("close hub");
    actor.force_and_join().await;
    store.close().await.expect("close store");
    let (store, hub) = crate::session_hub::open_retention_test_hub(dir.path())
        .await
        .expect("real SQLite reopen");
    let lifecycle_pending = !store
        .pending_account_lifecycle_changes()
        .await
        .expect("lifecycle records")
        .is_empty();
    assert!(store.worker_generation() > old_generation);
    std::fs::copy(
        registry_dir.join("providers.json"),
        dir.path().join("providers.json"),
    )
    .expect("preserve exact synthetic registry file");
    let raw_vault = Arc::new(MemoryVault::new());
    let scoped = crate::profile_vault::ProfileVault::new(raw_vault.clone(), "catalog-owner-test");
    for alias in ["a", "b"] {
        let secret = if descriptors
            .iter()
            .any(|row| row.alias.as_str() == alias && row.auth_method == AuthMethod::OAuth)
        {
            refresh_oauth_bundle_with_access(alias.as_bytes())
                .encode()
                .expect("synthetic bundle")
        } else {
            zeroize::Zeroizing::new(alias.as_bytes().to_vec())
        };
        scoped
            .put(&CredentialAlias::new(alias), &secret)
            .expect("synthetic vault");
    }
    let mut runtime = AccountsRuntime::initialize(
        &store,
        &AccountsDependencies {
            vault: VaultProvision::Available(raw_vault),
            oauth_catalog: refresh_oauth_catalog(),
            model_discoverer: Some(discoverer.clone()),
            gcloud: Arc::new(UnreachableGcloud),
            ..AccountsDependencies::default()
        },
        dir.path(),
        "catalog-owner-test",
        "astra-r17-restart",
        "unused",
        &provider_names,
        true,
        None,
    )
    .await
    .expect("production account startup");
    hub.install_accounts(runtime.facade.clone())
        .expect("fresh facade");
    hub.install_creatable_providers(provider_names)
        .expect("providers");
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("new lease");
    if retain_pending {
        assert!(
            lifecycle_pending,
            "restart has a durable lifecycle obligation"
        );
        let authority = runtime
            .facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .as_ref()
            .expect("bound")
            .lifecycle
            .clone()
            .expect("authority");
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while authority.reconciliation_attempts() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("actual startup reconciliation attempted");
        assert!(
            !store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending after startup")
                .is_empty(),
            "unfinished lifecycle persistence must remain pending after restart"
        );
        println!("LIFECYCLE-UNFINISHED restart=refused reconciliation=attempted");
    } else if lifecycle_pending {
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !store
                .pending_account_lifecycle_changes()
                .await
                .expect("reconciled records")
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup finishes lifecycle reconciliation and publication");
    }
    let actual = quota_pair_dispatch(&lease, initial).await;
    let pair = hub
        .run_output_pair(&session, &RunId::new("rebind-test-run"))
        .await
        .expect("pair read")
        .expect("pair");
    let mut recovered = initial.clone();
    pair.restore_metadata(&mut recovered)
        .expect("restore admitted route");
    let mut sent = Vec::new();
    for delegated in [false, true]
        .into_iter()
        .take(if all_routes { 2 } else { 1 })
    {
        let resolver = crate::worker::provider_rebind::DaemonProviderRebindResolver::new(
            lease.clone(),
            RunId::new("rebind-test-run"),
            Arc::new(AstraR17ResolvedFactory),
            recovered.clone(),
            crate::worker::WebCapabilityDegrade::default(),
        );
        let recording = Arc::new(haider_provider::FakeProvider::new(vec![
            haider_provider::FakeStep::Finish {
                reason: haider_protocol::provider::FinishReason::EndTurn,
            },
        ]));
        let mut config = haider_core::HarnessConfig::for_session(
            session.clone(),
            haider_protocol::ids::DeviceId::new("astra-r17"),
            0,
            store.worker_generation(),
        );
        if delegated {
            config.agent_id = Some(haider_protocol::ids::AgentId::new(
                "lifecycle-restarted-agent",
            ));
            config.branch_id = Some(haider_protocol::ids::BranchId::new(
                "lifecycle-restarted-branch",
            ));
        }
        config.model = pair.model_coordinate().to_owned();
        config.max_tokens = 4096;
        config.reserved_output_tokens = 4096;
        config.context_window = Some(32768);
        config.usage_scope.provider = pair.provider.clone();
        config.usage_scope.model = pair.model_coordinate().to_owned();
        config.usage_account = Some(CredentialAlias::new("b"));
        config.provider_rebind_resolver = Some(Arc::new(resolver));
        let (harness, handle) = haider_core::HarnessActor::new(
            config,
            recording.clone(),
            Arc::new(haider_core::MemoryStore::new()),
        );
        let task = tokio::spawn(harness.run());
        let turn = handle
            .submit_committed_turn(haider_core::SubmitCommittedTurn {
                run_id: RunId::new("rebind-test-run"),
                messages: vec![haider_provider::Message::user_text(
                    "Check account catalog after restart",
                )],
            })
            .await
            .expect("submit");
        let outcome = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, turn.wait())
            .await
            .expect("turn completes")
            .expect("outcome");
        sent.extend(recording.requests().iter().map(|r| r.max_tokens));
        handle.stop().await.expect("stop harness");
        task.await.expect("join harness");
        println!(
            "ASTRA-R17-REOPEN delegated={delegated} generations={old_generation}->{} outcome={outcome:?}",
            store.worker_generation()
        );
    }
    if all_routes {
        let provider = Arc::new(haider_provider::FakeProvider::new(vec![]));
        let compact = crate::worker::quota_compaction_test_support::compact(
            lease.clone(),
            provider.clone(),
            &pair.provider,
            pair.model_coordinate(),
        )
        .await;
        assert!(compact.is_err(), "lifecycle restart compaction refuses");
        assert!(
            provider.requests().is_empty(),
            "no compaction inference after restart"
        );
    }
    if recover {
        assert!(
            actual
                .as_ref()
                .expect_err("pending restart refuses")
                .message
                .contains("account catalog is being refreshed; refresh or reselect")
        );
        tokio::time::timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            discoverer.started.notified(),
        )
        .await
        .expect("startup schedules exact-account refresh");
        let seen = discoverer
            .seen
            .lock()
            .expect("discovery requests")
            .last()
            .cloned()
            .expect("scheduled refresh");
        assert_eq!(
            seen.1.as_deref(),
            Some("b"),
            "refresh the pending inactive account, not the active account"
        );
        assert_eq!(
            seen.2, None,
            "pending catalog cannot send conditional validation"
        );
        discoverer.release.notify_one();
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !store
                .pending_account_catalog_updates()
                .await
                .expect("pending read")
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("successful scheduled refresh clears pending");
        assert_eq!(
            quota_pair_dispatch(&lease, initial)
                .await
                .expect("fresh catalog recovers"),
            4096
        );
    }
    drop(lease);
    hub.shutdown().await.expect("stop new hub");
    // Startup refresh stays deliberately paused in refusal rows. Cancel that
    // synthetic future rather than draining its full discovery deadline.
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        runtime.actor.take().expect("new actor").force_and_join(),
    )
    .await
    .expect("bounded fixture cleanup");
    store.close().await.expect("close new store");
    (actual, sent)
}

#[tokio::test]
async fn unfinished_account_catalog_update_survives_restart() {
    let mut wrong = Vec::new();
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for failure in [
            "durable-write",
            "publication",
            "crash-before-publication",
            "crash-before-write",
            "negative-write",
            "negative-and-delete",
            "deletion",
            "complete",
        ] {
            for update in [
                Update::Smaller,
                Update::Context,
                Update::Missing,
                Update::Hidden,
                Update::MissingLimits,
                Update::MissingOutput,
                Update::MissingContext,
                Update::ZeroOutput,
                Update::ZeroContext,
                Update::Same,
                Update::Grow,
                Update::Rejected,
                Update::Unsupported,
            ] {
                if failure == "durable-write"
                    && matches!(update, Update::Rejected | Update::Unsupported)
                {
                    continue;
                }
                if matches!(
                    failure,
                    "negative-write" | "negative-and-delete" | "deletion"
                ) && !matches!(update, Update::Rejected | Update::Unsupported)
                {
                    continue;
                }
                let registry_dir = tempfile::tempdir().expect("registry directory");
                let f = Fixture::start(
                    vec![Ok(catalog(16384)), Ok(catalog(8192)), update.catalog()],
                    None,
                    false,
                    PROVIDER,
                    AuthMethod::OAuth,
                    astra_r17_registry(registry_dir.path()),
                    None,
                )
                .await;
                let (mut f, lease, initial) = admit_fixture(f, false, false, mode).await;
                let resolver =
                    quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
                resolver.revalidate_resume().await.expect("admission");
                resolver
                    .refresh(&initial.model, "{}")
                    .await
                    .expect("resolve B")
                    .expect("B target");
                drop(resolver);
                let facade = f.hub.accounts().expect("facade").expect("accounts");
                if failure == "durable-write" {
                    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite"))
                        .expect("database");
                    db.execute_batch("CREATE TRIGGER astra_r17_write_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic catalog commit failure'); END;").expect("write failure");
                }
                if matches!(failure, "negative-write" | "negative-and-delete") {
                    std::fs::create_dir(registry_dir.path().join("providers.json.tmp"))
                        .expect("synthetic JSON write obstacle");
                }
                if matches!(failure, "negative-and-delete" | "deletion") {
                    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite"))
                        .expect("database");
                    db.execute_batch("CREATE TRIGGER astra_r17_delete_failure BEFORE DELETE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic catalog deletion failure'); END;").expect("deletion failure");
                }
                let pause = if failure == "crash-before-write" {
                    Some(catalog_facts::install_update_probe(
                        &facade.management,
                        false,
                    ))
                } else if matches!(failure, "publication" | "crash-before-publication") {
                    Some(catalog_facts::install_publication_probe(
                        &facade.management,
                        failure == "publication",
                    ))
                } else {
                    None
                };
                let refresh = f.begin_refresh_for("b").await;
                f.discoverer.release.notify_one();
                if let Some(pause) = pause {
                    tokio::time::timeout(
                        haider_platform::TEST_WAIT_TIMEOUT,
                        pause.reached.notified(),
                    )
                    .await
                    .expect("publication boundary");
                    assert!(
                        quota_pair_dispatch(&lease, &initial).await.is_err(),
                        "unfinished update refuses before restart"
                    );
                    if matches!(failure, "crash-before-publication" | "crash-before-write") {
                        let task = f.actor.task.take().expect("owned actor task");
                        task.abort();
                        assert!(task.await.expect_err("cancelled actor").is_cancelled());
                    } else {
                        pause.release.notify_one();
                    }
                }
                let response = refresh.await;
                let before = quota_pair_dispatch(&lease, &initial).await;
                if failure != "complete" {
                    assert!(
                        before.is_err(),
                        "failed update is fenced in original actor: {failure}/{update:?}: {before:?}"
                    );
                }
                if failure == "durable-write" {
                    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite"))
                        .expect("database");
                    db.execute_batch("DROP TRIGGER astra_r17_write_failure;")
                        .expect("remove synthetic obstacle before restart");
                }
                if matches!(failure, "negative-write" | "negative-and-delete") {
                    std::fs::remove_dir(registry_dir.path().join("providers.json.tmp"))
                        .expect("remove synthetic JSON obstacle");
                }
                if matches!(failure, "negative-and-delete" | "deletion") {
                    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite"))
                        .expect("database");
                    db.execute_batch("DROP TRIGGER astra_r17_delete_failure;")
                        .expect("remove synthetic delete obstacle");
                }
                let (actual, sent) =
                    astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
                let expected = if failure == "complete" {
                    update.expected()
                } else {
                    None
                };
                let pass = match expected {
                    Some(limit) => {
                        actual.as_ref().ok() == Some(&limit)
                            && sent.iter().all(|budget| *budget <= limit)
                            && sent.len() == 1
                    }
                    None => actual.is_err() && sent.is_empty(),
                };
                println!(
                    "ASTRA-R17-RESTART mode={mode:?} failure={failure} update={update:?} before={before:?} response={response:?} actual={actual:?} sent={sent:?} expected={expected:?} pass={pass}"
                );
                if !pass {
                    wrong.push(format!(
                        "{mode:?}/{failure}/{update:?}: {actual:?}/{sent:?}"
                    ));
                }
                rows += 1;
            }
        }
    }
    println!("ASTRA-R17-RESTART rows={rows} wrong={}", wrong.len());
    assert_eq!(rows, 207);
    assert!(
        wrong.is_empty(),
        "unfinished account catalog update survived incorrectly: {wrong:?}"
    );
}

#[tokio::test]
async fn startup_refreshes_the_exact_pending_account_and_recovers() {
    let registry_dir = tempfile::tempdir().expect("registry");
    let f = Fixture::start(
        vec![Ok(catalog(16384)), Ok(catalog(8192)), Ok(catalog(8192))],
        None,
        false,
        PROVIDER,
        AuthMethod::OAuth,
        astra_r17_registry(registry_dir.path()),
        None,
    )
    .await;
    let (f, lease, initial) = admit_fixture(f, false, false, BoundaryMode::Native).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    drop(resolver);
    // Startup will make A active while B remains the exact admitted account.
    let scope = catalog_scope(&f, PROVIDER);
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    let providers = astra_r17_registry(registry_dir.path());
    catalog_facts::begin_update(&f.store, &providers, &scope)
        .await
        .expect("durable pending");
    // The production startup restores the pending record into a fresh registry.
    drop(facade);
    let (actual, sent) = astra_r17_reopen(f, lease, &initial, registry_dir.path(), true).await;
    assert!(actual.is_err());
    assert!(sent.is_empty());
}

#[tokio::test]
async fn cold_reader_refuses_pending_catalog_even_when_positive_cache_is_empty() {
    let (f, lease, initial) = fixture(Update::Same, false, false).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    let scope = catalog_scope(&f, PROVIDER);
    f.store
        .set_account_catalog_update_pending(scope, true)
        .await
        .expect("pending");
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    context.cache.lock().expect("facts").facts.clear();
    let error = quota_pair_dispatch(&lease, &initial)
        .await
        .expect_err("old positive cannot hydrate while pending");
    assert!(
        error
            .message
            .contains("account catalog is being refreshed; refresh or reselect"),
        "{error:?}"
    );
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn not_modified_update_failure_remains_pending_after_restart() {
    let registry_dir = tempfile::tempdir().expect("registry");
    let f = Fixture::start(
        vec![
            Ok(catalog(16384)),
            Ok(catalog(8192)),
            Err(CatalogError::NotModified),
        ],
        None,
        false,
        PROVIDER,
        AuthMethod::OAuth,
        astra_r17_registry(registry_dir.path()),
        None,
    )
    .await;
    let (f, lease, initial) = admit_fixture(f, false, false, BoundaryMode::Native).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    drop(resolver);
    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
    db.execute_batch("CREATE TRIGGER not_modified_write_failure BEFORE UPDATE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic NotModified write failure'); END;").expect("write obstacle");
    let refresh = f.begin_refresh_for("b").await;
    f.discoverer.release.notify_one();
    assert!(refresh.await.expect("completion").is_err());
    db.execute_batch("DROP TRIGGER not_modified_write_failure;")
        .expect("remove obstacle");
    let (actual, sent) = astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
    assert!(
        actual
            .expect_err("pending NotModified refuses")
            .message
            .contains("account catalog is being refreshed")
    );
    assert!(sent.is_empty());
}

#[tokio::test]
async fn failed_negative_writes_for_empty_private_catalog_and_credentials_survive_restart() {
    for credential_failure in [false, true] {
        let registry_dir = tempfile::tempdir().expect("registry");
        let (provider, auth, template, results) = if credential_failure {
            (
                PROVIDER,
                AuthMethod::OAuth,
                super::super::accounts_tests::test_provider_registry(),
                vec![Ok(catalog(16384)), Ok(catalog(8192))],
            )
        } else {
            (
                CUSTOM,
                AuthMethod::ApiKey,
                Fixture::custom_registry(false),
                vec![
                    Ok(catalog(16384)),
                    Ok(catalog(8192)),
                    Err(CatalogError::Empty),
                ],
            )
        };
        let registry = ProviderRegistry::new(
            Box::new(JsonProviderRegistryStore::new(registry_dir.path()))
                as Box<dyn ProviderRegistryStoreLike>,
            template.catalog_profiles().into_values().collect(),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("durable registry");
        let f = Fixture::start(results, None, false, provider, auth, registry, None).await;
        let (f, lease, initial) = admit_fixture(f, false, false, BoundaryMode::Native).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve");
        drop(resolver);
        std::fs::create_dir(registry_dir.path().join("providers.json.tmp"))
            .expect("negative obstacle");
        let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
        db.execute_batch("CREATE TRIGGER fail_delete BEFORE DELETE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic delete failure'); END;").expect("delete obstacle");
        let response = if credential_failure {
            let facade = f.hub.accounts().expect("accounts").expect("facade");
            facade
                .vault
                .as_ref()
                .expect("vault")
                .put(
                    &CredentialAlias::new("b"),
                    b"invalid-synthetic-oauth-bundle",
                )
                .expect("invalid synthetic credential");
            let (sender, receiver) = tokio::sync::oneshot::channel();
            f.actor
                .commands()
                .send(AccountCommand::RefreshProviderModels {
                    provider: provider.into(),
                    account_alias: Some(CredentialAlias::new("b")),
                    completed: ProviderModelsRefreshCompletion::internal(sender),
                })
                .await
                .expect("refresh");
            receiver.await.expect("completion")
        } else {
            let refresh = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            refresh.await.expect("completion")
        };
        assert!(response.is_err());
        db.execute_batch("DROP TRIGGER fail_delete;")
            .expect("remove obstacle");
        std::fs::remove_dir(registry_dir.path().join("providers.json.tmp"))
            .expect("remove obstacle");
        let (actual, sent) = astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
        assert!(
            actual
                .expect_err("pending negative update refuses")
                .message
                .contains("account catalog is being refreshed")
        );
        assert!(sent.is_empty());
    }
}

#[tokio::test]
async fn quota_compaction_replay_and_fallback_refuse_catalog_while_update_pending() {
    for fallback in [false, true] {
        for update in [Update::Same, Update::Grow] {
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
            let scope = catalog_scope(&f, PROVIDER);
            f.store
                .set_account_catalog_update_pending(scope, true)
                .await
                .expect("durable pending");
            let facade = f.hub.accounts().expect("accounts").expect("facade");
            let context = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .clone()
                .expect("bound");
            context.cache.lock().expect("facts").facts.clear();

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
            drop(lease);
            f.close().await;
        }
    }
}

#[tokio::test]
async fn quota_primary_delegated_cross_provider_and_private_catalog_refuse_while_update_pending() {
    for path in ["delegated", "cross-provider", "private-catalog"] {
        for update in [Update::Same, Update::Grow] {
            let (f, lease, initial) = if path == "private-catalog" {
                let f = Fixture::custom_with_recovery(
                    vec![Ok(catalog(16384)), Ok(catalog(8192)), update.catalog()],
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
            let scope = catalog_scope(
                &f,
                if path == "private-catalog" {
                    CUSTOM
                } else {
                    PROVIDER
                },
            );
            f.store
                .set_account_catalog_update_pending(scope, true)
                .await
                .expect("durable pending");
            let facade = f.hub.accounts().expect("accounts").expect("facade");
            let context = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .clone()
                .expect("bound");
            context.cache.lock().expect("facts").facts.clear();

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
            drop(lease);
            f.close().await;
        }
    }
}

#[tokio::test]
async fn failed_management_publication_keeps_pending_after_restart() {
    let registry_dir = tempfile::tempdir().expect("registry");
    let f = Fixture::start(
        vec![Ok(catalog(16384)), Ok(catalog(8192)), Ok(catalog(8192))],
        None,
        false,
        PROVIDER,
        AuthMethod::OAuth,
        astra_r17_registry(registry_dir.path()),
        None,
    )
    .await;
    let (f, lease, initial) = admit_fixture(f, false, false, BoundaryMode::Native).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    drop(resolver);
    let facade = f.hub.accounts().expect("accounts").expect("facade");
    let management = facade.management.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = management.inner.lock().expect("view");
            panic!("synthetic publication lock failure");
        })
        .join()
        .is_err()
    );
    let refresh = f.begin_refresh_for("b").await;
    f.discoverer.release.notify_one();
    assert!(refresh.await.expect("completion").is_err());
    assert!(
        !f.store
            .pending_account_catalog_updates()
            .await
            .expect("pending")
            .is_empty()
    );
    let (actual, sent) = astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
    assert!(
        actual
            .expect_err("unpublished update refuses after restart")
            .message
            .contains("account catalog is being refreshed")
    );
    assert!(sent.is_empty());
}

#[tokio::test]
async fn astra_quota_resume_keeps_the_serving_accounts_catalog() {
    use crate::worker::provider_rebind::quota_choice_admission_tests::{
        astra_check_quota_budget, astra_park_owned, astra_start_owned,
    };
    use haider_protocol::ids::RunId;
    let mut failures = Vec::new();
    let mut rows = 0;
    for restart in [false, true] {
        for pin in [Some("b"), None] {
            for label in [
                "foreign-low",
                "foreign-high",
                "foreign-context",
                "foreign-missing",
                "foreign-hidden",
            ] {
                let b_limit = if label == "foreign-high" { 2048 } else { 8192 };
                let a_limit = if label == "foreign-low" { 1024 } else { 16384 };
                let mut foreign = catalog(a_limit);
                if label == "foreign-context" {
                    foreign.models[0].context_window = Some(2048);
                }
                if label == "foreign-missing" {
                    foreign.models[0].slug = "foreign-only-model".into();
                }
                if label == "foreign-hidden" {
                    foreign.models[0].visible = false;
                }
                let mut f = Fixture::new(
                    vec![Ok(catalog(a_limit)), Ok(catalog(b_limit)), Ok(foreign)],
                    pin,
                    false,
                )
                .await;
                f.publish_a().await;
                let sid = f.session.clone();
                let run = RunId::new("rebind-test-run");
                let original_generation = f.store.worker_generation();
                astra_start_owned(&f.hub, &sid, original_generation, BoundaryMode::Legacy).await;
                let lease = f
                    .hub
                    .acquire_worker_lease(sid.clone())
                    .await
                    .expect("lease");
                astra_park_owned(&lease, PROVIDER, INITIAL_MODEL, "b").await;
                let request = f.selection(false, None);
                let selected = f.admit(request).await;
                assert!(
                    matches!(selected, ResponseBody::SessionSelectModel { .. }),
                    "owned B selection: {selected:?}"
                );
                let original = f
                    .hub
                    .session_metadata(&sid)
                    .await
                    .expect("metadata")
                    .expect("typed");
                assert_eq!(original.account_alias.as_deref(), pin);
                let expected = 4096_u64.min(b_limit);
                assert_eq!(original.max_tokens, expected);
                let mut control = original.clone();
                let control_result = astra_check_quota_budget(&lease, &run, &mut control).await;
                assert!(control_result.is_ok(), "B control: {control_result:?}");
                assert_eq!(control.max_tokens, expected, "B control budget");
                f.publish_a().await;
                let facade = f.hub.accounts().expect("facade").expect("accounts");
                let view = facade.management.read().expect("view");
                let global = view
                    .providers
                    .iter()
                    .find(|row| row.provider == PROVIDER)
                    .expect("global");
                let mut scoped = view.clone();
                scoped.scope_catalog_for_account(PROVIDER, pin);
                let owned = scoped
                    .providers
                    .iter()
                    .find(|row| row.provider == PROVIDER)
                    .expect("B summary");
                let mut recovered = original.clone();
                let result;
                if restart {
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
                    actor.force_and_join().await;
                    store.close().await.expect("close store");
                    let (new_store, new_hub) =
                        crate::session_hub::open_retention_test_hub(dir.path())
                            .await
                            .expect("reopen store");
                    assert!(new_store.worker_generation() > original_generation);
                    // Same real account actor publication, reapplied to the reopened hub.
                    new_hub
                        .install_accounts(facade)
                        .expect("account snapshot after reopen");
                    new_hub
                        .install_creatable_providers(std::collections::BTreeSet::from([
                            PROVIDER.into()
                        ]))
                        .expect("providers");
                    let new_lease = new_hub
                        .acquire_worker_lease(sid.clone())
                        .await
                        .expect("new lease");
                    result = astra_check_quota_budget(&new_lease, &run, &mut recovered).await;
                    drop(new_lease);
                    new_hub.shutdown().await.expect("new hub shutdown");
                    new_store.close().await.expect("new store close");
                } else {
                    result = astra_check_quota_budget(&lease, &run, &mut recovered).await;
                    drop(lease);
                    f.close().await;
                }
                println!(
                    "ASTRA-CATALOG-QUOTA label={label} restart={restart} pin={pin:?} a_limit={a_limit} b_limit={b_limit} expected={expected} actual={} result={result:?} account={:?} global_scope={:?} owned_scope={:?}",
                    recovered.max_tokens,
                    recovered.account_alias,
                    global.catalog_scope,
                    owned.catalog_scope
                );
                rows += 1;
                if result.is_err() || recovered.max_tokens != expected {
                    failures.push(format!("{label}/restart={restart}/pin={pin:?}: expected {expected}, actual {}, result {result:?}", recovered.max_tokens));
                }
            }
        }
    }
    println!(
        "ASTRA-CATALOG-QUOTA rows={rows} failures={}",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "quota resume must use serving B catalog: {failures:?}"
    );
}

#[tokio::test]
async fn unsupported_retry_never_retires_an_unpersisted_rejection() {
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for keep_write_failure in [false, true] {
            let registry_dir = tempfile::tempdir().expect("registry");
            let f = Fixture::start(
                vec![
                    Ok(catalog(16384)),
                    Ok(catalog(8192)),
                    Err(CatalogError::Unauthorized),
                    Err(CatalogError::Unsupported {
                        reason: "synthetic retry".into(),
                    }),
                ],
                None,
                false,
                PROVIDER,
                AuthMethod::OAuth,
                astra_r17_registry(registry_dir.path()),
                None,
            )
            .await;
            let (f, lease, initial) = admit_fixture(f, false, false, mode).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("resolve");
            drop(resolver);
            let obstacle = registry_dir.path().join("providers.json.tmp");
            std::fs::create_dir(&obstacle).expect("negative write failure");
            let db =
                rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
            db.execute_batch("CREATE TRIGGER fail_negative_delete BEFORE DELETE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic delete failure'); END;").expect("deletion obstacle");
            let first = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            assert!(first.await.expect("rejected completion").is_err());
            assert!(
                !f.store
                    .pending_account_catalog_updates()
                    .await
                    .expect("pending")
                    .is_empty()
            );
            if !keep_write_failure {
                std::fs::remove_dir(&obstacle).expect("remove write obstacle");
            }
            let second = f.begin_refresh_for("b").await;
            f.discoverer.release.notify_one();
            let result = second.await.expect("unsupported retry completion");
            assert!(
                result.is_err(),
                "the stronger account rejection remains a refusal: {result:?}"
            );
            println!(
                "CATALOG-NEGATIVE-RETRY mode={mode:?} write_failure={keep_write_failure} response={result:?}"
            );
            if keep_write_failure {
                assert!(
                    !f.store
                        .pending_account_catalog_updates()
                        .await
                        .expect("pending retained")
                        .is_empty()
                );
                std::fs::remove_dir(&obstacle).expect("remove write obstacle");
            } else {
                assert!(
                    f.store
                        .pending_account_catalog_updates()
                        .await
                        .expect("durable negative completed")
                        .is_empty()
                );
            }
            db.execute_batch("DROP TRIGGER fail_negative_delete;")
                .expect("remove deletion obstacle");
            let (actual, sent) =
                astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
            assert!(
                actual.is_err(),
                "{mode:?}/{keep_write_failure}: rejection must survive restart"
            );
            assert!(sent.is_empty());
            rows += 1;
        }
    }
    assert_eq!(rows, 6);
    println!("CATALOG-NEGATIVE-RETRY rows={rows} wrong=0");
}
