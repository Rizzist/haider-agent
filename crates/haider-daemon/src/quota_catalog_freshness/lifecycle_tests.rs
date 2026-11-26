//! Account removal publication regressions supplied by Astra R18.
use super::restart::AstraR17ResolvedFactory;
use super::*;

async fn bind_actual_keyless_observation(
    f: &Fixture,
    lease: &HubStoreHandle,
    initial: &SessionMetadataV1,
) {
    use crate::worker::ProviderFactory as _;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    assert!(facade.snapshot.lock().expect("stored accounts").is_empty());
    let factory = AccountsProviderFactory::new_with_management(
        facade.snapshot.clone(),
        facade.management.clone(),
        VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
        TuningRecordingBuilder::new(),
    );
    let pair = f
        .hub
        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
        .await
        .expect("read")
        .expect("pair");
    let mut metadata = initial.clone();
    pair.restore_metadata(&mut metadata).expect("route");
    let resolved = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("real credential-free resolution");
    assert!(resolved.active_no_auth);
    assert!(resolved.account_incarnation.is_none());
    assert_eq!(resolved.account_alias.as_deref(), Some(CUSTOM));
    assert_eq!(resolved.model_catalog_key, pair.model_catalog_key);
    lease
        .commit_quota_resolved_route(
            &RunId::new("rebind-test-run"),
            &metadata,
            resolved.account_alias.as_deref(),
            pair.latest_rebind_seq,
            pair.budget_ceiling(),
        )
        .await
        .expect("observe synthetic target");
}

async fn astra_r18_record_primary(
    f: &Fixture,
    lease: &HubStoreHandle,
    initial: &SessionMetadataV1,
) -> Vec<u64> {
    lifecycle_record_request(f, lease, initial, false).await
}

async fn lifecycle_record_request(
    f: &Fixture,
    lease: &HubStoreHandle,
    initial: &SessionMetadataV1,
    delegated: bool,
) -> Vec<u64> {
    let pair = f
        .hub
        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
        .await
        .expect("pair read")
        .expect("pair");
    let mut metadata = initial.clone();
    pair.restore_metadata(&mut metadata).expect("restore");
    let serving_alias = metadata
        .resolved_route_alias
        .as_deref()
        .or(metadata.account_alias.as_deref())
        .map(CredentialAlias::new);
    let resolver = crate::worker::provider_rebind::DaemonProviderRebindResolver::new(
        lease.clone(),
        RunId::new("rebind-test-run"),
        Arc::new(AstraR17ResolvedFactory),
        metadata,
        crate::worker::WebCapabilityDegrade::default(),
    );
    let recording = Arc::new(haider_provider::FakeProvider::new(vec![
        haider_provider::FakeStep::Finish {
            reason: haider_protocol::provider::FinishReason::EndTurn,
        },
    ]));
    let mut config = haider_core::HarnessConfig::for_session(
        f.session.clone(),
        haider_protocol::ids::DeviceId::new("astra-r18"),
        0,
        f.store.worker_generation(),
    );
    if delegated {
        config.agent_id = Some(haider_protocol::ids::AgentId::new("lifecycle-delegated"));
        config.branch_id = Some(haider_protocol::ids::BranchId::new("lifecycle-branch"));
    }
    config.model = pair.model_coordinate().to_owned();
    config.max_tokens = 4096;
    config.reserved_output_tokens = 4096;
    config.context_window = Some(32768);
    config.usage_scope.provider = pair.provider.clone();
    config.usage_scope.model = pair.model_coordinate().to_owned();
    config.usage_account = serving_alias;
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
                "Check removed account route",
            )],
        })
        .await
        .expect("submit");
    let outcome = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, turn.wait())
        .await
        .expect("turn completion")
        .expect("outcome");
    let sent = recording.requests().iter().map(|r| r.max_tokens).collect();
    handle.stop().await.expect("stop");
    task.await.expect("join");
    println!("ASTRA-R18-PRIMARY delegated={delegated} outcome={outcome:?} sent={sent:?}");
    sent
}

#[tokio::test]
async fn astra_r18_account_remove_publication() {
    let mut wrong = Vec::new();
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for foreign_summary in [false, true] {
            for finalization_failure in [false, true] {
                for deletion_failure in [false, true] {
                    let (f, lease, initial) =
                        fixture_mode(Update::Same, false, foreign_summary, mode).await;
                    let resolver =
                        quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
                    resolver.revalidate_resume().await.expect("admission");
                    resolver
                        .refresh(&initial.model, "{}")
                        .await
                        .expect("resolve")
                        .expect("route");
                    assert_eq!(
                        astra_r18_record_primary(&f, &lease, &initial).await,
                        vec![4096],
                        "positive primary control"
                    );
                    let facade = f.hub.accounts().expect("facade").expect("accounts");
                    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite"))
                        .expect("database");
                    if finalization_failure {
                        db.execute_batch("CREATE TRIGGER astra_r18_finalize_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic remove publication failure'); END;").expect("finalize obstacle");
                    }
                    if deletion_failure {
                        db.execute_batch("CREATE TRIGGER astra_r18_prune_failure BEFORE DELETE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic cache prune failure'); END;").expect("prune obstacle");
                    }
                    let (sink, mut frames) = super::accounts_tests::channel_sink();
                    f.actor
                        .commands()
                        .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                            command_id: "astra-r18-remove-b".into(),
                            alias: "b".into(),
                            expected_revision: None,
                            route: LoginRoute {
                                request_id: haider_rpc::RequestId::new("astra-r18-remove-b"),
                                sink,
                            },
                        })))
                        .await
                        .expect("remove");
                    let response = tokio::time::timeout(
                        haider_platform::TEST_WAIT_TIMEOUT,
                        response_for(&mut frames, "astra-r18-remove-b"),
                    )
                    .await
                    .expect("remove completes");
                    assert!(
                        !facade
                            .snapshot
                            .lock()
                            .expect("current accounts")
                            .iter()
                            .any(|r| r.alias.as_str() == "b"),
                        "account was removed"
                    );
                    assert!(
                        facade
                            .vault
                            .as_ref()
                            .expect("vault")
                            .resolve(&CredentialAlias::new("b"))
                            .is_err(),
                        "synthetic account material removed"
                    );
                    let published_has_b = facade
                        .management
                        .read()
                        .expect("view")
                        .descriptors
                        .iter()
                        .any(|r| r.alias.as_str() == "b");
                    let pair = f
                        .hub
                        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                        .await
                        .expect("pair")
                        .expect("pair");
                    let cached = resolver
                        .dispatch_budget(
                            &pair.provider,
                            pair.model_coordinate(),
                            Some(&CredentialAlias::new("b")),
                            4096,
                            0,
                        )
                        .await;
                    let fresh = quota_pair_dispatch(&lease, &initial).await;
                    let sent = astra_r18_record_primary(&f, &lease, &initial).await;
                    let pending = f
                        .store
                        .pending_account_catalog_updates()
                        .await
                        .expect("pending");
                    let pass = cached.is_err() && fresh.is_err() && sent.is_empty();
                    println!(
                        "ASTRA-R18-REMOVE mode={mode:?} foreign_summary={foreign_summary} finalization_failure={finalization_failure} deletion_failure={deletion_failure} published_has_b={published_has_b} pending={pending:?} response={response:?} cached={cached:?} fresh={fresh:?} sent={sent:?} pass={pass}"
                    );
                    if !pass {
                        wrong.push(format!(
                            "{mode:?}/{foreign_summary}/{finalization_failure}/{deletion_failure}"
                        ));
                    }
                    rows += 1;
                    if finalization_failure {
                        db.execute_batch("DROP TRIGGER astra_r18_finalize_failure;")
                            .expect("cleanup");
                    }
                    if deletion_failure {
                        db.execute_batch("DROP TRIGGER astra_r18_prune_failure;")
                            .expect("cleanup");
                    }
                    drop(db);
                    drop(resolver);
                    drop(lease);
                    f.close().await;
                }
            }
        }
    }
    println!("ASTRA-R18-REMOVE rows={rows} wrong={}", wrong.len());
    assert!(
        wrong.is_empty(),
        "removed account must refuse before management publication: {wrong:?}"
    );
}

#[tokio::test]
async fn astra_r18_inactive_account_remove_publication() {
    let mut wrong = Vec::new();
    let mut rows = 0;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        for deletion_failure in [false, true] {
            let (f, lease, initial) = fixture_mode(Update::Same, false, false, mode).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("resolve")
                .expect("route");
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let (sink, mut frames) = super::accounts_tests::channel_sink();
            f.actor
                .commands()
                .send(AccountCommand::SetActive(Box::new(SetActiveJob {
                    command_id: "astra-r18-active-a".into(),
                    alias: "a".into(),
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("astra-r18-active-a"),
                        sink,
                    },
                })))
                .await
                .expect("activate A");
            let response = tokio::time::timeout(
                haider_platform::TEST_WAIT_TIMEOUT,
                response_for(&mut frames, "astra-r18-active-a"),
            )
            .await
            .expect("active response");
            assert!(
                matches!(response, ResponseBody::AccountSetActive { .. }),
                "{response:?}"
            );
            assert_eq!(
                quota_pair_dispatch(&lease, &initial)
                    .await
                    .expect("B keeps run despite next default A"),
                4096
            );
            assert_eq!(
                astra_r18_record_primary(&f, &lease, &initial).await,
                vec![4096],
                "benign active-account change"
            );
            let pair = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("pair")
                .expect("admitted");
            let mut recovered = initial.clone();
            pair.restore_metadata(&mut recovered)
                .expect("captured route");
            assert!(
                recovered.account_alias.is_none(),
                "run binding must not pin the next turn"
            );
            assert_eq!(recovered.resolved_route_alias.as_deref(), Some("b"));
            f.hub
                .validate_quota_admission(&mut recovered, None, 4096)
                .await
                .expect("pre-resolution admission retains B despite default A");
            assert!(recovered.account_alias.is_none());
            println!("QUOTA-DEFAULT pre-resolution mode={mode:?} budget=4096 pinned=false");
            let db =
                rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
            db.execute_batch("CREATE TRIGGER astra_r18_finalize_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic remove publication failure'); END;").expect("finalize obstacle");
            if deletion_failure {
                db.execute_batch("CREATE TRIGGER astra_r18_prune_failure BEFORE DELETE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic cache prune failure'); END;").expect("prune obstacle");
            }
            let (sink, mut frames) = super::accounts_tests::channel_sink();
            f.actor
                .commands()
                .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                    command_id: "astra-r18-inactive-remove-b".into(),
                    alias: "b".into(),
                    expected_revision: None,
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("astra-r18-inactive-remove-b"),
                        sink,
                    },
                })))
                .await
                .expect("remove B");
            let response = tokio::time::timeout(
                haider_platform::TEST_WAIT_TIMEOUT,
                response_for(&mut frames, "astra-r18-inactive-remove-b"),
            )
            .await
            .expect("remove response");
            assert!(
                !facade
                    .snapshot
                    .lock()
                    .expect("current")
                    .iter()
                    .any(|r| r.alias.as_str() == "b")
            );
            let actual = quota_pair_dispatch(&lease, &initial).await;
            let sent = astra_r18_record_primary(&f, &lease, &initial).await;
            let pass = actual.is_err() && sent.is_empty();
            println!(
                "ASTRA-R18-INACTIVE mode={mode:?} deletion_failure={deletion_failure} response={response:?} actual={actual:?} sent={sent:?} pass={pass}"
            );
            if !pass {
                wrong.push(format!("{mode:?}/{deletion_failure}"));
            }
            rows += 1;
            db.execute_batch("DROP TRIGGER astra_r18_finalize_failure;")
                .expect("cleanup");
            if deletion_failure {
                db.execute_batch("DROP TRIGGER astra_r18_prune_failure;")
                    .expect("cleanup");
            }
            drop(db);
            drop(resolver);
            drop(lease);
            f.close().await;
        }
    }
    println!("ASTRA-R18-INACTIVE rows={rows} wrong={}", wrong.len());
    assert!(
        wrong.is_empty(),
        "removed inactive account must refuse: {wrong:?}"
    );
}

/// Exercise the persistence ports used by removal, replacement/import, source
/// reconciliation and definitive credential changes. Management deliberately
/// retains the admitted account while the authoritative store changes.
#[tokio::test]
async fn lifecycle_changes_refuse_stale_ready_facts_for_all_request_routes() {
    let mut rows = 0;
    for change in [
        "removal",
        "api-key replacement",
        "oauth replacement",
        "import",
        "source identity",
        "credential expired",
        "credential revoked",
        "source gone",
        "optional auth account removal",
        "optional auth credential expired",
        "optional auth replacement",
        "provider removal",
        "provider configuration",
        "provider origin",
        "provider auth",
        "provider models",
    ] {
        for mode in [
            BoundaryMode::Native,
            BoundaryMode::Headless,
            BoundaryMode::Legacy,
        ] {
            let selected_provider = if change.starts_with("provider ")
                || change.starts_with("optional auth ")
                || change == "api-key replacement"
            {
                CUSTOM
            } else {
                PROVIDER
            };
            let (mut f, lease, initial) = if selected_provider == CUSTOM {
                let f = Fixture::custom_with_recovery(
                    vec![Ok(catalog(16384)), Ok(catalog(8192))],
                    None,
                    change.starts_with("optional auth "),
                )
                .await;
                admit_fixture(f, false, false, mode).await
            } else {
                fixture_mode(Update::Same, false, true, mode).await
            };
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admission");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("resolve");
            assert_eq!(
                lifecycle_record_request(&f, &lease, &initial, true).await,
                vec![4096],
                "{change}/{mode:?}: delegated route is usable before the change"
            );
            f.actor.shutdown().await;
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let view = facade.management.read().expect("published");
            let context = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .clone()
                .expect("bound");
            let authority = context.lifecycle.clone().expect("current membership");
            let descriptors = JsonFileStore::new(f.dir.path());
            descriptors
                .save(&view.descriptors)
                .expect("synthetic descriptors");
            let mut accounts = AccountStore::new(authority.wrap_descriptors(Box::new(descriptors)))
                .expect("accounts");
            let mut providers = ProviderRegistry::new(
                authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
                    StdMutex::new(view.catalog_profiles.values().cloned().collect()),
                ))),
                Vec::new(),
                Arc::new(CachedProviderModelSource::default()),
            )
            .expect("registry");
            let scope = authority.scope_for_account(
                &view.catalog_profiles[selected_provider],
                accounts.get(&CredentialAlias::new("b")),
            );
            let db =
                rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
            db.execute_batch("CREATE TRIGGER lifecycle_publication_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic lifecycle publication failure'); END;").expect("obstacle");
            let alias = CredentialAlias::new("b");
            match change {
                "removal" | "optional auth account removal" => {
                    accounts.remove(&alias).expect("remove");
                }
                "credential expired" | "optional auth credential expired" => accounts
                    .set_status(&alias, CredentialStatus::Expired)
                    .expect("expired"),
                "credential revoked" => accounts
                    .set_status(&alias, CredentialStatus::Revoked)
                    .expect("revoked"),
                "source gone" => accounts
                    .set_status(
                        &alias,
                        CredentialStatus::NeedsAttention {
                            reason:
                                haider_protocol::credential::CredentialAttentionReason::SourceGone,
                        },
                    )
                    .expect("source gone"),
                "provider removal" => {
                    providers
                        .remove_custom(selected_provider)
                        .expect("remove custom provider");
                }
                "provider configuration"
                | "provider origin"
                | "provider auth"
                | "provider models" => {
                    let profile = &view.catalog_profiles[selected_provider];
                    providers
                        .configure(ProviderConfigureInput {
                            provider: selected_provider.into(),
                            api_family: None,
                            origin: (change == "provider origin")
                                .then(|| "http://127.0.0.1:32114".into()),
                            auth_requirement: (change == "provider auth")
                                .then_some(ProviderAuthRequirementWire::None),
                            enabled: change != "provider configuration",
                            models: if change == "provider models" {
                                vec!["another-model".into()]
                            } else {
                                profile.configured_models.clone()
                            },
                            default_model: if change == "provider models" {
                                Some("another-model".into())
                            } else {
                                profile.default_model.clone()
                            },
                            response_open_timeout_ms: None,
                            chunk_idle_timeout_ms: None,
                            semantic_progress_timeout_ms: None,
                            trust: None,
                        })
                        .expect("configure provider");
                }
                _ => {
                    let mut next = accounts.get(&alias).expect("B").clone();
                    let identity = next
                        .account_identity
                        .get_or_insert_with(|| AccountIdentity {
                            subject_hash: None,
                            email: None,
                            display_name: None,
                            account_id: None,
                            plan: None,
                            issuer: Some("synthetic-issuer".into()),
                            captured_at: 1,
                            verified: true,
                        });
                    identity.account_id = Some(format!("synthetic-{change}"));
                    identity.subject_hash = Some(format!("synthetic-{change}"));
                    next.credential_digest = Some(format!("synthetic-{change}"));
                    if change == "source identity" {
                        accounts
                            .prepare_source_replacement(&next)
                            .expect("live source");
                    } else {
                        accounts.prepare_replacement(&next).expect("before vault");
                        authority
                            .guard_vault(facade.vault.clone().expect("vault"))
                            .put(&alias, b"synthetic replacement material")
                            .expect("successful replacement write");
                    }
                    assert!(
                        f.store
                            .pending_account_lifecycle_changes()
                            .await
                            .expect("pending")
                            .iter()
                            .any(|(s, _)| s == &scope),
                        "{change}: fence before vault"
                    );
                    if change == "source identity" {
                        accounts
                            .reconcile_identity(
                                &alias,
                                next.account_identity,
                                next.credential_digest,
                            )
                            .expect("source identity reconciliation");
                    } else {
                        accounts.replace(next).expect("replace");
                    }
                }
            }
            if let Some(descriptor) = accounts.get(&alias)
                && let Some(profile) = providers.get(selected_provider)
            {
                let incoming = authority.scope_for_account(profile, Some(descriptor));
                assert!(
                    f.store
                        .pending_account_lifecycle_changes()
                        .await
                        .expect("incoming scope")
                        .iter()
                        .any(|(scope, _)| scope == &incoming),
                    "{change}/{mode:?}: incoming scope must also stay pending"
                );
                let mut prospective = view.clone();
                prospective.descriptors = accounts.list().to_vec();
                prospective.catalog_profiles = providers.catalog_profiles();
                assert!(
                    facade
                        .management
                        .account_catalog(&prospective, selected_provider, Some("b"), &f.store)
                        .await
                        .is_err(),
                    "{change}/{mode:?}: a partial publication cannot admit the incoming target"
                );
            }
            assert!(
                f.store.advance_management_revision().await.is_err(),
                "real SQLite publication failure"
            );
            assert!(
                f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("pending")
                    .iter()
                    .any(|(s, _)| s == &scope),
                "{change}/{mode:?}: durable lifecycle record"
            );
            // Pruning cannot restore the old Ready entry, and catalog refresh
            // completion cannot consume the independent lifecycle kind.
            f.store
                .set_account_catalog_update_pending(scope.clone(), false)
                .await
                .expect("catalog completion");
            assert!(
                quota_pair_dispatch(&lease, &initial).await.is_err(),
                "{change}/{mode:?}: fresh resolver"
            );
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
                        Some(&alias),
                        4096,
                        0
                    )
                    .await
                    .is_err(),
                "{change}/{mode:?}: cached resolver"
            );
            assert!(
                astra_r18_record_primary(&f, &lease, &initial)
                    .await
                    .is_empty(),
                "{change}/{mode:?}: primary"
            );
            assert!(
                lifecycle_record_request(&f, &lease, &initial, true)
                    .await
                    .is_empty(),
                "{change}/{mode:?}: delegated primary"
            );
            let provider = Arc::new(haider_provider::FakeProvider::new(vec![]));
            let compact = crate::worker::quota_compaction_test_support::compact(
                lease.clone(),
                provider.clone(),
                &pair.provider,
                pair.model_coordinate(),
            )
            .await;
            assert!(compact.is_err(), "{change}/{mode:?}: compaction");
            assert!(
                provider.requests().is_empty(),
                "{change}/{mode:?}: no compaction inference"
            );
            db.execute_batch("DROP TRIGGER lifecycle_publication_failure;")
                .expect("remove obstacle");
            println!(
                "LIFECYCLE change={change} mode={mode:?} refusal=true primary=0 delegated=0 compaction=0"
            );
            rows += 1;
            *facade.snapshot.lock().expect("current resolver membership") =
                accounts.list().to_vec();
            let registry_dir = tempfile::tempdir().expect("restart registry");
            drop(
                ProviderRegistry::new(
                    Box::new(JsonProviderRegistryStore::new(registry_dir.path()))
                        as Box<dyn ProviderRegistryStoreLike>,
                    providers.catalog_profiles().into_values().collect(),
                    Arc::new(CachedProviderModelSource::default()),
                )
                .expect("persist current synthetic profiles"),
            );
            drop(providers);
            drop(accounts);
            drop(db);
            drop(resolver);
            let (restarted, sent) = super::restart::reopen_with_routes(
                f,
                lease,
                &initial,
                registry_dir.path(),
                false,
                change != "provider models",
            )
            .await;
            if change == "provider models" {
                // Its fetched model still exists under the same account and
                // serving source. Completed recovery must release the fence.
                assert_eq!(restarted.expect("coherent model configuration"), 4096);
                assert_eq!(
                    sent,
                    vec![4096],
                    "valid account keeps its budget after recovery"
                );
                println!("LIFECYCLE-RECOVERED mode={mode:?} budget=4096");
                continue;
            }
            assert!(
                restarted.is_err(),
                "{change}/{mode:?}: restart refuses the old admission"
            );
            assert!(
                sent.is_empty(),
                "{change}/{mode:?}: no primary request after restart"
            );
        }
    }
    assert_eq!(rows, 48);
}

#[tokio::test]
async fn lifecycle_current_membership_does_not_rebuild_from_management_view() {
    let (mut f, lease, initial) = fixture(Update::Same, false, true).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admission");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolved");
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let old = facade.management.read().expect("management");
    let authority = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .as_ref()
        .expect("bound")
        .lifecycle
        .clone()
        .expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&old.descriptors)
        .expect("synthetic descriptors");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let scope = catalog_scope(&f, PROVIDER);
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    let ready = context
        .cache
        .lock()
        .expect("facts")
        .facts
        .get(&scope)
        .cloned()
        .expect("old Ready catalog");
    accounts.remove(&CredentialAlias::new("b")).expect("remove");
    f.store
        .complete_account_lifecycle_change(scope.clone())
        .await
        .expect("simulate reconciled record");
    context
        .cache
        .lock()
        .expect("facts")
        .facts
        .insert(scope, ready);
    // A stale Ready cache also survives cache pruning. Removing the record must
    // never turn an older management descriptor into current account membership.
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "authoritative membership must exclude removed B"
    );
    assert!(
        astra_r18_record_primary(&f, &lease, &initial)
            .await
            .is_empty()
    );
    drop(accounts);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_sqlite_begin_failure_prevents_descriptor_removal() {
    let (mut f, lease, initial) = fixture(Update::Same, false, false).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit B");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("bind B to the run");
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("positive B control"),
        4096
    );
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let old = facade.management.read().expect("management");
    let authority = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .as_ref()
        .expect("bound")
        .lifecycle
        .clone()
        .expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&old.descriptors)
        .expect("synthetic descriptors");
    let mut accounts = AccountStore::new(authority.wrap_descriptors(Box::new(descriptors.clone())))
        .expect("accounts");
    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
    db.execute_batch("CREATE TRIGGER lifecycle_begin_failure BEFORE INSERT ON account_catalog_updates BEGIN SELECT RAISE(ABORT, 'synthetic lifecycle begin failure'); END;").expect("obstacle");
    assert!(accounts.remove(&CredentialAlias::new("b")).is_err());
    assert_eq!(accounts.list(), old.descriptors);
    assert_eq!(
        descriptors.load().expect("durable descriptors"),
        old.descriptors
    );
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending")
            .is_empty()
    );
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "memory fence refuses the uncertain operation"
    );
    db.execute_batch("DROP TRIGGER lifecycle_begin_failure;")
        .expect("remove obstacle");
    drop(db);
    drop(accounts);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_failed_removal_reconciles_across_real_store_restart() {
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        let (f, lease, initial) = fixture_mode(Update::Same, false, true, mode).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve");
        let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
        db.execute_batch("CREATE TRIGGER lifecycle_remove_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic removal failure'); END;").expect("obstacle");
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: "lifecycle-restart-remove".into(),
                alias: "b".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("lifecycle-restart-remove"),
                    sink,
                },
            })))
            .await
            .expect("remove");
        assert!(matches!(
            response_for(&mut frames, "lifecycle-restart-remove").await,
            ResponseBody::Error { .. }
        ));
        assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
        assert!(
            !f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending")
                .is_empty()
        );
        db.execute_batch("DROP TRIGGER lifecycle_remove_failure;")
            .expect("remove obstacle");
        drop(db);
        drop(resolver);
        let registry_dir = tempfile::tempdir().expect("registry");
        drop(super::restart::astra_r17_registry(registry_dir.path()));
        let (actual, sent) =
            super::restart::astra_r17_reopen(f, lease, &initial, registry_dir.path(), false).await;
        assert!(
            actual.is_err(),
            "{mode:?}: removed account remains unavailable after reconciliation"
        );
        assert!(sent.is_empty(), "{mode:?}: no inference after restart");
    }
}

#[tokio::test]
async fn lifecycle_benign_default_label_and_same_identity_keep_the_run_budget() {
    for benign in ["default account", "label", "same identity"] {
        let (mut f, lease, initial) = if benign == "same identity" {
            admit_fixture(
                Fixture::with_identity_proof().await,
                false,
                false,
                BoundaryMode::Native,
            )
            .await
        } else {
            fixture(Update::Same, false, true).await
        };
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admit");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve");
        f.actor.shutdown().await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let view = facade.management.read().expect("view");
        let authority = facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .as_ref()
            .expect("bound")
            .lifecycle
            .clone()
            .expect("membership");
        let descriptors = JsonFileStore::new(f.dir.path());
        descriptors
            .save(&view.descriptors)
            .expect("synthetic descriptors");
        let mut accounts =
            AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
        let b = CredentialAlias::new("b");
        match benign {
            "default account" => accounts
                .select(&CredentialAlias::new("a"))
                .expect("default A"),
            "label" => {
                accounts
                    .set_label(&b, Some("A display label".into()))
                    .expect("label");
            }
            _ => {
                let old = accounts.get(&b).expect("B").clone();
                accounts
                    .reconcile_identity(&b, old.account_identity, old.credential_digest)
                    .expect("same identity");
            }
        }
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending")
                .is_empty(),
            "{benign}: no lifecycle record"
        );
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("benign run"),
            4096,
            "{benign}"
        );
        assert_eq!(
            astra_r18_record_primary(&f, &lease, &initial).await,
            vec![4096],
            "{benign}"
        );
        drop(accounts);
        drop(resolver);
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn lifecycle_compaction_replay_and_fallback_refuse_pending_account() {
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
                .begin_account_lifecycle_change_blocking(&scope)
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
async fn lifecycle_delegated_cross_provider_and_private_catalog_refuse_pending_account() {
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
                .begin_account_lifecycle_change_blocking(&scope)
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
async fn lifecycle_removal_interval_vault_failure_and_lost_worker_refuse() {
    for failure in [
        None,
        Some(lifecycle::RemovalFailure::VaultDeletion),
        Some(lifecycle::RemovalFailure::LostWorker),
    ] {
        for mode in [
            BoundaryMode::Native,
            BoundaryMode::Headless,
            BoundaryMode::Legacy,
        ] {
            let (f, lease, initial) = fixture_mode(Update::Same, false, true, mode).await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("resolve");
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let probe = lifecycle::install_removal_probe(&facade.management, failure);
            let (sink, mut frames) = super::super::accounts_tests::channel_sink();
            f.actor
                .commands()
                .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                    command_id: "lifecycle-pause-remove".into(),
                    alias: "b".into(),
                    expected_revision: None,
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("lifecycle-pause-remove"),
                        sink,
                    },
                })))
                .await
                .expect("remove");
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, probe.reached.notified())
                .await
                .expect("before vault work");
            assert!(
                facade
                    .management
                    .read()
                    .expect("old publication")
                    .descriptors
                    .iter()
                    .any(|d| d.alias.as_str() == "b")
            );
            assert!(
                facade
                    .vault
                    .as_ref()
                    .expect("vault")
                    .resolve(&CredentialAlias::new("b"))
                    .is_ok(),
                "vault work has not run"
            );
            assert!(
                !f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("pending")
                    .is_empty()
            );
            assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
            assert!(
                astra_r18_record_primary(&f, &lease, &initial)
                    .await
                    .is_empty()
            );
            probe.release.notify_one();
            let response = response_for(&mut frames, "lifecycle-pause-remove").await;
            assert_eq!(
                matches!(response, ResponseBody::Error { .. }),
                failure.is_some()
            );
            if failure.is_some() {
                assert!(
                    !f.store
                        .pending_account_lifecycle_changes()
                        .await
                        .expect("pending after failure")
                        .is_empty()
                );
            }
            assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
            drop(resolver);
            drop(lease);
            f.close().await;
        }
    }
}

#[tokio::test]
async fn lifecycle_unrelated_publication_cannot_complete_a_failed_change() {
    let (mut f, lease, initial) = fixture(Update::Same, false, true).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit B");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("bind B to the run");
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("positive B control"),
        4096
    );
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let view = facade.management.read().expect("view");
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    let authority = context.lifecycle.expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&view.descriptors)
        .expect("synthetic descriptors");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    accounts
        .remove(&CredentialAlias::new("b"))
        .expect("descriptor step");
    // The operation failed before its remaining work. Another operation later
    // publishes the current descriptors at a newer revision.
    lifecycle::begin_command(Some(&facade.management));
    let revision = f
        .store
        .advance_management_revision()
        .await
        .expect("unrelated revision");
    facade.management.publish(
        revision,
        accounts.list().to_vec(),
        catalog_summaries(&accounts, &providers),
        providers.catalog_owners(),
        providers.catalog_profiles(),
    );
    lifecycle::finish(
        &f.store,
        Some(&facade.management),
        &accounts,
        &providers,
        false,
    )
    .await
    .expect("unrelated operation");
    assert!(
        !f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending")
            .is_empty(),
        "only the changed operation can complete its lifecycle record"
    );
    assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
    drop(accounts);
    drop(providers);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_failed_clear_retains_the_record_after_successful_removal_publication() {
    let (f, lease, initial) = fixture(Update::Same, false, true).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admit B");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("bind B to the run");
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("positive B control"),
        4096
    );
    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
    db.execute_batch("CREATE TRIGGER lifecycle_clear_failure BEFORE DELETE ON account_catalog_updates WHEN OLD.kind = 'lifecycle' BEGIN SELECT RAISE(ABORT, 'synthetic lifecycle clear failure'); END;").expect("obstacle");
    let (sink, mut frames) = super::super::accounts_tests::channel_sink();
    f.actor
        .commands()
        .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
            command_id: "lifecycle-clear-remove".into(),
            alias: "b".into(),
            expected_revision: None,
            route: LoginRoute {
                request_id: haider_rpc::RequestId::new("lifecycle-clear-remove"),
                sink,
            },
        })))
        .await
        .expect("remove");
    assert!(matches!(
        response_for(&mut frames, "lifecycle-clear-remove").await,
        ResponseBody::Error { .. }
    ));
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    assert!(
        !facade
            .management
            .read()
            .expect("publication")
            .descriptors
            .iter()
            .any(|d| d.alias.as_str() == "b")
    );
    assert!(
        !f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending")
            .is_empty()
    );
    assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
    assert!(
        astra_r18_record_primary(&f, &lease, &initial)
            .await
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER lifecycle_clear_failure;")
        .expect("remove obstacle");
    drop(db);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_shared_public_catalog_keeps_other_accounts_usable() {
    use crate::worker::ProviderFactory as _;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        let (f, lease, initial) =
            admit_fixture(Fixture::public_credentials().await, false, false, mode).await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver
            .revalidate_resume()
            .await
            .expect("public admission");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve public B");
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("public B budget"),
            4096
        );
        let (sink, mut defaults) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::SetActive(Box::new(SetActiveJob {
                command_id: "public-default-a".into(),
                alias: "a".into(),
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("public-default-a"),
                    sink,
                },
            })))
            .await
            .expect("default A");
        assert!(matches!(
            response_for(&mut defaults, "public-default-a").await,
            ResponseBody::AccountSetActive { .. }
        ));
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("benign default")
                .is_empty()
        );
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("B keeps budget after default A"),
            4096
        );
        let pair = f
            .hub
            .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
            .await
            .expect("pair")
            .expect("admission");
        let mut captured = initial.clone();
        pair.restore_metadata(&mut captured).expect("captured B");
        assert!(captured.account_alias.is_none());
        let facade = f.hub.accounts().expect("accounts").expect("facade");
        let broker = CredentialBroker::new(
            facade.vault.clone().expect("synthetic vault"),
            OAuthProviderCatalog::default(),
            facade.snapshot.clone(),
            f.actor.commands(),
        )
        .expect("real API-key broker");
        let factory = AccountsProviderFactory::with_broker_and_management(
            facade.snapshot.clone(),
            facade.management.clone(),
            VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
            TuningRecordingBuilder::new(),
            broker,
        );
        let ordinary_context = factory
            .quota_account(&captured)
            .await
            .expect("ordinary quota lookup")
            .expect("current A intake");
        assert_eq!(ordinary_context.descriptor.alias.as_str(), "a");
        let run_context = factory
            .quota_account_for_wait(&captured)
            .await
            .expect("waiting run quota lookup")
            .expect("admitted B intake");
        assert_eq!(run_context.descriptor.alias.as_str(), "b");
        assert_eq!(
            run_context.descriptor.incarnation,
            captured
                .resolved_route_alias
                .as_ref()
                .and_then(|alias| facade
                    .snapshot
                    .lock()
                    .expect("accounts")
                    .iter()
                    .find(|row| row.alias.as_str() == alias)
                    .map(|row| row.incarnation))
                .expect("B incarnation")
        );
        assert!(captured.account_alias.is_none());
        let resumed = factory
            .resolve_for_quota_resume(&captured, crate::worker::WebCapabilityDegrade::default())
            .await
            .expect("public quota factory keeps B after default A");
        assert_eq!(resumed.account_alias.as_deref(), Some("b"));
        assert_eq!(resumed.model_catalog_key, pair.model_catalog_key);
        assert!(
            facade
                .snapshot
                .lock()
                .expect("public default")
                .iter()
                .any(|row| row.active && row.alias.as_str() == "a")
        );
        println!("QUOTA-DEFAULT context mode={mode:?} quota=b next=a");
        let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
        db.execute_batch("CREATE TRIGGER lifecycle_public_remove_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic public account removal failure'); END;").expect("obstacle");
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: "public-remove-a".into(),
                alias: "a".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("public-remove-a"),
                    sink,
                },
            })))
            .await
            .expect("remove A");
        assert!(matches!(
            response_for(&mut frames, "public-remove-a").await,
            ResponseBody::Error { .. }
        ));
        assert!(
            !f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending A")
                .is_empty()
        );
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("B is independent of failed A removal"),
            4096
        );
        assert_eq!(
            astra_r18_record_primary(&f, &lease, &initial).await,
            vec![4096],
            "{mode:?}: B keeps the shared catalog and its budget"
        );
        db.execute_batch("DROP TRIGGER lifecycle_public_remove_failure;")
            .expect("remove obstacle");
        drop(db);
        drop(resolver);
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn lifecycle_shared_public_catalog_replacement_retires_the_admitted_incarnation() {
    let (mut f, lease, initial) = admit_fixture(
        Fixture::public_credentials().await,
        false,
        false,
        BoundaryMode::Native,
    )
    .await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver
        .revalidate_resume()
        .await
        .expect("public admission");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let view = facade.management.read().expect("view");
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    let authority = context.lifecycle.expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&view.descriptors)
        .expect("synthetic descriptors");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    let b = CredentialAlias::new("b");
    let mut next = accounts.get(&b).expect("B").clone();
    next.credential_digest = Some("synthetic-different-public-key".into());
    accounts.prepare_replacement(&next).expect("before vault");
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "pending B must refuse even while its public catalog stays Ready"
    );
    authority
        .guard_vault(facade.vault.clone().expect("vault"))
        .put(&b, b"synthetic public replacement material")
        .expect("successful replacement write");
    accounts.replace(next).expect("replace");
    let revision = f
        .store
        .advance_management_revision()
        .await
        .expect("finalize");
    let mut summaries = view.providers.clone();
    summaries
        .iter_mut()
        .find(|p| p.provider == HAIDER_CODE_PROVIDER_NAME)
        .expect("provider")
        .catalog_scope = catalog_scope_for_descriptor(
        &view.catalog_profiles[HAIDER_CODE_PROVIDER_NAME],
        accounts.get(&b),
    );
    facade.management.publish(
        revision,
        accounts.list().to_vec(),
        summaries,
        view.catalog_owners,
        providers.catalog_profiles(),
    );
    lifecycle::finish(
        &f.store,
        Some(&facade.management),
        &accounts,
        &providers,
        false,
    )
    .await
    .expect("completed replacement");
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("completed")
            .is_empty()
    );
    assert!(
        quota_pair_dispatch(&lease, &initial).await.is_err(),
        "the old run cannot adopt a new incarnation behind a shared public catalog"
    );
    assert!(
        astra_r18_record_primary(&f, &lease, &initial)
            .await
            .is_empty()
    );
    drop(accounts);
    drop(providers);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[test]
fn lifecycle_shared_and_offline_admissions_bind_the_serving_incarnation() {
    for provider in [
        HAIDER_CODE_PROVIDER_NAME,
        haider_provider::BEDROCK_PROVIDER_NAME,
        haider_provider::VERTEX_PROVIDER_NAME,
    ] {
        let names = std::collections::BTreeSet::from([provider.to_owned()]);
        let profiles = initial_provider_profiles(&names, INITIAL_MODEL);
        let profile = &profiles[0];
        let descriptor = CredentialDescriptor {
            alias: CredentialAlias::new("b"),
            provider: provider.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "synthetic B".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: Some(1),
            incarnation: 1,
            credential_digest: Some("synthetic-stable-key".into()),
        };
        let scope = catalog_scope_for_descriptor(profile, Some(&descriptor))
            .expect("serving account coordinate");
        assert_eq!(scope.target_incarnation, Some(1));
        assert!(
            scope.account_incarnation.is_none(),
            "shared facts have no producing account"
        );
        let registry = ProviderRegistry::new(
            Box::new(super::super::accounts_tests::TestProviderStore(
                StdMutex::new(profiles.clone()),
            )) as Box<dyn ProviderRegistryStoreLike>,
            Vec::new(),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("registry");
        let account_dir = tempfile::tempdir().expect("accounts");
        let mut accounts = AccountStore::new(
            Box::new(JsonFileStore::new(account_dir.path())) as Box<dyn StoreLike>
        )
        .expect("account store");
        accounts.add(descriptor.clone()).expect("B");
        let mut a = descriptor.clone();
        a.alias = CredentialAlias::new("a");
        a.active = false;
        accounts.add(a).expect("A");
        let fact_scope = catalog_selection_scope(provider, &accounts, &registry);
        accounts
            .select(&CredentialAlias::new("a"))
            .expect("default A");
        assert_eq!(
            catalog_selection_scope(provider, &accounts, &registry),
            fact_scope,
            "shared facts keep provider defaults across serving account changes"
        );
        let mut summary = registry.summary(provider, &|_| true).expect("summary");
        summary.catalog_scope = Some(scope.clone());
        assert_eq!(
            AccountsProviderFactory::descriptor_catalog_key(&summary, Some(&descriptor)),
            Some(scope.key.clone())
        );
        let model = summary
            .models
            .first()
            .cloned()
            .unwrap_or_else(|| INITIAL_MODEL.into());
        let actual = accounts
            .get(&CredentialAlias::new("a"))
            .expect("actual A")
            .clone();
        let actual_scope =
            catalog_scope_for_descriptor(profile, Some(&actual)).expect("actual scope");
        assert_eq!(
            actual_scope.source_key, scope.source_key,
            "shared facts keep their source across serving accounts"
        );
        assert_ne!(
            actual_scope.key, scope.key,
            "the serving admission still binds an incarnation"
        );
        let mut injected = summary.clone();
        injected.catalog = haider_rpc::ProviderCatalogKindWire::Adapter;
        injected.configured_models = vec![model.clone()];
        assert!(
            !injected.catalog_is_account_scoped(),
            "a serving incarnation is not a private fact owner"
        );
        let mut legacy = injected.clone();
        let legacy_scope = legacy.catalog_scope.as_mut().expect("legacy scope");
        legacy_scope.source_key = None;
        legacy_scope.account_incarnation = legacy_scope.target_incarnation.take();
        assert!(
            legacy.catalog_is_account_scoped(),
            "legacy wire inference stays compatible"
        );
        let management = ManagementSnapshot::new(0, accounts.list().to_vec(), vec![legacy.clone()]);
        management.publish(
            0,
            accounts.list().to_vec(),
            vec![legacy],
            HashMap::new(),
            registry.catalog_profiles(),
        );
        assert_eq!(
            management
                .read()
                .expect("view")
                .catalog_uses_account_facts(provider),
            Some(false)
        );
        let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
        let factory = AccountsProviderFactory::new_with_management(
            snapshot.clone(),
            management.clone(),
            VaultProvision::Available(Arc::new(haider_accounts::MemoryVault::new())),
            TuningRecordingBuilder::new(),
        );
        let scoped = factory
            .provider_profile_for_descriptor(&actual)
            .expect("shared catalog accepts the actual alternate");
        assert_eq!(
            AccountsProviderFactory::descriptor_catalog_key(&scoped, Some(&actual)),
            Some(actual_scope.key.clone())
        );
        management.publish(
            1,
            accounts.list().to_vec(),
            vec![injected.clone()],
            HashMap::new(),
            registry.catalog_profiles(),
        );
        assert!(
            AccountsProviderFactory::admit_inventory_producer(&injected, Some(&actual_scope.key))
                .is_ok(),
            "shared facts do not depend on the serving incarnation"
        );
        let mut admitted = super::super::accounts_tests::enterprise_metadata(provider, &model);
        admitted.model_catalog_key = Some(scope.key.clone());
        assert!(
            AccountsProviderFactory::admit_catalog_key(&admitted, Some(actual_scope.key.clone()))
                .is_err(),
            "shared facts cannot transfer the admitted serving target"
        );
        for family_change in [false, true] {
            let mut foreign = injected.clone();
            if family_change {
                foreign.api_family =
                    if foreign.api_family == ProviderApiFamilyWire::AnthropicMessages {
                        ProviderApiFamilyWire::OpenAiChatCompletions
                    } else {
                        ProviderApiFamilyWire::AnthropicMessages
                    };
            } else {
                foreign.endpoint = Some("http://127.0.0.1:32129/other".into());
            }
            let current = AccountsProviderFactory::descriptor_catalog_key(&foreign, Some(&actual));
            assert!(
                AccountsProviderFactory::admit_inventory_producer(&foreign, current.as_deref())
                    .is_err(),
                "shared facts keep their published origin and API family"
            );
        }
        let factory = factory.with_resilience(AccountsResilienceConfig {
            fallback_chain: vec![ProviderTargetV1 {
                provider: provider.into(),
                model: Some(model.clone()),
            }],
            promotion_targets: HashMap::new(),
        });
        assert!(
            factory.resilience_scope_is_current(provider),
            "shared source starts current"
        );
        accounts
            .select(&CredentialAlias::new("b"))
            .expect("benign default B");
        *snapshot.lock().expect("snapshot") = accounts.list().to_vec();
        management.publish_accounts(2, accounts.list().to_vec());
        assert!(
            factory.resilience_scope_is_current(provider),
            "default-account changes preserve shared-source fallback configuration"
        );
        let mut changed_profile = profile.clone();
        changed_profile.base_url = Some("http://127.0.0.1:32129/other".into());
        // Re-scoping the serving account cannot publish new facts' provenance.
        let mut view = management.read().expect("view");
        view.catalog_profiles
            .insert(provider.into(), changed_profile.clone());
        view.scope_catalog_for_account(provider, Some("a"));
        assert_eq!(
            view.providers[0]
                .catalog_scope
                .as_ref()
                .expect("scope")
                .source_key,
            scope.source_key,
            "serving re-scope preserves the published fact source"
        );
        let mut changed = injected.clone();
        changed.endpoint.clone_from(&changed_profile.base_url);
        changed.catalog_scope =
            catalog_scope_for_descriptor(&changed_profile, accounts.active_for_provider(provider));
        let mut changed_profiles = registry.catalog_profiles();
        changed_profiles.insert(provider.into(), changed_profile);
        management.publish(
            3,
            accounts.list().to_vec(),
            vec![changed],
            HashMap::new(),
            changed_profiles,
        );
        assert!(
            !factory.resilience_scope_is_current(provider),
            "a changed source retires fallback configuration"
        );
        let authority =
            crate::model_select::ModelSelectionAuthority::new(None, Some(vec![summary.clone()]));
        assert_eq!(
            authority.quota_account_catalog_key(provider, &model),
            Some(scope.key.clone())
        );
        let mut changed_source = profile.clone();
        changed_source.api_family =
            if profile.api_family == ProviderApiFamilyWire::AnthropicMessages {
                ProviderApiFamilyWire::OpenAiChatCompletions
            } else {
                ProviderApiFamilyWire::AnthropicMessages
            };
        assert_ne!(
            catalog_scope_for_descriptor(&changed_source, Some(&descriptor))
                .expect("changed source")
                .key,
            scope.key,
            "{provider}: a serving source change retires the admission"
        );
        let mut benign = descriptor.clone();
        benign.active = false;
        benign.label = Some("Display only".into());
        assert_eq!(
            catalog_scope_for_descriptor(profile, Some(&benign)),
            Some(scope.clone())
        );
        let mut replacement = descriptor.clone();
        replacement.incarnation = 2;
        let next = catalog_scope_for_descriptor(profile, Some(&replacement))
            .expect("replacement coordinate");
        assert_ne!(scope.key, next.key);
        summary.catalog_scope = Some(next);
        assert!(
            !crate::model_select::ModelSelectionAuthority::new(None, Some(vec![summary]))
                .catalog_key_is_current(provider, &scope.key)
        );
    }
}

#[tokio::test]
async fn lifecycle_keyless_provider_recreation_retires_the_admitted_source() {
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        let (mut f, lease, initial) = admit_fixture(
            Fixture::keyless_custom(vec![Ok(catalog(16384)), Ok(catalog(8192))]).await,
            false,
            false,
            mode,
        )
        .await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver
            .revalidate_resume()
            .await
            .expect("keyless admission");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve keyless source");
        bind_actual_keyless_observation(&f, &lease, &initial).await;
        assert_eq!(
            astra_r18_record_primary(&f, &lease, &initial).await,
            vec![4096]
        );
        f.actor.shutdown().await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let view = facade.management.read().expect("view");
        let context = facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .clone()
            .expect("bound");
        let authority = context.lifecycle.expect("membership");
        let descriptors = JsonFileStore::new(f.dir.path());
        descriptors
            .save(&view.descriptors)
            .expect("synthetic descriptors");
        let accounts =
            AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
        let source = Arc::new(CachedProviderModelSource::default());
        let mut providers = ProviderRegistry::new(
            authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
                StdMutex::new(view.catalog_profiles.values().cloned().collect()),
            ))),
            Vec::new(),
            source.clone(),
        )
        .expect("registry");
        let old = view.catalog_profiles[CUSTOM].clone();
        let input = ProviderConfigureInput {
            provider: CUSTOM.into(),
            api_family: Some(ProviderApiFamilyWire::AnthropicMessages),
            origin: old.base_url.clone(),
            auth_requirement: Some(ProviderAuthRequirementWire::None),
            enabled: true,
            models: vec![MODEL.into()],
            default_model: Some(MODEL.into()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            trust: None,
        };
        // API families are immutable while a provider exists. A rejected
        // configuration has no lifecycle effect and preserves the run.
        assert!(providers.configure(input.clone()).is_err());
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("rejected change")
                .is_empty()
        );
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("rejected change keeps run"),
            4096
        );

        providers
            .remove_custom(CUSTOM)
            .expect("remove old provider");
        assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
        f.store
            .delete_provider_models(CUSTOM.into())
            .await
            .expect("prune old public facts");
        let revision = f
            .store
            .advance_management_revision()
            .await
            .expect("removal revision");
        facade.management.publish(
            revision,
            accounts.list().to_vec(),
            providers.summaries(&|_| true),
            HashMap::new(),
            providers.catalog_profiles(),
        );
        lifecycle::finish(
            &f.store,
            Some(&facade.management),
            &accounts,
            &providers,
            false,
        )
        .await
        .expect("complete removal");
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("completed removal")
                .is_empty()
        );

        let new = providers
            .configure(input)
            .expect("recreate provider with different source family");
        assert_ne!(old.api_family, new.api_family);
        let models = catalog(8192).models;
        let inventory = ProviderInventory::Fetched {
            owner: Some(ProviderModelCacheKey::public(CUSTOM)),
            models: models.clone(),
            fetched_at_ms: 10,
        };
        source.replace(CUSTOM.into(), inventory.clone());
        f.store
            .put_provider_models(
                CUSTOM.into(),
                serde_json::to_string(&models).expect("models"),
                None,
                10,
            )
            .await
            .expect("current public facts");
        let producer =
            catalog_producer_for_profile(&context.profile, &new, None).expect("public source");
        // Supply valid, identical limits after the completed replacement. A
        // stale adapter must still fail its admitted source coordinate.
        context.cache.lock().expect("evidence").facts.insert(
            catalog_evidence_scope(&producer),
            crate::provider_registry::AccountCatalogFacts::Ready(inventory),
        );
        let revision = f
            .store
            .advance_management_revision()
            .await
            .expect("creation revision");
        let mut summaries = providers.summaries(&|_| true);
        summaries
            .iter_mut()
            .find(|p| p.provider == CUSTOM)
            .expect("summary")
            .catalog_scope = catalog_scope_for_descriptor(&new, None);
        facade.management.publish(
            revision,
            accounts.list().to_vec(),
            summaries,
            HashMap::new(),
            providers.catalog_profiles(),
        );
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("no pending work")
                .is_empty()
        );
        assert!(
            quota_pair_dispatch(&lease, &initial).await.is_err(),
            "{mode:?}: old source must refuse"
        );
        assert!(
            astra_r18_record_primary(&f, &lease, &initial)
                .await
                .is_empty(),
            "{mode:?}: no primary inference through the retired source"
        );
        let mut fresh = initial.clone();
        fresh.model = MODEL.into();
        fresh.resolved_model = None;
        fresh.account_alias = None;
        fresh.model_catalog_key = catalog_scope_for_descriptor(&new, None).map(|s| s.key);
        assert_eq!(
            f.hub
                .quota_dispatch_budget(&fresh, None, 4096, 0)
                .await
                .expect("new source works"),
            4096
        );
        println!(
            "LIFECYCLE-KEYLESS mode={mode:?} rejected-change=4096 removed-source=refused recreated-source=refused primary=0 fresh=4096"
        );
        drop(providers);
        drop(accounts);
        drop(resolver);
        drop(lease);
        f.close().await;
    }
}

/// Observe the durable fence at the actual credential write, including the
/// device identity written before an imported bundle. No secret bytes are logged.
struct RejectingLifecycleVault {
    inner: Arc<dyn Vault>,
    database: std::path::PathBuf,
    scope: String,
    calls: std::sync::atomic::AtomicUsize,
    fail_put: bool,
    fail_staging_delete: bool,
}

impl Vault for RejectingLifecycleVault {
    fn put(&self, alias: &CredentialAlias, secret: &[u8]) -> haider_accounts::AccountsResult<()> {
        let db = rusqlite::Connection::open(&self.database).expect("database");
        let pending: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM account_catalog_updates WHERE scope=?1 AND kind='lifecycle'",
                [&self.scope],
                |row| row.get(0),
            )
            .expect("exact lifecycle fence");
        assert!(
            pending > 0,
            "lifecycle record must precede every live credential write"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_put {
            Err(HaiderError::new(
                ErrorCode::ProviderError,
                "synthetic vault write failure",
                true,
            ))
        } else {
            self.inner.put(alias, secret)
        }
    }
    fn resolve(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<SecretHandle> {
        self.inner.resolve(alias)
    }
    fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
        if self.fail_staging_delete && alias.as_str().starts_with("__oauth_stage_") {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "synthetic staging cleanup failure",
                true,
            ));
        }
        self.inner.delete(alias)
    }
    fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
        self.inner.list()
    }
}

#[tokio::test]
async fn lifecycle_credential_intake_fences_before_failed_vault_writes() {
    struct SyntheticValidator;
    #[async_trait::async_trait]
    impl CredentialValidator for SyntheticValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == CUSTOM
        }
        async fn validate(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            Ok(ValidatedIdentity {
                identity: "synthetic replacement".into(),
            })
        }
    }
    for intake in ["api-key", "oauth", "import", "device import"] {
        for mode in [
            BoundaryMode::Native,
            BoundaryMode::Headless,
            BoundaryMode::Legacy,
        ] {
            let (mut f, lease, initial) = if intake == "api-key" {
                admit_fixture(
                    Fixture::custom_with_recovery(
                        vec![Ok(catalog(16384)), Ok(catalog(8192))],
                        None,
                        false,
                    )
                    .await,
                    false,
                    false,
                    mode,
                )
                .await
            } else {
                fixture_mode(Update::Same, false, false, mode).await
            };
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admission");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("resolve");
            f.actor.shutdown().await;
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let view = facade.management.read().expect("view");
            let authority = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .as_ref()
                .expect("bound")
                .lifecycle
                .clone()
                .expect("membership");
            let descriptors = JsonFileStore::new(f.dir.path());
            descriptors
                .save(&view.descriptors)
                .expect("synthetic descriptors");
            let mut accounts = AccountStore::new(authority.wrap_descriptors(Box::new(descriptors)))
                .expect("accounts");
            let mut providers = ProviderRegistry::new(
                authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
                    StdMutex::new(view.catalog_profiles.values().cloned().collect()),
                ))),
                Vec::new(),
                Arc::new(CachedProviderModelSource::default()),
            )
            .expect("registry");
            let provider = if intake == "api-key" {
                CUSTOM
            } else {
                PROVIDER
            };
            let vault = Arc::new(RejectingLifecycleVault {
                inner: facade.vault.clone().expect("synthetic vault"),
                database: f.dir.path().join("store.sqlite"),
                scope: catalog_scope(&f, provider),
                calls: std::sync::atomic::AtomicUsize::new(0),
                fail_put: true,
                fail_staging_delete: false,
            });
            let alias = CredentialAlias::new("b");
            let before = accounts.get(&alias).expect("B").clone();
            if intake == "api-key" {
                let (sink, mut frames) = super::super::accounts_tests::channel_sink();
                handle_login(
                    &RefreshFenceRegistry::default(),
                    &f.store,
                    &mut accounts,
                    vault.as_ref(),
                    &SyntheticValidator,
                    &facade.snapshot,
                    Some(&facade.management),
                    &mut providers,
                    "catalog-owner-test",
                    MODEL,
                    &mut HashMap::new(),
                    &mut AutomaticCatalogDiscoveryQueue::new(true),
                    &HashSet::new(),
                    LoginJob {
                        command_id: "lifecycle-api-intake".into(),
                        provider: CUSTOM.into(),
                        display_alias: Some("b".into()),
                        validation_model: Some(MODEL.into()),
                        replace_existing: true,
                        secret: Some(Zeroizing::new(b"synthetic-new-key".to_vec())),
                        route: LoginRoute {
                            request_id: haider_rpc::RequestId::new("lifecycle-api-intake"),
                            sink,
                        },
                    },
                )
                .await;
                assert!(matches!(
                    response_for(&mut frames, "lifecycle-api-intake").await,
                    ResponseBody::Error { .. }
                ));
            } else {
                let prior = vault.resolve(&alias).expect("synthetic prior bundle");
                let mut bundle = haider_accounts::OAuthTokenBundleV1::decode(prior.expose_secret())
                    .expect("synthetic bundle");
                bundle.identity.subject_hash = "synthetic-new-subject".into();
                bundle.identity.display_identity = "synthetic replacement".into();
                bundle.account_identity = None;
                let result = if intake == "oauth" {
                    persist_oauth_bundle(
                        &mut accounts,
                        vault.clone(),
                        provider,
                        &alias,
                        &bundle,
                        Some(prior),
                        OAuthBundleIntake::Interactive,
                    )
                    .await
                } else {
                    persist_oauth_import_material(
                        &mut accounts,
                        vault.clone(),
                        provider,
                        &alias,
                        OAuthImportMaterial {
                            bundle,
                            source_fingerprint: [9; 32],
                            kimi_device_id: (intake == "device import")
                                .then(|| Zeroizing::new(b"synthetic-device".to_vec())),
                            claude_native_owner: false,
                        },
                        Some(prior),
                    )
                    .await
                };
                assert!(result.is_err(), "injected vault failure");
            }
            assert_eq!(
                vault.calls.load(Ordering::SeqCst),
                1,
                "{intake}/{mode:?}: actual vault write"
            );
            assert_eq!(
                accounts.get(&alias),
                Some(&before),
                "failed write preserves descriptor"
            );
            assert!(
                !f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("pending")
                    .is_empty()
            );
            assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
            assert!(
                astra_r18_record_primary(&f, &lease, &initial)
                    .await
                    .is_empty()
            );
            println!(
                "LIFECYCLE-INTAKE intake={intake} mode={mode:?} failed-write=1 pending=true primary=0"
            );
            let registry_dir = tempfile::tempdir().expect("restart registry");
            drop(
                ProviderRegistry::new(
                    Box::new(JsonProviderRegistryStore::new(registry_dir.path()))
                        as Box<dyn ProviderRegistryStoreLike>,
                    providers.catalog_profiles().into_values().collect(),
                    Arc::new(CachedProviderModelSource::default()),
                )
                .expect("persist unchanged profiles"),
            );
            drop(providers);
            drop(accounts);
            drop(resolver);
            let (restarted, sent) = super::restart::reopen_with_retained_lifecycle(
                f,
                lease,
                &initial,
                registry_dir.path(),
            )
            .await;
            assert!(
                restarted.is_err(),
                "{intake}/{mode:?}: failed intake remains refused after restart"
            );
            assert!(
                sent.is_empty(),
                "{intake}/{mode:?}: no primary or delegated inference"
            );
            println!(
                "LIFECYCLE-INTAKE-RESTART intake={intake} mode={mode:?} pending=true primary=0 delegated=0 compaction=0"
            );
        }
    }
}

#[tokio::test]
async fn lifecycle_oauth_staging_cleanup_failure_keeps_the_record_after_receipt_commit() {
    let (mut f, lease, initial) = fixture(Update::Same, false, false).await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admission");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let view = facade.management.read().expect("view");
    let authority = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .as_ref()
        .expect("bound")
        .lifecycle
        .clone()
        .expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&view.descriptors)
        .expect("synthetic descriptors");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    let rejecting = Arc::new(RejectingLifecycleVault {
        inner: facade.vault.clone().expect("synthetic vault"),
        database: f.dir.path().join("store.sqlite"),
        scope: catalog_scope(&f, PROVIDER),
        calls: std::sync::atomic::AtomicUsize::new(0),
        fail_put: false,
        fail_staging_delete: true,
    });
    let vault = authority.wrap_vault(rejecting.clone());
    let alias = CredentialAlias::new("b");
    let prior = vault.resolve(&alias).expect("synthetic prior");
    let mut bundle =
        haider_accounts::OAuthTokenBundleV1::decode(prior.expose_secret()).expect("bundle");
    bundle.identity.subject_hash = "synthetic-replacement-subject".into();
    bundle.identity.display_identity = "synthetic replacement".into();
    bundle.account_identity = None;
    let identity = OAuthAddIdentity {
        provider: PROVIDER.into(),
        display_alias: "b".into(),
        physical_alias: "b".into(),
        auth_method: "oauth".into(),
        recovery_target: None,
    };
    let json = serde_json::to_string(&identity).expect("receipt identity");
    assert!(matches!(
        f.store
            .account_add_claim_receipt(
                "lifecycle-staging".into(),
                blake3::hash(json.as_bytes()).to_hex().to_string(),
                json
            )
            .await
            .expect("claim"),
        AccountAddClaim::Fresh
    ));
    persist_oauth_bundle(
        &mut accounts,
        vault.clone(),
        PROVIDER,
        &alias,
        &bundle,
        Some(prior),
        OAuthBundleIntake::Interactive,
    )
    .await
    .expect("live credential saved");
    let staging = CredentialAlias::new("__oauth_stage_lifecycle");
    rejecting
        .inner
        .put(&staging, b"synthetic staged material")
        .expect("stage");
    let (sink, mut frames) = super::super::accounts_tests::channel_sink();
    finalize_oauth_commit(
        &f.store,
        &mut accounts,
        &facade.snapshot,
        Some(&facade.management),
        &providers,
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        "lifecycle-staging",
        &alias,
        &LoginRoute {
            request_id: haider_rpc::RequestId::new("lifecycle-staging"),
            sink,
        },
        OAuthCommitResponse::Add,
        Some((vault.clone(), staging.clone())),
    )
    .await;
    assert!(matches!(
        response_for(&mut frames, "lifecycle-staging").await,
        ResponseBody::Error { .. }
    ));
    assert_eq!(
        f.store
            .account_add_receipts()
            .await
            .expect("receipts")
            .into_iter()
            .find(|r| r.command_id == "lifecycle-staging")
            .expect("receipt")
            .state,
        "committed"
    );
    assert!(
        vault.resolve(&staging).is_ok(),
        "failed cleanup retains staging material"
    );
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending")
            .iter()
            .any(|(scope, _)| scope == &rejecting.scope),
        "receipt commit alone cannot clear the record"
    );
    assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
    assert!(
        astra_r18_record_primary(&f, &lease, &initial)
            .await
            .is_empty()
    );
    let provider = Arc::new(haider_provider::FakeProvider::new(vec![]));
    assert!(
        crate::worker::quota_compaction_test_support::compact(
            lease.clone(),
            provider.clone(),
            PROVIDER,
            MODEL
        )
        .await
        .is_err()
    );
    assert!(provider.requests().is_empty());
    lifecycle::begin_command(Some(&facade.management));
    let current = accounts.get(&alias).expect("current account").clone();
    accounts
        .prepare_identity_update(&current)
        .expect("next intake");
    let revision = f
        .store
        .advance_management_revision()
        .await
        .expect("next publication");
    facade.management.publish(
        revision,
        accounts.list().to_vec(),
        catalog_summaries(&accounts, &providers),
        providers.catalog_owners(),
        providers.catalog_profiles(),
    );
    assert!(
        lifecycle::complete_command(&f.store, Some(&facade.management), &accounts, &providers)
            .await
            .is_err(),
        "another intake cannot complete failed staged-credential cleanup"
    );
    assert!(
        !f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("unfinished cleanup")
            .is_empty()
    );
    delete_oauth_staging(rejecting.inner.clone(), &staging)
        .await
        .expect("actual successful cleanup");
    lifecycle::complete_command(&f.store, Some(&facade.management), &accounts, &providers)
        .await
        .expect("completed cleanup permits completion");
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("completed lifecycle")
            .is_empty()
    );
    drop(providers);
    drop(accounts);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_recovery_publication_failure_keeps_pending_until_a_successful_retry() {
    let (mut f, lease, initial) = admit_fixture(
        Fixture::custom_with_recovery(vec![Ok(catalog(16384)), Ok(catalog(8192))], None, true)
            .await,
        false,
        false,
        BoundaryMode::Native,
    )
    .await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admission");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let view = facade.management.read().expect("view");
    let authority = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .as_ref()
        .expect("bound")
        .lifecycle
        .clone()
        .expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&view.descriptors)
        .expect("synthetic descriptors");
    let accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let source = Arc::new(CachedProviderModelSource::default());
    source.replace(
        CUSTOM.into(),
        facade
            .management
            .catalog_inventory(CUSTOM)
            .expect("current fetched catalog"),
    );
    let mut providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        source,
    )
    .expect("registry");
    providers
        .configure(ProviderConfigureInput {
            provider: CUSTOM.into(),
            api_family: None,
            origin: None,
            auth_requirement: None,
            enabled: true,
            models: vec!["another-model".into()],
            default_model: Some(MODEL.into()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            trust: None,
        })
        .expect("persist unreceipted configuration");
    let scope = catalog_scope(&f, CUSTOM);
    // Startup has loaded coherent durable state, but no receipt advanced the
    // management revision. It must publish a new revision before clearing.
    facade.management.publish(
        view.revision,
        accounts.list().to_vec(),
        catalog_summaries(&accounts, &providers),
        providers.catalog_owners(),
        providers.catalog_profiles(),
    );
    let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
    db.execute_batch("CREATE TRIGGER lifecycle_recovery_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic recovery publication failure'); END;").expect("obstacle");
    assert!(
        lifecycle::finish(
            &f.store,
            Some(&facade.management),
            &accounts,
            &providers,
            true
        )
        .await
        .is_err()
    );
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending")
            .iter()
            .any(|(pending, _)| pending == &scope)
    );
    assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
    assert!(
        astra_r18_record_primary(&f, &lease, &initial)
            .await
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER lifecycle_recovery_failure;")
        .expect("remove obstacle");
    lifecycle::finish(
        &f.store,
        Some(&facade.management),
        &accounts,
        &providers,
        true,
    )
    .await
    .expect("complete recovery publication");
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("completed")
            .is_empty()
    );
    assert!(facade.management.read().expect("published").revision > view.revision);
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("same account and fetched model remain valid"),
        4096
    );
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    drop(db);
    drop(providers);
    drop(accounts);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_optional_auth_stored_account_removal_refuses_the_retained_adapter() {
    use crate::worker::ProviderFactory as _;
    for mode in [
        BoundaryMode::Native,
        BoundaryMode::Headless,
        BoundaryMode::Legacy,
    ] {
        let (f, lease, initial) = admit_fixture(
            Fixture::custom_with_recovery(vec![Ok(catalog(16384)), Ok(catalog(8192))], None, true)
                .await,
            false,
            false,
            mode,
        )
        .await;
        let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
        resolver.revalidate_resume().await.expect("admission");
        resolver
            .refresh(&initial.model, "{}")
            .await
            .expect("resolve");
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let pair = f
            .hub
            .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
            .await
            .expect("read")
            .expect("pair");
        let mut metadata = initial.clone();
        pair.restore_metadata(&mut metadata).expect("restore");
        let factory = AccountsProviderFactory::new_with_management(
            facade.snapshot.clone(),
            facade.management.clone(),
            VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
            TuningRecordingBuilder::new(),
        );
        let resolved = factory
            .resolve_for_turn(&metadata)
            .await
            .expect("real stored-account resolution");
        assert!(
            !resolved.active_no_auth,
            "optional authentication still uses a stored account"
        );
        assert_eq!(resolved.account_alias.as_deref(), Some("b"));
        assert!(resolved.account_incarnation.is_some());
        assert_eq!(resolved.model_catalog_key, pair.model_catalog_key);
        assert_eq!(
            astra_r18_record_primary(&f, &lease, &initial).await,
            vec![4096]
        );
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::SetActive(Box::new(SetActiveJob {
                command_id: "optional-default-a".into(),
                alias: "a".into(),
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("optional-default-a"),
                    sink,
                },
            })))
            .await
            .expect("default A");
        assert!(matches!(
            response_for(&mut frames, "optional-default-a").await,
            ResponseBody::AccountSetActive { .. }
        ));
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("default")
                .is_empty()
        );
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("B keeps run"),
            4096
        );
        let resumed = factory
            .resolve_for_quota_resume(&metadata, crate::worker::WebCapabilityDegrade::default())
            .await
            .expect("actual quota factory keeps B after default A");
        assert_eq!(resumed.account_alias.as_deref(), Some("b"));
        assert_eq!(resumed.model_catalog_key, pair.model_catalog_key);
        assert!(
            metadata.account_alias.is_none(),
            "ephemeral resolution must not pin the session"
        );
        assert!(
            facade
                .snapshot
                .lock()
                .expect("default after quota resolution")
                .iter()
                .any(|row| row.active && row.alias.as_str() == "a")
        );
        f.discoverer
            .results
            .lock()
            .expect("A catalog response")
            .push_back(ModelDiscoveryFixture::Return(Ok(catalog(8192))));
        f.publish_a().await;
        let mut next_turn = metadata.clone();
        next_turn.model_catalog_key = None;
        let ordinary = factory
            .resolve_for_turn(&next_turn)
            .await
            .expect("ordinary unpinned turn follows default A");
        assert_eq!(ordinary.account_alias.as_deref(), Some("a"));
        assert!(next_turn.account_alias.is_none());
        println!("QUOTA-DEFAULT factory mode={mode:?} quota=b next=a pinned=false");
        let view = facade.management.read().expect("view");
        let context = facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .clone()
            .expect("bound");
        let target = context
            .lifecycle
            .as_ref()
            .expect("membership")
            .scope_for_account(
                &view.catalog_profiles[CUSTOM],
                view.descriptors.iter().find(|d| d.alias.as_str() == "b"),
            );
        let facts = catalog_scope(&f, CUSTOM);
        assert_ne!(
            target, facts,
            "shared facts and serving identity have separate exact scopes"
        );
        // Pause a real dispatch after it saw no durable pending record, before
        // it can return shared Ready facts. Account removal must invalidate this
        // in-flight read as well as every subsequent one.
        let read_probe = catalog_facts::install_read_probe(&facade.management);
        let read_lease = lease.clone();
        let read_initial = initial.clone();
        let in_flight =
            tokio::spawn(async move { quota_pair_dispatch(&read_lease, &read_initial).await });
        tokio::time::timeout(
            haider_platform::TEST_WAIT_TIMEOUT,
            read_probe.reached.notified(),
        )
        .await
        .expect("dispatch reached cached-facts boundary");
        let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
        db.execute_batch("CREATE TRIGGER optional_remove_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic optional-auth account removal failure'); END;").expect("obstacle");
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: "optional-remove-b".into(),
                alias: "b".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("optional-remove-b"),
                    sink,
                },
            })))
            .await
            .expect("remove B");
        assert!(matches!(
            response_for(&mut frames, "optional-remove-b").await,
            ResponseBody::Error { .. }
        ));
        assert!(
            !facade
                .snapshot
                .lock()
                .expect("current")
                .iter()
                .any(|d| d.alias.as_str() == "b")
        );
        assert!(
            facade
                .management
                .read()
                .expect("stale publication")
                .descriptors
                .iter()
                .any(|d| d.alias.as_str() == "b")
        );
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending")
                .iter()
                .any(|(s, _)| s == &target)
        );
        assert!(matches!(
            context
                .cache
                .lock()
                .expect("shared facts")
                .facts
                .get(&facts),
            Some(crate::provider_registry::AccountCatalogFacts::Ready(_))
        ));
        read_probe.release.notify_one();
        assert!(
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, in_flight)
                .await
                .expect("in-flight dispatch completes")
                .expect("in-flight task")
                .is_err(),
            "a lifecycle change after the pending read must invalidate cached facts"
        );
        assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
        assert!(
            astra_r18_record_primary(&f, &lease, &initial)
                .await
                .is_empty()
        );
        println!("OPTIONAL-AUTH mode={mode:?} default=4096 in-flight=refused removed-primary=0");
        db.execute_batch("DROP TRIGGER optional_remove_failure;")
            .expect("cleanup");
        drop(db);
        drop(resolved);
        drop(resolver);
        drop(lease);
        f.close().await;
    }
}

#[tokio::test]
async fn lifecycle_keyless_retained_route_ignores_new_defaults_and_unrelated_account_removal() {
    use crate::worker::ProviderFactory as _;
    let (mut f, lease, initial) = admit_fixture(
        Fixture::keyless_custom(vec![Ok(catalog(16384)), Ok(catalog(8192))]).await,
        false,
        false,
        BoundaryMode::Native,
    )
    .await;
    let resolver = quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
    resolver.revalidate_resume().await.expect("admission");
    resolver
        .refresh(&initial.model, "{}")
        .await
        .expect("resolve");
    bind_actual_keyless_observation(&f, &lease, &initial).await;
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    f.actor.shutdown().await;
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let view = facade.management.read().expect("view");
    let context = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .clone()
        .expect("bound");
    let authority = context.lifecycle.expect("membership");
    let descriptors = JsonFileStore::new(f.dir.path());
    descriptors
        .save(&view.descriptors)
        .expect("empty descriptors");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(descriptors))).expect("accounts");
    let source = Arc::new(CachedProviderModelSource::default());
    source.replace(
        CUSTOM.into(),
        facade
            .management
            .catalog_inventory(CUSTOM)
            .expect("shared fetched catalog"),
    );
    let providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        source,
    )
    .expect("registry");
    for name in ["future-a", "future-b"] {
        facade
            .vault
            .as_ref()
            .expect("synthetic vault")
            .put(&CredentialAlias::new(name), name.as_bytes())
            .expect("seed unrelated synthetic credential");
        accounts
            .add(CredentialDescriptor {
                alias: CredentialAlias::new(name),
                provider: CUSTOM.into(),
                base_url: None,
                auth_method: AuthMethod::ApiKey,
                identity: format!("synthetic {name}"),
                status: CredentialStatus::Ok,
                active: false,
                label: None,
                account_identity: None,
                created_at_ms: None,
                incarnation: 0,
                credential_digest: Some(format!("synthetic-{name}")),
            })
            .expect("new default candidate");
    }
    accounts
        .select(&CredentialAlias::new("future-b"))
        .expect("new default B");
    *facade.snapshot.lock().expect("current accounts") = accounts.list().to_vec();
    let revision = f
        .store
        .advance_management_revision()
        .await
        .expect("publication");
    facade.management.publish(
        revision,
        accounts.list().to_vec(),
        catalog_summaries(&accounts, &providers),
        providers.catalog_owners(),
        providers.catalog_profiles(),
    );
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("benign defaults")
            .is_empty()
    );
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("retained credential-free source"),
        4096
    );
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    let pair = f
        .hub
        .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
        .await
        .expect("pair")
        .expect("admitted keyless source");
    let mut captured = initial.clone();
    pair.restore_metadata(&mut captured)
        .expect("captured keyless route");
    assert!(captured.account_alias.is_none());
    let factory = AccountsProviderFactory::new_with_management(
        facade.snapshot.clone(),
        facade.management.clone(),
        VaultProvision::Available(facade.vault.clone().expect("synthetic vault")),
        TuningRecordingBuilder::new(),
    );
    let keyless = factory
        .resolve_for_quota_resume(&captured, crate::worker::WebCapabilityDegrade::default())
        .await
        .expect("actual factory keeps the admitted credential-free target");
    assert!(keyless.active_no_auth);
    assert!(keyless.account_incarnation.is_none());
    assert_eq!(keyless.account_alias.as_deref(), Some(CUSTOM));
    assert_eq!(keyless.model_catalog_key, pair.model_catalog_key);
    println!("QUOTA-DEFAULT credential-free target=retained incarnation=none pinned=false");
    assert!(captured.account_alias.is_none());
    accounts
        .remove(&CredentialAlias::new("future-b"))
        .expect("remove unrelated new account before publication");
    *facade.snapshot.lock().expect("current accounts") = accounts.list().to_vec();
    assert!(
        !f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("unrelated pending")
            .is_empty()
    );
    assert_eq!(
        quota_pair_dispatch(&lease, &initial)
            .await
            .expect("unrelated account cannot retire credential-free source"),
        4096
    );
    assert_eq!(
        astra_r18_record_primary(&f, &lease, &initial).await,
        vec![4096]
    );
    drop(providers);
    drop(accounts);
    drop(resolver);
    drop(lease);
    f.close().await;
}

#[tokio::test]
async fn lifecycle_maintained_catalog_carries_the_checked_lifecycle_generation() {
    for provider in [
        haider_provider::BEDROCK_PROVIDER_NAME,
        haider_provider::VERTEX_PROVIDER_NAME,
    ] {
        let names = std::collections::BTreeSet::from([provider.to_owned()]);
        let mut profiles = initial_provider_profiles(&names, INITIAL_MODEL);
        for profile in &mut profiles {
            profile.enabled = true;
        }
        let providers = ProviderRegistry::new(
            Box::new(super::super::accounts_tests::TestProviderStore(
                StdMutex::new(profiles),
            )) as Box<dyn ProviderRegistryStoreLike>,
            Vec::new(),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("maintained provider registry");
        let f = Fixture::start(
            Vec::new(),
            None,
            false,
            provider,
            AuthMethod::ApiKey,
            providers,
            None,
        )
        .await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let mut metadata = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("read")
            .expect("metadata");
        metadata.account_alias = Some("b".into());
        let mut checked = facade.management.read().expect("publication");
        assert!(
            crate::provider_registry::catalog_source_for_profile(
                &checked.catalog_profiles[provider]
            )
            .is_none()
        );
        f.hub
            .restore_quota_account_catalog(&mut checked, &metadata)
            .await
            .expect("maintained catalog control");
        assert!(
            checked.catalog_generation.is_some(),
            "maintained catalogs must carry the checked lifecycle generation"
        );
        assert!(facade.management.is_current(&checked));

        let probe = catalog_facts::install_read_probe(&facade.management);
        let read_hub = f.hub.clone();
        let read_metadata = metadata.clone();
        let mut read_view = facade.management.read().expect("read publication");
        let in_flight = tokio::spawn(async move {
            read_hub
                .restore_quota_account_catalog(&mut read_view, &read_metadata)
                .await
        });
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, probe.reached.notified())
            .await
            .expect("maintained pending-read boundary");
        let db = rusqlite::Connection::open(f.dir.path().join("store.sqlite")).expect("database");
        db.execute_batch("CREATE TRIGGER maintained_remove_failure BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic maintained account removal failure'); END;").expect("obstacle");
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: "maintained-remove-b".into(),
                alias: "b".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("maintained-remove-b"),
                    sink,
                },
            })))
            .await
            .expect("remove B");
        assert!(matches!(
            response_for(&mut frames, "maintained-remove-b").await,
            ResponseBody::Error { .. }
        ));
        assert!(
            !f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending")
                .is_empty()
        );
        // Even a witness built after the change must retain the generation of
        // the maintained facts that were checked before it.
        assert!(!facade.management.publication(&checked).is_current());
        probe.release.notify_one();
        assert!(
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, in_flight)
                .await
                .expect("maintained read completes")
                .expect("read task")
                .is_err()
        );
        println!(
            "MAINTAINED-LIFECYCLE provider={provider} positive=witnessed after-read=stale in-flight=refused"
        );
        db.execute_batch("DROP TRIGGER maintained_remove_failure;")
            .expect("cleanup");
        drop(db);
        f.close().await;
    }
}

#[tokio::test]
async fn lifecycle_failed_persistence_retains_current_target_across_restart() {
    struct FaultDescriptors {
        inner: JsonFileStore,
        fail: Arc<AtomicBool>,
    }
    impl StoreLike for FaultDescriptors {
        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            self.inner.load()
        }
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            self.inner.reserve_incarnation(floor)
        }
        fn save(&self, rows: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(HaiderError::new(
                    ErrorCode::Internal,
                    "synthetic descriptor write failure",
                    false,
                ));
            }
            self.inner.save(rows)
        }
    }
    struct FaultProfiles {
        inner: JsonProviderRegistryStore,
        fail: Arc<AtomicBool>,
    }
    impl ProviderRegistryStoreLike for FaultProfiles {
        fn load(&self) -> Result<Vec<ProviderProfileV1>, HaiderError> {
            self.inner.load()
        }
        fn load_document(
            &self,
        ) -> Result<crate::provider_registry::ProviderRegistryDocumentV1, HaiderError> {
            self.inner.load_document()
        }
        fn save(&self, rows: &[ProviderProfileV1]) -> Result<(), HaiderError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(HaiderError::new(
                    ErrorCode::Internal,
                    "synthetic provider write failure",
                    false,
                ));
            }
            self.inner.save(rows)
        }
    }
    for failure in ["account", "provider"] {
        for mode in [
            BoundaryMode::Native,
            BoundaryMode::Headless,
            BoundaryMode::Legacy,
        ] {
            let (mut f, lease, initial) = admit_fixture(
                Fixture::custom_with_recovery(
                    vec![Ok(catalog(16384)), Ok(catalog(8192))],
                    None,
                    true,
                )
                .await,
                false,
                false,
                mode,
            )
            .await;
            let resolver =
                quota_catalog_resolver(lease.clone(), initial.clone(), None, false).await;
            resolver.revalidate_resume().await.expect("admit B");
            resolver
                .refresh(&initial.model, "{}")
                .await
                .expect("capture B")
                .expect("route");
            let captured = f
                .hub
                .run_output_pair(&f.session, &RunId::new("rebind-test-run"))
                .await
                .expect("pair")
                .expect("admitted");
            let mut captured_metadata = initial.clone();
            captured
                .restore_metadata(&mut captured_metadata)
                .expect("captured route metadata");
            assert_eq!(
                captured_metadata.resolved_route_alias.as_deref(),
                Some("b"),
                "the quota run must be bound to B before changing the default"
            );
            assert_eq!(
                astra_r18_record_primary(&f, &lease, &initial).await,
                vec![4096]
            );
            f.actor.shutdown().await;
            let facade = f.hub.accounts().expect("facade").expect("accounts");
            let view = facade.management.read().expect("view");
            let authority = facade
                .management
                .catalog_evidence
                .lock()
                .expect("context")
                .as_ref()
                .expect("bound")
                .lifecycle
                .clone()
                .expect("authority");
            let descriptors = JsonFileStore::new(f.dir.path());
            descriptors
                .save(&view.descriptors)
                .expect("synthetic descriptors");
            let descriptor_failure = Arc::new(AtomicBool::new(false));
            let mut accounts =
                AccountStore::new(authority.wrap_descriptors(Box::new(FaultDescriptors {
                    inner: descriptors,
                    fail: descriptor_failure.clone(),
                })))
                .expect("accounts");
            let registry_dir = tempfile::tempdir().expect("registry");
            let profiles = JsonProviderRegistryStore::new(registry_dir.path());
            profiles
                .save(&view.catalog_profiles.values().cloned().collect::<Vec<_>>())
                .expect("initial profiles");
            let profile_failure = Arc::new(AtomicBool::new(false));
            let source = Arc::new(CachedProviderModelSource::default());
            source.replace(
                CUSTOM.into(),
                facade
                    .management
                    .catalog_inventory(CUSTOM)
                    .expect("fetched limits"),
            );
            let mut providers = ProviderRegistry::new(
                authority.wrap_profiles(Box::new(FaultProfiles {
                    inner: profiles,
                    fail: profile_failure.clone(),
                })),
                Vec::new(),
                source,
            )
            .expect("providers");
            let configure = ProviderConfigureInput {
                provider: CUSTOM.into(),
                api_family: None,
                origin: None,
                auth_requirement: None,
                enabled: true,
                models: vec!["another-model".into()],
                default_model: Some(MODEL.into()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                trust: None,
            };
            if failure == "account" {
                descriptor_failure.store(true, Ordering::Release);
                assert!(
                    accounts
                        .set_status(&CredentialAlias::new("b"), CredentialStatus::Revoked)
                        .is_err()
                );
                descriptor_failure.store(false, Ordering::Release);
                assert!(matches!(
                    accounts
                        .get(&CredentialAlias::new("b"))
                        .expect("unchanged B")
                        .status,
                    CredentialStatus::Ok
                ));
                // A completed provider change shares this scope but cannot
                // complete the failed account write.
                providers
                    .configure(configure)
                    .expect("independent provider change");
            } else {
                profile_failure.store(true, Ordering::Release);
                assert!(providers.configure(configure).is_err());
                profile_failure.store(false, Ordering::Release);
            }
            accounts
                .select(&CredentialAlias::new("a"))
                .expect("benign default");
            accounts
                .set_label(&CredentialAlias::new("b"), Some("benign label".into()))
                .expect("benign label");
            *facade.snapshot.lock().expect("current membership") = accounts.list().to_vec();
            let revision = f
                .store
                .advance_management_revision()
                .await
                .expect("unrelated publication");
            facade.management.publish(
                revision,
                accounts.list().to_vec(),
                catalog_summaries(&accounts, &providers),
                providers.catalog_owners(),
                providers.catalog_profiles(),
            );
            assert!(
                !f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("pending")
                    .is_empty()
            );
            assert!(quota_pair_dispatch(&lease, &initial).await.is_err());
            assert!(
                astra_r18_record_primary(&f, &lease, &initial)
                    .await
                    .is_empty()
            );
            drop(providers);
            drop(accounts);
            drop(resolver);
            let (restarted, sent) = super::restart::reopen_with_retained_lifecycle(
                f,
                lease,
                &initial,
                registry_dir.path(),
            )
            .await;
            assert!(
                restarted.is_err(),
                "{failure}/{mode:?}: unchanged target remains refused"
            );
            assert!(
                sent.is_empty(),
                "{failure}/{mode:?}: no primary or delegated request"
            );
            println!(
                "LIFECYCLE-WRITE-RESTART failure={failure} mode={mode:?} pending=true primary=0 delegated=0 compaction=0"
            );
        }
    }
}

// Independent ordinary account-import QA. Every source and vault is synthetic.
struct AstraR19Gcloud {
    same: bool,
    unknown: bool,
}
impl crate::gcloud::GcloudAccessTokenSource for AstraR19Gcloud {
    fn print_access_token(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, HaiderError> {
        let token = if self.same {
            b"synthetic-rotated-old-token".as_slice()
        } else {
            b"synthetic-new-token".as_slice()
        };
        Ok(zeroize::Zeroizing::new(token.to_vec()))
    }
    fn active_account_id(&self) -> Result<Option<String>, HaiderError> {
        if self.unknown {
            return Ok(None);
        }
        Ok(Some(
            if self.same {
                "synthetic-old@example.invalid"
            } else {
                "synthetic-new@example.invalid"
            }
            .into(),
        ))
    }
}
struct AstraR19CountedGcloud(std::sync::atomic::AtomicUsize);
impl crate::gcloud::GcloudAccessTokenSource for AstraR19CountedGcloud {
    fn active_account_id(&self) -> Result<Option<String>, HaiderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some("synthetic-old@example.invalid".into()))
    }
    fn print_access_token(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, HaiderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(zeroize::Zeroizing::new(b"synthetic-new-token".to_vec()))
    }
}
struct AstraR19ChangingGcloud(std::sync::atomic::AtomicUsize);
impl crate::gcloud::GcloudAccessTokenSource for AstraR19ChangingGcloud {
    fn print_access_token(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, HaiderError> {
        Ok(zeroize::Zeroizing::new(b"synthetic-new-token".to_vec()))
    }
    fn active_account_id(&self) -> Result<Option<String>, HaiderError> {
        let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
        Ok(Some(
            if first {
                "synthetic-old@example.invalid"
            } else {
                "synthetic-new@example.invalid"
            }
            .into(),
        ))
    }
}

struct AstraR19FailVault {
    inner: Arc<dyn Vault>,
    fail: bool,
    write_first: bool,
    lost: bool,
    database: std::path::PathBuf,
    require_fence: bool,
}
impl Vault for AstraR19FailVault {
    fn put(&self, alias: &CredentialAlias, bytes: &[u8]) -> Result<(), HaiderError> {
        if self.require_fence {
            let db = rusqlite::Connection::open(&self.database).expect("database");
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM account_catalog_updates WHERE kind='lifecycle'",
                    [],
                    |row| row.get(0),
                )
                .expect("pending at vault write");
            assert!(count > 0, "intent must precede vault write");
        }
        if self.write_first {
            self.inner.put(alias, bytes)?;
        }
        assert!(!self.lost, "synthetic lost vault worker");
        if self.fail {
            return Err(HaiderError::new(
                ErrorCode::Internal,
                "synthetic import write failure",
                false,
            ));
        }
        self.inner.put(alias, bytes)
    }
    fn resolve(
        &self,
        alias: &CredentialAlias,
    ) -> Result<haider_accounts::SecretHandle, HaiderError> {
        self.inner.resolve(alias)
    }
    fn delete(&self, alias: &CredentialAlias) -> Result<(), HaiderError> {
        self.inner.delete(alias)
    }
    fn list(&self) -> Result<Vec<CredentialAlias>, HaiderError> {
        self.inner.list()
    }
}

struct ImportDescriptorStore {
    inner: JsonFileStore,
    fail: Arc<AtomicBool>,
}
impl StoreLike for ImportDescriptorStore {
    fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
        self.inner.load()
    }
    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        self.inner.reserve_incarnation(floor)
    }
    fn save(&self, rows: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        if self.fail.load(Ordering::Acquire) {
            return Err(HaiderError::new(
                ErrorCode::Internal,
                "synthetic import descriptor failure",
                false,
            ));
        }
        self.inner.save(rows)
    }
}

#[tokio::test]
async fn astra_r19_gcloud_import_lifecycle() {
    let mut wrong = Vec::new();
    for (label, same, fail, write_first, lost, unknown, heal) in [
        ("new-account", false, false, false, false, false, false),
        ("same-account", true, false, false, false, false, false),
        (
            "account-kind-provider",
            true,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "account-kind-method",
            true,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "failed-descriptor",
            false,
            false,
            false,
            false,
            false,
            false,
        ),
        ("restore-attention", true, false, false, false, false, true),
        (
            "failed-new-account",
            false,
            true,
            false,
            false,
            false,
            false,
        ),
        (
            "changed-write-failure",
            false,
            true,
            true,
            false,
            false,
            false,
        ),
        ("lost-vault-worker", false, false, true, true, false, false),
        (
            "lost-expired-account",
            false,
            false,
            true,
            true,
            false,
            true,
        ),
        (
            "lost-same-expired-account",
            true,
            false,
            true,
            true,
            false,
            true,
        ),
        (
            "lost-same-attention-account",
            true,
            false,
            true,
            true,
            false,
            true,
        ),
        ("unknown-account", false, false, false, false, true, false),
        (
            "failed-unknown-retry",
            false,
            true,
            true,
            false,
            true,
            false,
        ),
        (
            "lost-unknown-account",
            false,
            false,
            true,
            true,
            true,
            false,
        ),
        ("changing-source", true, false, false, false, false, false),
        ("restore-expired", true, false, false, false, false, true),
        (
            "failed-expired-descriptor",
            true,
            false,
            false,
            false,
            false,
            true,
        ),
        (
            "failed-attention-descriptor",
            true,
            false,
            false,
            false,
            false,
            true,
        ),
    ] {
        let provider = haider_provider::VERTEX_PROVIDER_NAME;
        let names = std::collections::BTreeSet::from([provider.to_owned()]);
        let mut profiles = initial_provider_profiles(&names, INITIAL_MODEL);
        for profile in &mut profiles {
            profile.enabled = true;
            profile.base_url=Some("http://127.0.0.1:32129/v1/projects/synthetic/locations/global/publishers/anthropic/models".into());
        }
        let providers = ProviderRegistry::new(
            Box::new(super::accounts_tests::TestProviderStore(StdMutex::new(
                profiles,
            ))) as Box<dyn ProviderRegistryStoreLike>,
            Vec::new(),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("profiles");
        let mut f = Fixture::start(
            Vec::new(),
            None,
            false,
            provider,
            AuthMethod::ApiKey,
            providers,
            None,
        )
        .await;
        f.actor.force_and_join().await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let old_view = facade.management.read().expect("view");
        let authority = facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .as_ref()
            .expect("context")
            .lifecycle
            .clone()
            .expect("authority");
        let descriptors = JsonFileStore::new(f.dir.path());
        descriptors
            .save(&old_view.descriptors)
            .expect("save synthetic descriptors");
        let descriptor_failure = Arc::new(AtomicBool::new(false));
        let mut accounts =
            AccountStore::new(authority.wrap_descriptors(Box::new(ImportDescriptorStore {
                inner: descriptors,
                fail: descriptor_failure.clone(),
            })))
            .expect("accounts");
        let mut providers = ProviderRegistry::new(
            authority.wrap_profiles(Box::new(super::accounts_tests::TestProviderStore(
                StdMutex::new(old_view.catalog_profiles.values().cloned().collect()),
            ))),
            Vec::new(),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("registry");
        let alias = CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS);
        let mut identity = api_key_identity(provider, b"synthetic-old-token");
        identity.account_id = (!unknown).then(|| "synthetic-old@example.invalid".into());
        let mut descriptor = accounts
            .get(&CredentialAlias::new("b"))
            .expect("template")
            .clone();
        descriptor.alias = alias.clone();
        descriptor.incarnation = 0;
        descriptor.credential_digest = None;
        descriptor.account_identity = Some(identity);
        descriptor.active = true;
        if label == "account-kind-provider" {
            descriptor.provider = HAIDER_CODE_PROVIDER_NAME.into();
        }
        if label == "account-kind-method" {
            descriptor.auth_method = AuthMethod::OAuth;
        }
        if heal {
            descriptor.status = if label.contains("attention") {
                CredentialStatus::NeedsAttention {
                    reason: CredentialAttentionReason::SourceUnreadable,
                }
            } else {
                CredentialStatus::Expired
            };
        }
        accounts.add(descriptor).expect("add gcloud account");
        let vault = Arc::new(crate::profile_vault::ProfileVault::new(
            Arc::new(haider_accounts::FileVault::new(
                f.dir.path().join("import-vault"),
            )),
            "catalog-owner-test",
        )) as Arc<dyn Vault>;
        vault
            .put(&alias, b"synthetic-old-token")
            .expect("seed synthetic value");
        *facade.snapshot.lock().expect("snapshot") = accounts.list().to_vec();
        let revision = f
            .store
            .advance_management_revision()
            .await
            .expect("revision");
        facade.management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(&accounts, &providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
        assert!(
            f.store
                .pending_account_lifecycle_changes()
                .await
                .expect("no pending")
                .is_empty()
        );
        if label.starts_with("account-kind-") {
            let before = accounts.list().to_vec();
            let source = Arc::new(AstraR19CountedGcloud(std::sync::atomic::AtomicUsize::new(
                0,
            )));
            let (sink, mut frames) = super::accounts_tests::channel_sink();
            lifecycle::begin_command(Some(&facade.management));
            handle_gcloud_import(
                &f.store,
                &mut accounts,
                authority.wrap_vault(vault.clone()),
                &facade.snapshot,
                Some(&facade.management),
                &mut providers,
                source.clone(),
                DeviceImportJob {
                    command_id: label.into(),
                    candidate: "synthetic-gcloud-candidate".into(),
                    discovery_disabled: true,
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("conflict"),
                        sink,
                    },
                },
            )
            .await;
            let response = response_for(&mut frames, "conflict").await;
            assert!(
                matches!(&response, ResponseBody::Error { code, .. } if code == ERROR_CODE_INVALID_ARGUMENT),
                "conflicting account kind must refuse: {response:?}"
            );
            assert_eq!(
                source.0.load(Ordering::SeqCst),
                0,
                "conflicting accounts do not query gcloud"
            );
            assert_eq!(accounts.list(), before.as_slice());
            assert_eq!(
                vault
                    .resolve(&alias)
                    .expect("preserved synthetic value")
                    .expose_secret(),
                b"synthetic-old-token"
            );
            assert!(
                f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("no mutation")
                    .is_empty()
            );
            println!(
                "ASTRA-R19-GCLOUD label={label} source-queries=0 writes=0 pending=0 pass=true"
            );
            f.close().await;
            continue;
        }
        let mut metadata = f
            .hub
            .session_metadata(&f.session)
            .await
            .expect("metadata")
            .expect("exists");
        metadata.account_alias = Some(alias.as_str().into());
        metadata.resolved_route_alias = Some(alias.as_str().into());
        metadata.model = "claude-fable-5".into();
        metadata.resolved_model = None;
        metadata.model_catalog_key = Some(
            catalog_scope_for_descriptor(
                providers.get(provider).expect("profile"),
                accounts.get(&alias),
            )
            .expect("scope")
            .key,
        );
        let control = f
            .hub
            .quota_dispatch_budget(&metadata, Some(alias.as_str()), 4096, 0)
            .await;
        println!("ASTRA-R19-GCLOUD label={label} before={control:?}");
        if heal {
            assert!(control.is_err());
        } else {
            assert_eq!(control.expect("positive quota budget control"), 4096);
        }
        let (sink, mut frames) = super::accounts_tests::channel_sink();
        lifecycle::begin_command(Some(&facade.management));
        descriptor_failure.store(label.contains("descriptor"), Ordering::Release);
        let gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource> = if label == "changing-source"
        {
            Arc::new(AstraR19ChangingGcloud(std::sync::atomic::AtomicUsize::new(
                0,
            )))
        } else {
            Arc::new(AstraR19Gcloud { same, unknown })
        };
        handle_gcloud_import(
            &f.store,
            &mut accounts,
            authority.wrap_vault(Arc::new(AstraR19FailVault {
                inner: vault.clone(),
                fail,
                write_first,
                lost,
                database: f.dir.path().join("store.sqlite"),
                require_fence: !same || heal,
            })),
            &facade.snapshot,
            Some(&facade.management),
            &mut providers,
            gcloud,
            DeviceImportJob {
                command_id: format!("r19-{label}"),
                candidate: "synthetic-gcloud-candidate".into(),
                discovery_disabled: true,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("import"),
                    sink,
                },
            },
        )
        .await;
        descriptor_failure.store(false, Ordering::Release);
        let response = response_for(&mut frames, "import").await;
        let pending = f
            .store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending");
        let old = f
            .hub
            .quota_dispatch_budget(&metadata, Some(alias.as_str()), 4096, 0)
            .await;
        let mut selected = metadata.clone();
        selected.model_catalog_key = Some(
            catalog_scope_for_descriptor(
                providers.get(provider).expect("profile"),
                accounts.get(&alias),
            )
            .expect("new scope")
            .key,
        );
        let fresh = f
            .hub
            .quota_dispatch_budget(&selected, Some(alias.as_str()), 4096, 0)
            .await;
        let budget_matches = if label == "changing-source" {
            assert_eq!(
                vault
                    .resolve(&alias)
                    .expect("unchanged synthetic vault")
                    .expose_secret(),
                b"synthetic-old-token"
            );
            pending.is_empty()
                && old.as_ref().is_ok_and(|n| *n == 4096)
                && fresh.as_ref().is_ok_and(|n| *n == 4096)
        } else if same && !fail && !lost && !label.contains("descriptor") {
            pending.is_empty() && fresh.as_ref().is_ok_and(|n| *n == 4096)
        } else if fail || lost || label.contains("descriptor") {
            !pending.is_empty() && old.is_err()
        } else {
            pending.is_empty() && old.is_err() && fresh.as_ref().is_ok_and(|n| *n == 4096)
        };
        let expected_success =
            !fail && !lost && !label.contains("descriptor") && label != "changing-source";
        let pass = budget_matches
            && matches!(&response, ResponseBody::AccountImportDevice { .. }) == expected_success;
        println!(
            "ASTRA-R19-GCLOUD label={label} response={response:?} pending_count={} old={old:?} fresh={fresh:?} pass={pass}",
            pending.len()
        );
        if !pass {
            wrong.push(label);
        }
        assert!(pass, "{label}: account import lifecycle");
        if label == "changed-write-failure" {
            // The first failed write left new bytes in the vault. A failed
            // repair to the descriptor's old account cannot attest those bytes.
            let (sink, mut repair_frames) = super::accounts_tests::channel_sink();
            lifecycle::begin_command(Some(&facade.management));
            handle_gcloud_import(
                &f.store,
                &mut accounts,
                authority.wrap_vault(Arc::new(AstraR19FailVault {
                    inner: vault.clone(),
                    fail: true,
                    write_first: false,
                    lost: false,
                    database: f.dir.path().join("store.sqlite"),
                    require_fence: true,
                })),
                &facade.snapshot,
                Some(&facade.management),
                &mut providers,
                Arc::new(AstraR19Gcloud {
                    same: true,
                    unknown: false,
                }),
                DeviceImportJob {
                    command_id: "failed-repair".into(),
                    candidate: "synthetic-gcloud-candidate".into(),
                    discovery_disabled: true,
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("repair"),
                        sink,
                    },
                },
            )
            .await;
            assert!(matches!(
                response_for(&mut repair_frames, "repair").await,
                ResponseBody::Error { .. }
            ));
            assert!(
                f.hub
                    .quota_dispatch_budget(&metadata, Some(alias.as_str()), 4096, 0)
                    .await
                    .is_err(),
                "a failed repair must retain the import refusal"
            );
            println!("ASTRA-R19-GCLOUD failed-repair=refused");
            import_status_commands(&f, accounts, providers, vault, &metadata).await;
            f.close().await;
            continue;
        }
        if label == "failed-new-account"
            || label == "failed-descriptor"
            || label == "new-account"
            || label == "unknown-account"
            || label == "failed-unknown-retry"
        {
            let (sink, mut retry_frames) = super::accounts_tests::channel_sink();
            lifecycle::begin_command(Some(&facade.management));
            handle_gcloud_import(
                &f.store,
                &mut accounts,
                authority.wrap_vault(vault.clone()),
                &facade.snapshot,
                Some(&facade.management),
                &mut providers,
                Arc::new(AstraR19Gcloud {
                    same: label == "failed-new-account",
                    unknown,
                }),
                DeviceImportJob {
                    command_id: format!("retry-{label}"),
                    candidate: "synthetic-gcloud-candidate".into(),
                    discovery_disabled: true,
                    route: LoginRoute {
                        request_id: haider_rpc::RequestId::new("retry"),
                        sink,
                    },
                },
            )
            .await;
            assert!(
                matches!(
                    response_for(&mut retry_frames, "retry").await,
                    ResponseBody::AccountImportDevice { .. }
                ),
                "retry succeeds"
            );
            assert!(
                f.store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("retry pending")
                    .is_empty(),
                "retry completes pending changes"
            );
            let mut current = selected.clone();
            current.model_catalog_key = Some(
                catalog_scope_for_descriptor(
                    providers.get(provider).expect("profile"),
                    accounts.get(&alias),
                )
                .expect("retry scope")
                .key,
            );
            if label == "failed-unknown-retry" {
                assert!(
                    f.hub
                        .quota_dispatch_budget(&metadata, Some(alias.as_str()), 4096, 0)
                        .await
                        .is_err(),
                    "vault bytes left by a failed unknown-source import cannot prove the old account"
                );
            }
            assert_eq!(
                f.hub
                    .quota_dispatch_budget(&current, Some(alias.as_str()), 4096, 0)
                    .await
                    .expect("retry budget"),
                4096
            );
        }
        let restart = label.starts_with("lost-")
            || label == "same-account"
            || label.contains("descriptor") && heal;
        if restart {
            JsonProviderRegistryStore::new(f.dir.path())
                .save(
                    &providers
                        .catalog_profiles()
                        .into_values()
                        .collect::<Vec<_>>(),
                )
                .expect("persist providers for restart");
        }
        drop(accounts);
        drop(providers);
        if restart {
            let digest = blake3::hash(
                vault
                    .resolve(&alias)
                    .expect("durable synthetic credential")
                    .expose_secret(),
            )
            .to_hex()
            .to_string();
            import_restart(f, &metadata, label != "same-account", &digest).await;
        } else {
            f.close().await;
        }
    }
    println!("ASTRA-R19-GCLOUD rows=19 wrong={}", wrong.len());
    assert!(wrong.is_empty(), "gcloud lifecycle consistency: {wrong:?}");
}

/// Close SQLite and construct fresh production account authority after the vault
/// write. The positive control proves that startup can still serve valid facts.
async fn import_restart(
    f: Fixture,
    metadata: &SessionMetadataV1,
    pending: bool,
    vault_digest: &str,
) {
    let Fixture {
        dir,
        store,
        mut actor,
        hub,
        connection,
        ..
    } = f;
    let generation = store.worker_generation();
    connection.close().await.expect("close connection");
    hub.shutdown().await.expect("close hub");
    actor.force_and_join().await;
    store.close().await.expect("close SQLite");
    let (store, hub) = crate::session_hub::open_retention_test_hub(dir.path())
        .await
        .expect("reopen SQLite");
    assert!(store.worker_generation() > generation);
    let names =
        std::collections::BTreeSet::from([haider_provider::VERTEX_PROVIDER_NAME.to_owned()]);
    let mut runtime = AccountsRuntime::initialize(
        &store,
        &AccountsDependencies {
            vault: VaultProvision::Available(Arc::new(haider_accounts::FileVault::new(
                dir.path().join("import-vault"),
            ))),
            gcloud: Arc::new(super::accounts_tests::UnreachableGcloud),
            ..AccountsDependencies::default()
        },
        dir.path(),
        "catalog-owner-test",
        "import-restart",
        "unused",
        &names,
        true,
        None,
    )
    .await
    .expect("production account startup");
    hub.install_accounts(runtime.facade.clone())
        .expect("fresh account authority");
    let retained = runtime
        .facade
        .vault
        .as_ref()
        .expect("reopened synthetic vault")
        .resolve(&CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS))
        .expect("credential survived restart");
    assert_eq!(
        blake3::hash(retained.expose_secret()).to_hex().as_str(),
        vault_digest,
        "restart preserves the actually written synthetic credential"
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
    .expect("actual startup reconciliation");
    let budget = hub
        .quota_dispatch_budget(metadata, Some(crate::gcloud::VERTEX_GCLOUD_ALIAS), 4096, 0)
        .await;
    if pending {
        assert!(
            budget.is_err(),
            "restart retains unfinished vault replacement refusal"
        );
    } else {
        assert_eq!(budget.expect("same account restart control"), 4096);
    }
    assert_eq!(
        !store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending after restart")
            .is_empty(),
        pending
    );
    hub.shutdown().await.expect("stop reopened hub");
    if let Some(actor) = runtime.actor.as_mut() {
        actor.force_and_join().await;
    }
    store.close().await.expect("close reopened SQLite");
}

/// Ordinary status commands must not authorize material from an unfinished
/// import, even after they restore usability or change the provider coordinate.
async fn import_status_commands(
    f: &Fixture,
    accounts: AccountStore<Box<dyn StoreLike>>,
    providers: ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    vault: Arc<dyn Vault>,
    metadata: &SessionMetadataV1,
) {
    let facade = f.hub.accounts().expect("facade").expect("accounts");
    let alias = CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS);
    let descriptor = accounts.get(&alias).expect("old descriptor").clone();
    f.store
        .login_claim_receipt(
            "synthetic-gcloud-seed".into(),
            alias.as_str().into(),
            serde_json::json!({"physical_alias": alias}).to_string(),
        )
        .await
        .expect("seed receipt");
    f.store
        .finalize_login_receipt(
            "synthetic-gcloud-seed".into(),
            LoginReceiptResponse {
                descriptor: descriptor.clone(),
            },
        )
        .await
        .expect("confirmed synthetic account");
    let quota = resolved_quota_account(&f.store, &descriptor)
        .await
        .expect("confirmed account");
    let evidence_cache = facade
        .management
        .catalog_evidence
        .lock()
        .expect("catalog context")
        .as_ref()
        .expect("bound catalog")
        .cache
        .clone();
    let providers = providers.with_catalog_evidence_cache(evidence_cache.clone());
    let repair_vault = vault.clone();
    let mut actor = start_account_actor(AccountActorConfig {
        store: f.store.clone(),
        accounts,
        vault,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: facade.snapshot.clone(),
        management: Some(facade.management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(true),
        profile_id: "catalog-owner-test".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: super::accounts_tests::empty_source_registry(),
        source_snapshot: super::accounts_tests::empty_source_snapshot(),
    });
    let (completed, result) = tokio::sync::oneshot::channel();
    actor
        .commands()
        .send(AccountCommand::ResolveCredential {
            provider: descriptor.provider.clone(),
            model: None,
            failure: Some((alias.clone(), RotationTrigger::AuthExpired)),
            quota_account: Some(quota.clone()),
            require_quota_match: false,
            completed,
        })
        .await
        .expect("send actual credential-status change");
    let _ = result.await.expect("status completion");
    let current = facade
        .snapshot
        .lock()
        .expect("current descriptors")
        .iter()
        .find(|row| row.alias == alias)
        .expect("expired account")
        .clone();
    let quota = resolved_quota_account(&f.store, &current)
        .await
        .expect("current account context");
    let (completed, result) = tokio::sync::oneshot::channel();
    actor
        .commands()
        .send(AccountCommand::MarkLimited {
            alias: alias.clone(),
            quota_account: Some(quota),
            until_ms: unix_ms_after(Duration::from_secs(60)),
            window: Some("weekly".into()),
            reset_unknown: false,
            completed,
        })
        .await
        .expect("send actual usability restoration");
    assert!(
        result.await.expect("limited completion").is_err(),
        "unfinished import cannot advertise status success"
    );
    assert!(matches!(
        facade
            .snapshot
            .lock()
            .expect("current descriptors")
            .iter()
            .find(|row| row.alias == alias)
            .expect("current account")
            .status,
        CredentialStatus::Limited { .. }
    ));
    assert!(
        !f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending import")
            .is_empty()
    );
    assert!(
        f.hub
            .quota_dispatch_budget(metadata, Some(alias.as_str()), 4096, 0)
            .await
            .is_err(),
        "a healthy-looking descriptor cannot authorize the changed vault material"
    );
    actor.shutdown().await;
    let authority = facade
        .management
        .catalog_evidence
        .lock()
        .expect("context")
        .as_ref()
        .expect("bound")
        .lifecycle
        .clone()
        .expect("authority");
    let mut accounts =
        AccountStore::new(authority.wrap_descriptors(Box::new(JsonFileStore::new(f.dir.path()))))
            .expect("current account store");
    let view = facade.management.read().expect("current view");
    let mut providers = ProviderRegistry::new(
        authority.wrap_profiles(Box::new(super::accounts_tests::TestProviderStore(
            StdMutex::new(view.catalog_profiles.values().cloned().collect()),
        ))),
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("providers")
    .with_catalog_evidence_cache(evidence_cache);
    lifecycle::begin_command(Some(&facade.management));
    accounts
        .mint_incarnation(&alias)
        .expect("unrelated account coordinate");
    accounts
        .set_status(&alias, CredentialStatus::Ok)
        .expect("healthy-looking metadata without a credential intake");
    refresh_resolver_snapshot(&facade.snapshot, &accounts);
    let revision = f
        .store
        .advance_management_revision()
        .await
        .expect("publish coordinate");
    facade.management.publish(
        revision,
        accounts.list().to_vec(),
        catalog_summaries(&accounts, &providers),
        providers.catalog_owners(),
        providers.catalog_profiles(),
    );
    assert!(
        lifecycle::complete_command(&f.store, Some(&facade.management), &accounts, &providers)
            .await
            .is_err(),
        "an unrelated coordinate cannot complete credential intake"
    );
    let mut current = metadata.clone();
    current.model_catalog_key = Some(
        catalog_scope_for_descriptor(
            providers.get(&descriptor.provider).expect("profile"),
            accounts.get(&alias),
        )
        .expect("new coordinate")
        .key,
    );
    let refused = f
        .hub
        .quota_dispatch_budget(&current, Some(alias.as_str()), 4096, 0)
        .await;
    println!("ASTRA-R24-INTAKE-COORDINATE healthy=true before_repair={refused:?}");
    assert!(
        refused.is_err(),
        "unfinished intake follows its healthy-looking account across coordinates"
    );

    // The identical healthy coordinate must become usable after a real import.
    // This distinguishes its pending intake from unrelated quota/model refusals.
    let (sink, mut frames) = super::accounts_tests::channel_sink();
    lifecycle::begin_command(Some(&facade.management));
    handle_gcloud_import(
        &f.store,
        &mut accounts,
        authority.wrap_vault(repair_vault),
        &facade.snapshot,
        Some(&facade.management),
        &mut providers,
        Arc::new(AstraR19Gcloud {
            same: true,
            unknown: false,
        }),
        DeviceImportJob {
            command_id: "healthy-coordinate-repair".into(),
            candidate: "synthetic-gcloud-candidate".into(),
            discovery_disabled: true,
            route: LoginRoute {
                request_id: haider_rpc::RequestId::new("healthy-coordinate-repair"),
                sink,
            },
        },
    )
    .await;
    assert!(matches!(
        response_for(&mut frames, "healthy-coordinate-repair").await,
        ResponseBody::AccountImportDevice { .. }
    ));
    assert!(
        f.store
            .pending_account_lifecycle_changes()
            .await
            .expect("completed healthy-coordinate repair")
            .is_empty()
    );
    assert_eq!(
        f.hub
            .quota_dispatch_budget(&current, Some(alias.as_str()), 4096, 0)
            .await
            .expect("same coordinate after successful import"),
        4096
    );
    println!("ASTRA-R24-INTAKE-COORDINATE healthy=true after_repair=4096 pending=0");
}

#[tokio::test]
async fn lifecycle_injected_catalog_distinguishes_missing_accounts_from_pending_changes() {
    use super::super::accounts_tests::{open_store, test_store_dir};
    for injected in [false, true] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let names = std::collections::BTreeSet::from([OPENAI_OAUTH_PROVIDER_NAME.to_owned()]);
        let dependencies = AccountsDependencies {
            vault: VaultProvision::Available(Arc::new(MemoryVault::new())),
            gcloud: Arc::new(super::super::accounts_tests::UnreachableGcloud),
            ..AccountsDependencies::default()
        };
        let mut runtime = AccountsRuntime::initialize(
            &store,
            &dependencies,
            dir.path(),
            "injected-catalog-control",
            "injected-catalog-worker",
            "gpt-5.6-sol",
            &names,
            true,
            injected.then_some(&names),
        )
        .await
        .expect("synthetic account runtime");
        let management = &runtime.facade.management;
        let view = management.read().expect("publication");
        assert!(view.descriptors.is_empty());
        let read = management
            .account_catalog(&view, OPENAI_OAUTH_PROVIDER_NAME, None, &store)
            .await;
        assert_eq!(
            read.is_ok(),
            injected,
            "only the injected factory owns credentials"
        );
        assert!(
            management
                .account_catalog(
                    &view,
                    OPENAI_OAUTH_PROVIDER_NAME,
                    Some("removed-account"),
                    &store
                )
                .await
                .is_err(),
            "a named missing account is never an injected credential-free route"
        );
        if injected {
            let authority = management
                .catalog_evidence
                .lock()
                .expect("context")
                .as_ref()
                .expect("evidence")
                .lifecycle
                .clone()
                .expect("authority");
            let (_, scope) = authority
                .producer(
                    OPENAI_OAUTH_PROVIDER_NAME,
                    None,
                    &view.catalog_profiles[OPENAI_OAUTH_PROVIDER_NAME],
                    None,
                )
                .expect("injected producer");
            store
                .begin_account_lifecycle_change_blocking(&scope)
                .expect("real pending change");
            assert!(
                management
                    .account_catalog(&view, OPENAI_OAUTH_PROVIDER_NAME, None, &store)
                    .await
                    .is_err(),
                "injected factories still respect a pending lifecycle change"
            );
            store
                .complete_account_lifecycle_change(scope)
                .await
                .expect("completed change");
            assert!(
                management
                    .account_catalog(&view, OPENAI_OAUTH_PROVIDER_NAME, None, &store)
                    .await
                    .is_ok(),
                "completed lifecycle work restores the healthy injected catalog"
            );
        }
        if let Some(actor) = runtime.actor.as_mut() {
            actor.shutdown().await;
        }
        drop(runtime);
        store.close().await.expect("close store");
    }
}

#[tokio::test]
async fn lifecycle_unrelated_pending_work_keeps_only_its_own_account_fenced() {
    for kind in ["login", "oauth", "staged cleanup", "other provider"] {
        let (f, lease, initial) = fixture(Update::Same, false, true).await;
        let facade = f.hub.accounts().expect("facade").expect("accounts");
        let view = facade.management.read().expect("publication");
        let authority = facade
            .management
            .catalog_evidence
            .lock()
            .expect("context")
            .as_ref()
            .expect("evidence")
            .lifecycle
            .clone()
            .expect("authority");
        let a = view
            .descriptors
            .iter()
            .find(|row| row.alias.as_str() == "a")
            .expect("A");
        let scope_a = authority.scope_for_account(&view.catalog_profiles[PROVIDER], Some(a));
        if kind == "login" {
            let identity = LoginIdentity {
                provider: PROVIDER.into(),
                resolved_model: MODEL.into(),
                display_alias: Some("a".into()),
                physical_alias: "a".into(),
                replace_existing: true,
            };
            let json = identity.canonical_json().expect("login coordinates");
            f.store
                .login_claim_receipt(
                    "unrelated-login".into(),
                    blake3::hash(json.as_bytes()).to_hex().to_string(),
                    json,
                )
                .await
                .expect("pending login");
        } else if kind == "other provider" {
            let profile = &view.catalog_profiles[OPENAI_PROVIDER_NAME];
            let identity = ProviderConfigureIdentity {
                input: ProviderConfigureInput {
                    provider: OPENAI_PROVIDER_NAME.into(),
                    api_family: None,
                    origin: None,
                    auth_requirement: None,
                    enabled: true,
                    models: profile.configured_models.clone(),
                    default_model: profile.default_model.clone(),
                    response_open_timeout_ms: None,
                    chunk_idle_timeout_ms: None,
                    semantic_progress_timeout_ms: None,
                    trust: None,
                },
                expected_revision: view.revision,
            };
            let (json, digest) = command_json(&identity).expect("provider coordinates");
            f.store
                .management_claim_receipt::<ProviderReceipt>(
                    "unrelated-provider".into(),
                    PROVIDER_CONFIGURE_METHOD.into(),
                    digest,
                    json,
                    None,
                    Some(view.revision),
                )
                .await
                .expect("pending other provider");
        } else {
            let identity = OAuthAddIdentity {
                provider: PROVIDER.into(),
                display_alias: "a".into(),
                physical_alias: if kind == "staged cleanup" {
                    "unpublished-proposed-alias"
                } else {
                    "a"
                }
                .into(),
                auth_method: "oauth".into(),
                recovery_target: None,
            };
            let json = identity.canonical_json().expect("OAuth coordinates");
            f.store
                .account_add_claim_receipt(
                    "unrelated-oauth".into(),
                    blake3::hash(json.as_bytes()).to_hex().to_string(),
                    json,
                )
                .await
                .expect("pending OAuth add");
            if kind == "staged cleanup" {
                f.store
                    .finalize_account_add_receipt(
                        "unrelated-oauth".into(),
                        AccountAddReceiptResponse {
                            descriptor: a.clone(),
                        },
                    )
                    .await
                    .expect("committed receipt");
            }
            facade
                .vault
                .as_ref()
                .expect("synthetic vault")
                .put(
                    &oauth_staging_alias("unrelated-oauth"),
                    b"synthetic retained stage",
                )
                .expect("unfinished staging cleanup");
        }
        authority
            .wrap_vault(facade.vault.clone().expect("synthetic vault"))
            .put(&a.alias, b"synthetic unfinished credential intake")
            .expect("unfinished A intake through the production vault boundary");
        assert_eq!(
            quota_pair_dispatch(&lease, &initial)
                .await
                .expect("healthy B remains available"),
            4096,
            "{kind}"
        );
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: format!("unrelated-remove-b-{kind}"),
                alias: "b".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("unrelated-remove-b"),
                    sink,
                },
            })))
            .await
            .expect("remove B");
        assert!(
            matches!(
                response_for(&mut frames, "unrelated-remove-b").await,
                ResponseBody::AccountRemove { .. }
            ),
            "{kind}: B's completed removal must not wait for unrelated work"
        );
        let pending = f
            .store
            .pending_account_lifecycle_changes()
            .await
            .expect("pending account changes");
        assert!(
            pending.iter().any(|(scope, _)| scope == &scope_a),
            "{kind}: A intake remains pending"
        );
        assert_eq!(pending.len(), 1, "{kind}: B's record is completed");
        let view = facade.management.read().expect("latest publication");
        assert!(
            facade
                .management
                .account_catalog(&view, PROVIDER, Some("a"), &f.store)
                .await
                .is_err(),
            "{kind}: A still refuses"
        );
        let (sink, mut frames) = super::super::accounts_tests::channel_sink();
        f.actor
            .commands()
            .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                command_id: format!("unrelated-remove-a-{kind}"),
                alias: "a".into(),
                expected_revision: None,
                route: LoginRoute {
                    request_id: haider_rpc::RequestId::new("unrelated-remove-a"),
                    sink,
                },
            })))
            .await
            .expect("remove A");
        let response = response_for(&mut frames, "unrelated-remove-a").await;
        if kind == "other provider" {
            assert!(
                matches!(response, ResponseBody::AccountRemove { .. }),
                "unrelated provider work does not block A: {response:?}"
            );
        } else {
            assert!(
                matches!(response, ResponseBody::Error { .. }),
                "{kind}: A's unfinished receipt or actual staged cleanup must remain fenced: {response:?}"
            );
        }
        drop(lease);
        f.close().await;
    }
}
