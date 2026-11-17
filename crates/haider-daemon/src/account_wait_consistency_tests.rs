#![allow(clippy::expect_used)]
use super::accounts_tests::{
    TestProviderStore, TuningRecordingBuilder, channel_sink, empty_source_registry,
    empty_source_snapshot, enterprise_metadata, expect_error, open_store, test_store_dir,
};
use super::*;
use crate::worker::ProviderFactory as _;

fn saved_account_model(provider: &str) -> &'static str {
    match provider {
        HAIDER_CODE_PROVIDER_NAME => haider_provider::subscription_static_model_ids(provider)
            .first()
            .copied()
            .expect("Haider Code fixture has a maintained model"),
        OPENAI_OAUTH_PROVIDER_NAME => "gpt-5.6-sol",
        _ => "fake-model",
    }
}

/// The account actor publishes this registry after every account change.
/// Keep all four matrix families and their fixture models available in the
/// initial snapshot and every later publication. These account/quota fixtures
/// disable optional discovery so synthetic credentials never trigger catalog I/O.
fn saved_account_provider_registry() -> ProviderRegistry<Box<dyn ProviderRegistryStoreLike>> {
    let names = std::collections::BTreeSet::from([
        OPENAI_PROVIDER_NAME.to_owned(),
        ANTHROPIC_PROVIDER_NAME.to_owned(),
        HAIDER_CODE_PROVIDER_NAME.to_owned(),
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
    ]);
    let source = Arc::new(CachedProviderModelSource::default());
    for provider in &names {
        source.replace(
            provider.clone(),
            ProviderInventory::Configured {
                models: [saved_account_model(provider)]
                    .into_iter()
                    .map(|slug| DiscoveredModel {
                        slug: slug.into(),
                        display_name: slug.into(),
                        context_window: Some(32768),
                        max_output_tokens: Some(8192),
                        description: None,
                        default_effort: None,
                        supported_efforts: Vec::new(),
                        visible: true,
                        priority: None,
                        use_responses_lite: (provider == OPENAI_OAUTH_PROVIDER_NAME)
                            .then_some(true),
                        extensions: None,
                    })
                    .collect(),
            },
        );
    }
    let store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    ProviderRegistry::new(
        store,
        initial_provider_profiles(&names, "fake-model"),
        source,
    )
    .expect("complete saved-account fixture registry")
}

// Saved account record consistency checks adapted from the review diagnostic. Synthetic accounts only.
struct SavedAccountPlanObserver {
    service: Arc<crate::usage_report::UsageReportService>,
    store: SqliteStoreHandle,
    changes: tokio::sync::watch::Sender<u64>,
    publications: StdMutex<Vec<haider_protocol::usage::HaiderCodePlanOutcomeV1>>,
    published: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl crate::haider_code_plan::PlanInterestSource for SavedAccountPlanObserver {
    async fn recipients(&self) -> Vec<String> {
        vec!["astra-r3-synthetic-client".into()]
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn publish(
        &self,
        _: &[String],
        _: CredentialAlias,
        outcome: haider_protocol::usage::HaiderCodePlanOutcomeV1,
    ) {
        match &outcome {
            haider_protocol::usage::HaiderCodePlanOutcomeV1::Available { snapshot } => {
                assert_eq!(snapshot.plan.as_deref(), Some("B-plan"));
                assert_eq!(snapshot.usage_credits_usd, Some(7.0));
            }
            other => panic!("expected B's synthetic plan: {other:?}"),
        }
        self.publications
            .lock()
            .expect("publication lock")
            .push(outcome);
        self.published.notify_one();
    }
    async fn meter_identity(
        &self,
        descriptor: &CredentialDescriptor,
    ) -> Option<haider_core::UsageMeterAccount> {
        self.service
            .current_identity(&descriptor.provider, &descriptor.alias)
            .await
            .filter(|id| id.matches_descriptor(descriptor))
    }
    async fn capture(
        &self,
        alias: CredentialAlias,
        snapshot: haider_protocol::usage::HaiderCodePlanSnapshotV1,
        meter: crate::haider_code_plan::PlanMeterValues,
        identity: Option<haider_core::UsageMeterAccount>,
    ) {
        if let Some(identity) = identity {
            self.service
                .capture_haider_code_plan_for_account(&self.store, alias, snapshot, meter, identity)
                .await
                .expect("production capture");
        }
    }
    async fn clear(&self, alias: &CredentialAlias) {
        self.service.clear_haider_code_plan_status(alias).await;
    }
}
struct SavedAccountPlanHttp;
#[async_trait::async_trait]
impl crate::haider_code_plan::HaiderCodePlanHttp for SavedAccountPlanHttp {
    async fn get_account(
        &self,
        credential: &SecretHandle,
    ) -> crate::haider_code_plan::PlanFetchOutcome {
        assert_eq!(
            credential.expose_secret(),
            b"ASTRA_SYNTHETIC_REPLACEMENT",
            "production broker resolves B"
        );
        crate::haider_code_plan::classify_account_response(200, br#"{"plan":"B-plan","weekly_allowance":{"percent_remaining":77,"state":"ok"},"usage_credits_usd":7,"auto_topup_enabled":false}"#)
    }
}
#[tokio::test]
async fn saved_account_receipt_wait_and_plan_consistency_matrix() {
    let mut failures = saved_account_receipt_wait_and_plan_boundary(true).await;
    failures.extend(saved_account_receipt_wait_and_plan_boundary(false).await);
    assert!(
        failures.is_empty(),
        "pending intake crossed quota publication/wake identity: {failures:?}"
    );
}
async fn saved_account_receipt_wait_and_plan_boundary(with_receipt: bool) -> Vec<String> {
    use crate::haider_code_plan::PlanMeterValues;
    use crate::usage_report::{ReqwestUsageMeterHttp, UsageMeterHttp, UsageReportService};
    use haider_core::UsageLimitMeter;
    use haider_protocol::usage::{HaiderCodePlanSnapshotV1, HaiderCodeWeeklyAllowanceV1};
    struct SyntheticSuccess {
        lock_path: Option<std::path::PathBuf>,
        writer: StdMutex<Option<rusqlite::Connection>>,
    }
    #[async_trait::async_trait]
    impl CredentialValidator for SyntheticSuccess {
        fn supports(&self, provider: &str) -> bool {
            provider == "haider-code"
        }
        async fn validate(
            &self,
            _: &str,
            _: &str,
            secret: &[u8],
            _: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            assert_eq!(secret, b"ASTRA_SYNTHETIC_REPLACEMENT");
            if let Some(path) = &self.lock_path {
                let connection =
                    rusqlite::Connection::open(path).expect("independent synthetic writer");
                connection
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("real SQLite write contention after receipt claim");
                *self.writer.lock().expect("owned writer") = Some(connection);
            }
            Ok(ValidatedIdentity {
                identity: "haider code api key".into(),
            })
        }
    }
    let mut publication_mismatches = Vec::new();
    let mut inherited = Vec::new();
    for fail_receipt in [false, true] {
        for credits in [0.0, 5.0] {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let alias = CredentialAlias::new("astra-held-rekey");
            let mut accounts =
                AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                    .expect("real synthetic descriptor file store");
            accounts
                .add(CredentialDescriptor {
                    credential_digest: None,
                    incarnation: 0,
                    alias: alias.clone(),
                    provider: "haider-code".into(),
                    base_url: None,
                    auth_method: AuthMethod::ApiKey,
                    identity: "haider code api key".into(),
                    status: CredentialStatus::Ok,
                    active: true,
                    label: None,
                    account_identity: Some(api_key_identity(
                        "haider-code",
                        b"ASTRA_SYNTHETIC_ORIGINAL",
                    )),
                    created_at_ms: None,
                })
                .expect("seed synthetic account A");
            let original = accounts.get(&alias).expect("original").clone();
            let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
            let vault = MemoryVault::new();
            vault
                .put(&alias, b"ASTRA_SYNTHETIC_ORIGINAL")
                .expect("seed synthetic vault");
            if with_receipt {
                store
                    .account_add_claim_receipt(
                        "astra-initial".into(),
                        "astra-initial".into(),
                        serde_json::json!({"alias":alias,"provider":"haider-code"}).to_string(),
                    )
                    .await
                    .expect("claim initial");
                store
                    .finalize_account_add_receipt(
                        "astra-initial".into(),
                        haider_store::AccountAddReceiptResponse {
                            descriptor: original.clone(),
                        },
                    )
                    .await
                    .expect("commit initial");
            }
            let now = 1_777_075_200_000;
            let meter = Arc::new(
                UsageReportService::with_clock(
                    snapshot.clone(),
                    None,
                    Arc::new(ReqwestUsageMeterHttp::new()) as Arc<dyn UsageMeterHttp>,
                    Box::new(move || now),
                )
                .with_account_store(store.clone()),
            );
            let _original_quota = resolved_quota_account(&store, &original)
                .await
                .expect("original quota identity");
            meter
                .capture_haider_code_plan_status(
                    &store,
                    alias.clone(),
                    HaiderCodePlanSnapshotV1 {
                        plan: Some("go".into()),
                        plan_label: None,
                        weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
                            percent_remaining: Some(0.0),
                            state: None,
                            resets_at_ms: Some(now + 300_000),
                            grace_until_ms: None,
                        }),
                        usage_credits_usd: Some(credits),
                        auto_topup_enabled: Some(false),
                        hold: None,
                        models_live: None,
                        refresh_after_s: None,
                        cached: Some(false),
                    },
                    PlanMeterValues::default(),
                )
                .await
                .expect("capture A plan without any network request");
            assert_eq!(
                meter.overage_funded("haider-code", &alias).await,
                credits > 0.0
            );
            assert_eq!(
                meter
                    .cached_limit(
                        "haider-code",
                        &alias,
                        "weekly",
                        saved_account_model("haider-code")
                    )
                    .await
                    .is_some(),
                credits == 0.0
            );
            let validator = SyntheticSuccess {
                lock_path: fail_receipt.then(|| dir.path().join("store.sqlite")),
                writer: StdMutex::new(None),
            };
            let mut providers = saved_account_provider_registry();
            let management = ManagementSnapshot::new(
                store
                    .account_incarnation_revision(&alias)
                    .await
                    .expect("initial revision")
                    .unwrap_or(0),
                accounts.list().to_vec(),
                catalog_summaries(&accounts, &providers),
            );
            let refresh_fences = RefreshFenceRegistry::default();
            let mut pending = HashMap::new();
            let mut discoveries = AutomaticCatalogDiscoveryQueue::new(false);
            let (sink, mut frames) = channel_sink();
            handle_login(
                &refresh_fences,
                &store,
                &mut accounts,
                &vault,
                &validator,
                &snapshot,
                Some(&management),
                &mut providers,
                "astra-synthetic",
                saved_account_model("haider-code"),
                &mut pending,
                &mut discoveries,
                &HashSet::new(),
                LoginJob {
                    command_id: "astra-replacement".into(),
                    provider: "haider-code".into(),
                    display_alias: Some(alias.as_str().into()),
                    validation_model: Some(saved_account_model("haider-code").into()),
                    replace_existing: true,
                    secret: Some(Zeroizing::new(b"ASTRA_SYNTHETIC_REPLACEMENT".to_vec())),
                    route: LoginRoute {
                        request_id: RequestId::new("astra-replacement"),
                        sink,
                    },
                },
            )
            .await;
            let response = tokio::time::timeout(Duration::from_secs(2), frames.recv())
                .await
                .expect("response deadline")
                .expect("response");
            if fail_receipt {
                assert_eq!(expect_error(response).0, ERROR_CODE_PROVIDER_ERROR);
            } else {
                assert!(matches!(
                    response,
                    WireFrame::Response {
                        body: ResponseBody::AccountLoginApi { .. },
                        ..
                    }
                ));
            }
            if fail_receipt {
                let writer = validator
                    .writer
                    .lock()
                    .expect("owned writer")
                    .take()
                    .expect("contention existed");
                writer
                    .execute_batch("ROLLBACK")
                    .expect("release only our synthetic write transaction");
                assert!(
                    store.profile_fault().is_none(),
                    "StoreLocked is transient and does not latch the profile fault fence"
                );
                println!("ACCOUNT_SWITCH real_sqlite_contention_released=true profile_fault=false");
            }
            assert_eq!(
                vault
                    .resolve(&alias)
                    .expect("resolved credential")
                    .expose_secret(),
                b"ASTRA_SYNTHETIC_REPLACEMENT"
            );
            if fail_receipt {
                assert_eq!(
                    snapshot.lock().expect("failed replacement publication")[0],
                    original,
                    "failed API-key replacement preserves its predecessor until resolution"
                );
            }
            let resolved = resolve_account(
                &store,
                &mut accounts,
                &vault,
                &snapshot,
                None,
                &mut providers,
                &mut discoveries,
                "haider-code",
                None,
                None,
            )
            .await
            .expect("resolve actual account after login response");
            assert_eq!(resolved.descriptor.identity, "haider code api key");
            assert_eq!(
                resolved.quota_account.is_none(),
                fail_receipt,
                "the production resolver fences pending intake metadata"
            );
            let snapshot_is_a =
                snapshot.lock().expect("snapshot")[0].account_identity == original.account_identity;
            assert!(
                !snapshot_is_a,
                "execution snapshot publishes B before finalization; management remains committed separately"
            );
            let persisted =
                AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                    .expect("reload actual descriptor file after replacement");
            assert_eq!(
                persisted.get(&alias).expect("persisted B").account_identity,
                resolved.descriptor.account_identity,
                "the executable B descriptor was actually saved to disk"
            );
            assert_ne!(
                resolved.descriptor.account_identity,
                original.account_identity
            );
            println!("ACCOUNT_SWITCH descriptor_file_is_B=true");
            let funded = meter.overage_funded("haider-code", &alias).await;
            let limit = meter
                .cached_limit(
                    "haider-code",
                    &alias,
                    "weekly",
                    saved_account_model("haider-code"),
                )
                .await;
            println!(
                "ACCOUNT_SWITCH with_receipt={with_receipt} fail_receipt={fail_receipt} credits={credits} credential_is_B=true snapshot_is_A={} funded={funded} cached_limit={}",
                snapshot_is_a,
                limit.is_some()
            );
            if !fail_receipt {
                assert!(
                    !funded && limit.is_none(),
                    "successful replacement negative control"
                );
            }
            if funded || limit.is_some() {
                inherited.push((fail_receipt, credits, funded, limit.is_some()));
            }
            if fail_receipt {
                assert!(
                    store.account_incarnation_revision(&alias).await.is_ok(),
                    "receipt failure did not prevent metadata reads"
                );
            }
            // Verify the actual usage-report row before exercising the dedicated plan poller.
            let report = meter.report(&store).await.expect("production usage report");
            assert_eq!(report.accounts.len(), 1);
            assert_eq!(report.accounts[0].alias, alias);
            assert!(matches!(
                report.accounts[0].meter,
                haider_protocol::usage::AccountMeterStateV1::LocalOnly
            ));
            assert!(
                report.accounts[0].plan.is_none(),
                "A's plan must be absent from B's usage row"
            );
            // The next request after failed finalization must still respect a typed future quota.
            // Exercise the real account actor, broker and factory park/resume methods.
            let vault = Arc::new(vault);
            let mut actor = start_account_actor(AccountActorConfig {
                store: store.clone(),
                accounts,
                vault: vault.clone() as Arc<dyn Vault>,
                validator: Arc::new(ProviderCredentialValidator),
                snapshot: snapshot.clone(),
                management: Some(management.clone()),
                device_discovery: DeviceDiscoverySnapshot::new(true),
                profile_id: "astra-r3-synthetic".into(),
                default_model: saved_account_model("haider-code").into(),
                providers,
                provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                reserved_aliases: HashSet::new(),
                refresh_fences: RefreshFenceRegistry::default(),
                source_registry: empty_source_registry(),
                source_snapshot: empty_source_snapshot(),
            });
            let broker = CredentialBroker::new(
                vault.clone() as Arc<dyn Vault>,
                OAuthProviderCatalog::default(),
                snapshot.clone(),
                actor.commands(),
            )
            .expect("production API credential broker");
            let wait_provider = Arc::new(haider_provider::FakeProvider::new(vec![
                haider_provider::FakeStep::ReplayHttpError {
                    family: "openai".into(), status: 429,
                    body: serde_json::json!({"error":{"code":"usage_limit_reached","resets_in_seconds":300}}).to_string(),
                },
                haider_provider::FakeStep::EmitText { text: "resumed after committed repair".into() },
                haider_provider::FakeStep::Finish { reason: haider_protocol::provider::FinishReason::EndTurn },
            ]));
            let factory = AccountsProviderFactory::with_broker_and_management(
                snapshot.clone(),
                management.clone(),
                VaultProvision::Available(vault as Arc<dyn Vault>),
                Arc::new(SavedAccountWaitProviderBuilder(wait_provider.clone())),
                broker.clone(),
            );
            let mut metadata =
                enterprise_metadata("haider-code", saved_account_model("haider-code"));
            let request_quota = factory
                .quota_account(&metadata)
                .await
                .expect("current request quota context");
            assert_eq!(request_quota.is_none(), fail_receipt);
            for known_reset in [true, false] {
                let rejected_limit = haider_provider::UsageLimitInfo {
                    window: "weekly".into(),
                    resets_at_ms: known_reset.then(|| unix_ms_after(Duration::from_secs(300))),
                    source: haider_provider::UsageLimitSource::BodyTyped,
                    credit_offer: false,
                };
                let health_at_park = factory
                    .record_usage_park(alias.as_str(), &rejected_limit, request_quota.as_ref())
                    .await
                    .expect("production quota park health write");
                for pinned in [false, true] {
                    metadata.account_alias = pinned.then(|| alias.as_str().to_owned());
                    let cause = factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&rejected_limit),
                            request_quota.as_ref(),
                            health_at_park.as_ref(),
                        )
                        .await;
                    let status_ok =
                        snapshot.lock().expect("snapshot")[0].status == CredentialStatus::Ok;
                    println!(
                        "ACCOUNT_WAIT_DECISION with_receipt={with_receipt} fail_receipt={fail_receipt} original_credits={credits} pinned={pinned} known_reset={known_reset} request_quota_present={} health_still_ok={status_ok} early_resume={cause:?}",
                        request_quota.is_some()
                    );
                    if fail_receipt && cause.is_some() {
                        publication_mismatches.push(format!("EARLY_QUOTA_RESUME receipt={with_receipt}, credits={credits}, pinned={pinned}, known_reset={known_reset}, cause={cause:?}"));
                    }
                    if !fail_receipt {
                        assert!(
                            cause.is_none(),
                            "committed control honors its future quota/reprobe deadline"
                        );
                    }
                }
            }
            let observer = Arc::new(SavedAccountPlanObserver {
                service: meter.clone(),
                store: store.clone(),
                changes: tokio::sync::watch::channel(0).0,
                publications: StdMutex::new(Vec::new()),
                published: tokio::sync::Notify::new(),
            });
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(crate::haider_code_plan::run_plan_poller(
                Arc::new(management.clone()),
                Arc::new(broker),
                observer.clone(),
                Arc::new(SavedAccountPlanHttp),
                stopped,
            ));
            let _ = tokio::time::timeout(
                Duration::from_secs(if fail_receipt { 1 } else { 30 }),
                observer.published.notified(),
            )
            .await;
            stop.send_replace(true);
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("poller stops")
                .expect("poller completed");
            let published = observer.publications.lock().expect("publications").clone();
            let management_view = management.read().expect("production management view");
            let displayed_is_a =
                management_view.descriptors[0].account_identity == original.account_identity;
            assert_eq!(
                displayed_is_a, fail_receipt,
                "management only publishes committed intakes"
            );
            assert!(!meter.overage_funded("haider-code", &alias).await || !fail_receipt);
            println!(
                "ACCOUNT_PLAN_DECISION with_receipt={with_receipt} fail_receipt={fail_receipt} original_credits={credits} displayed_is_A={displayed_is_a} published_B_plans={} quota_context_present={} usage_report_has_old_plan=false",
                published.len(),
                resolved.quota_account.is_some()
            );
            if fail_receipt && !published.is_empty() {
                publication_mismatches.push(format!("receipt={with_receipt}, original_credits={credits}, B_plans_under_committed_A={}", published.len()));
            }
            if !fail_receipt {
                assert_eq!(
                    published.len(),
                    1,
                    "committed B control publishes its own plan"
                );
            }
            if fail_receipt && publication_mismatches.is_empty() {
                crate::worker::worker_limit_wait_tests::exercise_saved_account_wait(
                    Arc::new(factory),
                    wait_provider,
                    "haider-code",
                    saved_account_model("haider-code"),
                    (credits > 0.0).then(|| {
                        (
                            store.clone(),
                            "astra-replacement".to_owned(),
                            resolved.descriptor.clone(),
                        )
                    }),
                )
                .await;
            }
            actor.shutdown().await;
            store.close().await.expect("close synthetic store");
        }
    }
    assert!(
        inherited.is_empty(),
        "replacement credential inherited original account's held plan: {inherited:?}"
    );
    publication_mismatches
}

#[tokio::test]
async fn saved_account_wait_preserves_alternate_selection_and_committed_repair() {
    for provider in ["openai", "anthropic", "haider-code"] {
        for alternate in [false, true] {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let alias = CredentialAlias::new("saved-B");
            let mut accounts =
                AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                    .expect("accounts");
            let descriptor = CredentialDescriptor {
                credential_digest: None,
                incarnation: 0,
                alias: alias.clone(),
                provider: provider.into(),
                base_url: None,
                auth_method: AuthMethod::ApiKey,
                identity: "saved B".into(),
                status: CredentialStatus::Ok,
                active: true,
                label: None,
                account_identity: None,
                created_at_ms: Some(2),
            };
            accounts
                .add(descriptor.clone())
                .expect("first admission of B");
            let vault = Arc::new(MemoryVault::new());
            vault.put(&alias, b"synthetic-B").expect("B credential");
            if alternate {
                let mut other = descriptor.clone();
                other.alias = CredentialAlias::new("healthy-C");
                other.active = false;
                accounts.add(other.clone()).expect("C");
                vault
                    .put(&other.alias, b"synthetic-C")
                    .expect("C credential");
            }
            store
                .account_add_claim_receipt(
                    "save-B".into(),
                    "save-B".into(),
                    serde_json::json!({"alias":alias,"provider":provider}).to_string(),
                )
                .await
                .expect("pending saved account record");
            let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
            let providers = saved_account_provider_registry();
            let management = ManagementSnapshot::new(
                0,
                snapshot
                    .lock()
                    .expect("snapshot")
                    .iter()
                    .filter(|row| row.alias != alias)
                    .cloned()
                    .collect(),
                catalog_summaries(&accounts, &providers),
            );
            let mut actor = start_account_actor(AccountActorConfig {
                store: store.clone(),
                accounts,
                vault: vault.clone(),
                validator: Arc::new(ProviderCredentialValidator),
                snapshot: snapshot.clone(),
                management: Some(management.clone()),
                device_discovery: DeviceDiscoverySnapshot::new(true),
                profile_id: "saved-account-consistency".into(),
                default_model: saved_account_model(provider).into(),
                providers,
                provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                reserved_aliases: HashSet::new(),
                refresh_fences: RefreshFenceRegistry::default(),
                source_registry: empty_source_registry(),
                source_snapshot: empty_source_snapshot(),
            });
            let broker = CredentialBroker::new(
                vault.clone(),
                OAuthProviderCatalog::default(),
                snapshot.clone(),
                actor.commands(),
            )
            .expect("broker");
            let factory = AccountsProviderFactory::with_broker_and_management(
                snapshot.clone(),
                management.clone(),
                VaultProvision::Available(vault),
                TuningRecordingBuilder::new(),
                broker,
            );
            let metadata = enterprise_metadata(provider, saved_account_model(provider));
            let limit = haider_provider::UsageLimitInfo {
                window: "weekly".into(),
                resets_at_ms: Some(unix_ms_after(Duration::from_secs(300))),
                source: haider_provider::UsageLimitSource::BodyTyped,
                credit_offer: false,
            };
            let mut older = descriptor.clone();
            older.created_at_ms = Some(1);
            older.identity = "older A".into();
            let older = haider_core::UsageMeterAccount {
                descriptor: older,
                revision: Some(1),
            };
            factory
                .record_usage_park(alias.as_str(), &limit, Some(&older))
                .await
                .expect("older in-flight A cannot update B");
            assert_eq!(
                snapshot
                    .lock()
                    .expect("snapshot")
                    .iter()
                    .find(|row| row.alias == alias)
                    .expect("saved account B")
                    .status,
                CredentialStatus::Ok
            );
            let current = factory
                .quota_account(&metadata)
                .await
                .expect("current account");
            assert!(current.is_none());
            assert!(
                haider_core::UsageMeterAccount::context_changed(Some(&older), current.as_ref()),
                "one rebind from A is legitimate"
            );
            assert!(!haider_core::UsageMeterAccount::same_context(None, None));
            assert!(!haider_core::UsageMeterAccount::context_changed(None, None));
            factory
                .record_usage_park(alias.as_str(), &limit, None)
                .await
                .expect("B wait");
            let cause = factory
                .parked_account_resume_cause(&metadata, alias.as_str(), Some(&limit), None, None)
                .await;
            assert_eq!(
                cause,
                alternate.then_some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
            );
            for pin_origin in [false, true] {
                let mut pinned = metadata.clone();
                pinned.account_alias = (!pin_origin).then(|| alias.as_str().to_owned());
                pinned.provider_base_url = pin_origin.then(|| "http://127.0.0.1:9/v1".to_owned());
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &pinned,
                            alias.as_str(),
                            Some(&limit),
                            None,
                            None
                        )
                        .await,
                    None,
                    "explicit account/provider selection keeps the same unconfirmed account waiting"
                );
            }
            if alternate {
                // A healthy alternate discovered while waiting must be selected,
                // even though B's refused health update left it Ok.
                let resolved = factory
                    .resolve_for_usage_resume(
                        &metadata,
                        crate::worker::WebCapabilityDegrade::default(),
                        alias.as_str(),
                        &limit,
                    )
                    .await
                    .expect("alternate C is reachable");
                assert_eq!(resolved.account_alias.as_deref(), Some("healthy-C"));
                assert_eq!(
                    resolved.initial_rotation.expect("journal rotation").to,
                    CredentialAlias::new("healthy-C")
                );
                assert_eq!(
                    snapshot
                        .lock()
                        .expect("snapshot")
                        .iter()
                        .find(|row| row.alias == alias)
                        .expect("saved account B")
                        .status,
                    CredentialStatus::Ok,
                    "B was not assigned unconfirmed usage health"
                );
                assert!(
                    !management
                        .read()
                        .expect("committed view")
                        .descriptors
                        .iter()
                        .any(|row| row.alias == alias),
                    "alternate selection must not publish the pending account save"
                );
                let current_c = factory
                    .quota_account(&metadata)
                    .await
                    .expect("C context")
                    .expect("confirmed C");
                let error = factory
                    .resolve_account_for_attempt(
                        provider,
                        Some(saved_account_model(provider)),
                        (
                            CredentialAlias::new("healthy-C"),
                            RotationTrigger::RateLimit {
                                until_ms: limit.resets_at_ms.expect("known reset"),
                                window: Some(limit.window.clone()),
                                reset_unknown: false,
                            },
                        ),
                        Some(current_c.clone()),
                    )
                    .await
                    .expect_err("unconfirmed B is not a healthy alternate for C");
                assert_eq!(error.code, ErrorCode::CredentialLimited);
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            "healthy-C",
                            Some(&limit),
                            Some(&current_c),
                            None
                        )
                        .await,
                    None
                );
            } else {
                store
                    .finalize_account_add_receipt(
                        "save-B".into(),
                        AccountAddReceiptResponse { descriptor },
                    )
                    .await
                    .expect("later committed repair");
                let repaired = factory
                    .quota_account(&metadata)
                    .await
                    .expect("repaired")
                    .expect("whole context");
                assert!(haider_core::UsageMeterAccount::context_changed(
                    None,
                    Some(&repaired)
                ));
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&limit),
                            Some(&repaired),
                            None
                        )
                        .await,
                    Some(haider_protocol::state::RunResumeCauseV1::Reset)
                );
                // Simulate an unavailable authority read without changing health.
                store.clone().close().await.expect("close authority store");
                let absent = factory
                    .quota_account(&metadata)
                    .await
                    .expect("read error maps to absence");
                assert!(absent.is_none());
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&limit),
                            absent.as_ref(),
                            None
                        )
                        .await,
                    None
                );
            }
            actor.shutdown().await;
            if alternate {
                store.close().await.expect("close");
            }
        }
    }
    // All provider names use this same local wait decision, including OAuth
    // and cloud routes. These checks do not resolve credentials or transport.
    for provider in haider_provider::BUILTIN_PROVIDER_NAMES {
        for auth_method in [AuthMethod::ApiKey, AuthMethod::OAuth] {
            let descriptor = CredentialDescriptor {
                credential_digest: None,
                incarnation: 0,
                alias: CredentialAlias::new("saved-account"),
                provider: provider.into(),
                base_url: None,
                auth_method,
                identity: "synthetic account".into(),
                status: CredentialStatus::Ok,
                active: true,
                label: None,
                account_identity: None,
                created_at_ms: None,
            };
            let factory = AccountsProviderFactory::new(
                Arc::new(StdMutex::new(vec![descriptor.clone()])),
                VaultProvision::Available(Arc::new(MemoryVault::new())),
                TuningRecordingBuilder::new(),
            );
            let metadata = enterprise_metadata(provider, saved_account_model(provider));
            assert_eq!(
                factory
                    .parked_account_resume_cause(
                        &metadata,
                        descriptor.alias.as_str(),
                        None,
                        None,
                        None
                    )
                    .await,
                None,
                "an absent usage context cannot confirm repair for {provider}/{auth_method:?}"
            );
            let legacy = haider_core::UsageMeterAccount {
                descriptor: descriptor.clone(),
                revision: None,
            };
            assert_eq!(
                factory
                    .parked_account_resume_cause(
                        &metadata,
                        descriptor.alias.as_str(),
                        None,
                        Some(&legacy),
                        None
                    )
                    .await,
                Some(haider_protocol::state::RunResumeCauseV1::Reset),
                "a whole legacy context remains valid for {provider}/{auth_method:?}"
            );
            for (previous, expected) in [
                (CredentialStatus::Ok, None),
                (
                    CredentialStatus::Limited {
                        until_ms: u64::MAX,
                        window: Some("weekly".into()),
                        reset_unknown: false,
                        additional_windows: vec![],
                    },
                    Some(haider_protocol::state::RunResumeCauseV1::Reset),
                ),
            ] {
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            descriptor.alias.as_str(),
                            None,
                            Some(&legacy),
                            Some(&previous),
                        )
                        .await,
                    expected,
                    "unchanged health after a refused update waits; a later repair resumes"
                );
            }
            let mut metadata = metadata;
            metadata.model = "claude-sonnet-4".into();
            let parked_limit = haider_provider::UsageLimitInfo {
                window: "weekly".into(),
                resets_at_ms: Some(unix_ms_after(Duration::from_secs(300))),
                source: haider_provider::UsageLimitSource::BodyTyped,
                credit_offer: false,
            };
            factory.snapshot.lock().expect("snapshot")[0].status = CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: Some("weekly_opus".into()),
                reset_unknown: false,
                additional_windows: vec![],
            };
            for (previous, expected) in [
                (CredentialStatus::Ok, None),
                (
                    CredentialStatus::Limited {
                        until_ms: parked_limit.resets_at_ms.expect("known reset"),
                        window: Some("weekly".into()),
                        reset_unknown: false,
                        additional_windows: vec![],
                    },
                    Some(haider_protocol::state::RunResumeCauseV1::Reset),
                ),
            ] {
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            descriptor.alias.as_str(),
                            Some(&parked_limit),
                            Some(&legacy),
                            Some(&previous),
                        )
                        .await,
                    expected,
                    "another model's usage update does not repair a refused wait; clearing an applied window does"
                );
            }
            println!(
                "ACCOUNT_PROVIDER_WAIT provider={provider} auth_method={auth_method:?} absent_wait=true whole_legacy_repair=true"
            );
        }
    }
}

struct SavedAccountWaitProviderBuilder(Arc<haider_provider::FakeProvider>);
impl AccountProviderBuilder for SavedAccountWaitProviderBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        haider_provider::BUILTIN_PROVIDER_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
    fn build(
        &self,
        _: &str,
        _: SecretHandle,
        _: &str,
        _: &CredentialAlias,
    ) -> Result<Arc<dyn haider_provider::Provider>, HaiderError> {
        Ok(self.0.clone())
    }
}

struct SavedAlternateCatalogDiscoverer;

#[async_trait::async_trait]
impl ProviderModelDiscoverer for SavedAlternateCatalogDiscoverer {
    async fn discover(
        &self,
        _: CatalogSource,
        _: CatalogDestination,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        Ok(DiscoveredCatalog {
            models: vec![DiscoveredModel {
                slug: saved_account_model(OPENAI_OAUTH_PROVIDER_NAME).into(),
                display_name: "synthetic confirmed alternate".into(),
                context_window: Some(32768),
                max_output_tokens: Some(8192),
                description: None,
                default_effort: None,
                supported_efforts: Vec::new(),
                visible: true,
                priority: None,
                use_responses_lite: Some(true),
                extensions: None,
            }],
            etag: None,
        })
    }
}

#[tokio::test]
async fn saved_account_confirmed_alternate_matrix() {
    use crate::worker::ProviderFactory as _;
    let mut failures = Vec::new();
    for provider in [
        "openai",
        "anthropic",
        "haider-code",
        OPENAI_OAUTH_PROVIDER_NAME,
    ] {
        for alternate_receipt in ["legacy", "new", "repaired"] {
            for receipt in ["pending", "legacy", "committed"] {
                for known_reset in [false, true] {
                    let dir = test_store_dir();
                    let store = open_store(dir.path()).await;
                    let alias = CredentialAlias::new("waiting-B");
                    let mut accounts = AccountStore::new(
                        Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>
                    )
                    .expect("fixture accounts");
                    let descriptor = CredentialDescriptor {
                        credential_digest: None,
                        incarnation: 0,
                        alias: alias.clone(),
                        provider: provider.into(),
                        base_url: None,
                        auth_method: if provider == OPENAI_OAUTH_PROVIDER_NAME {
                            AuthMethod::OAuth
                        } else {
                            AuthMethod::ApiKey
                        },
                        identity: "synthetic B".into(),
                        status: CredentialStatus::Ok,
                        active: true,
                        label: None,
                        account_identity: None,
                        created_at_ms: Some(2),
                    };
                    accounts.add(descriptor.clone()).expect("B");
                    let mut other = descriptor.clone();
                    other.alias = CredentialAlias::new("healthy-C");
                    other.active = false;
                    accounts.add(other.clone()).expect("C");
                    let vault = Arc::new(MemoryVault::new());
                    for descriptor in [&descriptor, &other] {
                        let value = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                            let registration = crate::oauth::SANCTIONED_PROVIDER_REGISTRATIONS
                                .iter()
                                .find(|registration| registration.provider_id == provider)
                                .expect("registration");
                            haider_accounts::OAuthTokenBundleV1::new(
                                provider.into(),
                                registration.issuer.into(),
                                registration.audience.into(),
                                registration.resource.map(str::to_owned),
                                "Bearer".into(),
                                Zeroizing::new(b"synthetic-access".to_vec()),
                                None,
                                u64::MAX,
                                None,
                                registration
                                    .scopes
                                    .iter()
                                    .map(|scope| (*scope).to_owned())
                                    .collect(),
                                haider_accounts::OAuthIdentityV1 {
                                    subject_hash: format!("synthetic-{}", descriptor.alias),
                                    display_identity: descriptor.identity.clone(),
                                },
                                1,
                            )
                            .expect("synthetic bundle")
                            .encode()
                            .expect("encode")
                        } else {
                            Zeroizing::new(b"synthetic-account-value".to_vec())
                        };
                        vault
                            .put(&descriptor.alias, &value)
                            .expect("synthetic value");
                    }
                    if alternate_receipt != "legacy" {
                        store
                            .account_add_claim_receipt(
                                "save-C".into(),
                                "save-C".into(),
                                serde_json::json!({"alias":other.alias,"provider":provider})
                                    .to_string(),
                            )
                            .await
                            .expect("pending alternate save");
                    }
                    if receipt != "legacy" {
                        store
                            .account_add_claim_receipt(
                                "save-B".into(),
                                "save-B".into(),
                                serde_json::json!({"alias":alias,"provider":provider}).to_string(),
                            )
                            .await
                            .expect("save record");
                        if receipt == "committed" {
                            store
                                .finalize_account_add_receipt(
                                    "save-B".into(),
                                    AccountAddReceiptResponse {
                                        descriptor: descriptor.clone(),
                                    },
                                )
                                .await
                                .expect("confirmed B");
                        }
                    }
                    let snapshot: AccountsSnapshot =
                        Arc::new(StdMutex::new(accounts.list().to_vec()));
                    let providers = saved_account_provider_registry();
                    let management = ManagementSnapshot::new(
                        0,
                        accounts.list().to_vec(),
                        catalog_summaries(&accounts, &providers),
                    );
                    let actor_config = AccountActorConfig {
                        store: store.clone(),
                        accounts,
                        vault: vault.clone(),
                        validator: Arc::new(ProviderCredentialValidator),
                        snapshot: snapshot.clone(),
                        management: Some(management.clone()),
                        device_discovery: DeviceDiscoverySnapshot::new(true),
                        profile_id: "astra-r4-alternate".into(),
                        default_model: saved_account_model(provider).into(),
                        providers,
                        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                        reserved_aliases: HashSet::new(),
                        refresh_fences: RefreshFenceRegistry::default(),
                        source_registry: empty_source_registry(),
                        source_snapshot: empty_source_snapshot(),
                    };
                    let mut actor = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        let broker_vault = vault.clone();
                        let broker_snapshot = snapshot.clone();
                        start_account_actor_with_services(
                            actor_config,
                            |commands| {
                                CredentialBroker::new(
                                    broker_vault,
                                    OAuthProviderCatalog::default(),
                                    broker_snapshot,
                                    commands,
                                )
                            },
                            Arc::new(SavedAlternateCatalogDiscoverer),
                            Arc::new(super::accounts_tests::UnreachableGcloud),
                            Arc::new(PlatformClaudeNativeCredentialStore::default()),
                        )
                        .expect("synthetic catalog services")
                        .0
                    } else {
                        start_account_actor(actor_config)
                    };
                    if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        // Publish through the real actor, with a fake discoverer.
                        // C's catalog exists before its delayed account-save confirmation.
                        let (done, published) = tokio::sync::oneshot::channel();
                        actor
                            .commands()
                            .send(AccountCommand::RefreshProviderModels {
                                provider: provider.into(),
                                account_alias: Some(other.alias.clone()),
                                completed: ProviderModelsRefreshCompletion::internal(done),
                            })
                            .await
                            .expect("synthetic C refresh");
                        let summary = published
                            .await
                            .expect("catalog publication")
                            .expect("owned C catalog");
                        assert!(
                            summary
                                .model_details
                                .iter()
                                .any(|model| model.name == saved_account_model(provider)
                                    && model.max_output_tokens == Some(8192)
                                    && model.context_window == Some(32768))
                        );
                    }
                    let broker = CredentialBroker::new(
                        vault.clone(),
                        OAuthProviderCatalog::default(),
                        snapshot.clone(),
                        actor.commands(),
                    )
                    .expect("broker");
                    let wait_provider = Arc::new(haider_provider::FakeProvider::new(vec![
                        haider_provider::FakeStep::EmitText {
                            text: "confirmed alternate resumed".into(),
                        },
                        haider_provider::FakeStep::Finish {
                            reason: haider_protocol::provider::FinishReason::EndTurn,
                        },
                    ]));
                    let factory = AccountsProviderFactory::with_broker_and_management(
                        snapshot.clone(),
                        management.clone(),
                        VaultProvision::Available(vault.clone()),
                        Arc::new(SavedAccountWaitProviderBuilder(wait_provider.clone())),
                        broker,
                    );
                    let metadata = enterprise_metadata(provider, saved_account_model(provider));
                    let limit = haider_provider::UsageLimitInfo {
                        window: "weekly".into(),
                        resets_at_ms: known_reset.then(|| unix_ms_after(Duration::from_secs(300))),
                        source: haider_provider::UsageLimitSource::BodyTyped,
                        credit_offer: false,
                    };
                    let context = factory
                        .quota_account(&metadata)
                        .await
                        .expect("context read");
                    assert_eq!(context.is_some(), receipt != "pending");
                    let health = factory
                        .record_usage_park(alias.as_str(), &limit, context.as_ref())
                        .await
                        .expect("record wait");
                    for explicit in ["account", "endpoint"] {
                        let mut pinned = metadata.clone();
                        if explicit == "account" {
                            pinned.account_alias = Some(alias.as_str().into());
                        } else {
                            pinned.provider_base_url = Some("http://127.0.0.1:1".into());
                        }
                        assert!(
                            factory
                                .resolve_for_usage_resume(
                                    &pinned,
                                    crate::worker::WebCapabilityDegrade::default(),
                                    alias.as_str(),
                                    &limit
                                )
                                .await
                                .is_err(),
                            "explicit {explicit} selection stays pinned"
                        );
                    }
                    if alternate_receipt != "legacy" {
                        assert_eq!(
                            factory
                                .parked_account_resume_cause(
                                    &metadata,
                                    alias.as_str(),
                                    Some(&limit),
                                    context.as_ref(),
                                    health.as_ref()
                                )
                                .await,
                            None,
                            "a refused alternate save cannot resume the wait"
                        );
                        if alternate_receipt == "repaired" && context.is_some() {
                            let catalog =
                                (provider == OPENAI_OAUTH_PROVIDER_NAME).then(|| AccountsFacade {
                                    login: Some(actor.commands()),
                                    oauth: None,
                                    snapshot: snapshot.clone(),
                                    management: management.clone(),
                                    vault_supported: true,
                                    discovery_disabled: true,
                                    device_discovery: DeviceDiscoverySnapshot::new(true),
                                    sources: empty_source_snapshot(),
                                    vault: Some(vault.clone()),
                                });
                            crate::worker::worker_limit_wait_tests::exercise_confirmed_account_alternate(
                                Arc::new(factory), wait_provider, (provider, saved_account_model(provider)),
                                store.clone(), other.clone(), known_reset, catalog,
                            ).await;
                            println!(
                                "ALTERNATE_CHECK alternate_receipt={alternate_receipt} provider={provider} receipt={receipt} known_reset={known_reset} confirmed=true selected_C=true recovered_production_factory=true"
                            );
                            actor.shutdown().await;
                            store.close().await.expect("close fixture store");
                            continue;
                        }
                        store
                            .finalize_account_add_receipt(
                                "save-C".into(),
                                AccountAddReceiptResponse {
                                    descriptor: other.clone(),
                                },
                            )
                            .await
                            .expect("confirmed new or repaired alternate");
                    }
                    let cause = factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&limit),
                            context.as_ref(),
                            health.as_ref(),
                        )
                        .await;
                    assert_eq!(
                        cause,
                        Some(haider_protocol::state::RunResumeCauseV1::AccountRotated),
                        "healthy C is selected as a resume cause"
                    );
                    let waiting_health = snapshot
                        .lock()
                        .expect("snapshot")
                        .iter()
                        .find(|row| row.alias == alias)
                        .expect("waiting account")
                        .status
                        .clone();
                    let resolved = factory
                        .resolve_for_usage_resume(
                            &metadata,
                            crate::worker::WebCapabilityDegrade::default(),
                            alias.as_str(),
                            &limit,
                        )
                        .await;
                    assert_eq!(
                        snapshot
                            .lock()
                            .expect("snapshot")
                            .iter()
                            .find(|row| row.alias == alias)
                            .expect("waiting account")
                            .status,
                        waiting_health,
                        "alternate selection preserves the original parked health, including refused saves"
                    );
                    let (ok, detail) = match resolved {
                        Ok(value) => (
                            value.account_alias.as_deref() == Some("healthy-C"),
                            format!("account={:?}", value.account_alias),
                        ),
                        Err(error) => (
                            false,
                            format!(
                                "code={:?} retryable={} message={}",
                                error.code, error.retryable, error.message
                            ),
                        ),
                    };
                    println!(
                        "ALTERNATE_CHECK alternate_receipt={alternate_receipt} provider={provider} receipt={receipt} known_reset={known_reset} confirmed={} cause={cause:?} selected_C={ok} {detail}",
                        context.is_some()
                    );
                    if !ok {
                        failures.push(format!(
                            "{provider}/{receipt}/known={known_reset}: {detail}"
                        ));
                    }
                    crate::worker::worker_limit_wait_tests::assert_saved_alternate_route_publication(
                        Arc::new(factory), provider, &metadata.model,
                    ).await;
                    actor.shutdown().await;
                    store.close().await.expect("close fixture store");
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "confirmed account must retain healthy alternate routing: {failures:?}"
    );
}

#[tokio::test]
async fn saved_account_live_route_four_family_consistency_matrix() {
    use crate::worker::ProviderFactory as _;
    let mut failures = Vec::new();
    for provider in [
        "openai",
        "anthropic",
        "haider-code",
        OPENAI_OAUTH_PROVIDER_NAME,
    ] {
        for receipt in ["pending", "legacy", "committed"] {
            for known_reset in [false, true] {
                let dir = test_store_dir();
                let store = open_store(dir.path()).await;
                let alias = CredentialAlias::new("waiting-B");
                let mut accounts = AccountStore::new(
                    Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>
                )
                .expect("fixture accounts");
                let descriptor = CredentialDescriptor {
                    credential_digest: None,
                    incarnation: 0,
                    alias: alias.clone(),
                    provider: provider.into(),
                    base_url: None,
                    auth_method: if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        AuthMethod::OAuth
                    } else {
                        AuthMethod::ApiKey
                    },
                    identity: "synthetic B".into(),
                    status: CredentialStatus::Ok,
                    active: true,
                    label: None,
                    account_identity: None,
                    created_at_ms: Some(2),
                };
                accounts.add(descriptor.clone()).expect("B");
                let mut other = descriptor.clone();
                other.alias = CredentialAlias::new("healthy-C");
                other.active = false;
                accounts.add(other.clone()).expect("C");
                let vault = Arc::new(MemoryVault::new());
                for item in [&descriptor, &other] {
                    let value = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        let registration = crate::oauth::SANCTIONED_PROVIDER_REGISTRATIONS
                            .iter()
                            .find(|r| r.provider_id == provider)
                            .expect("registration");
                        haider_accounts::OAuthTokenBundleV1::new(
                            provider.into(),
                            registration.issuer.into(),
                            registration.audience.into(),
                            registration.resource.map(str::to_owned),
                            "Bearer".into(),
                            Zeroizing::new(b"r5-synthetic-access".to_vec()),
                            None,
                            u64::MAX,
                            None,
                            registration
                                .scopes
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                            haider_accounts::OAuthIdentityV1 {
                                subject_hash: format!("r5-{}", item.alias),
                                display_identity: item.identity.clone(),
                            },
                            1,
                        )
                        .expect("fixture bundle")
                        .encode()
                        .expect("encode fixture")
                    } else {
                        Zeroizing::new(b"r5-synthetic-value".to_vec())
                    };
                    vault.put(&item.alias, &value).expect("fixture value");
                }
                if receipt != "legacy" {
                    store
                        .account_add_claim_receipt(
                            "save-B".into(),
                            "save-B".into(),
                            serde_json::json!({"alias":alias,"provider":provider}).to_string(),
                        )
                        .await
                        .expect("save record");
                    if receipt == "committed" {
                        store
                            .finalize_account_add_receipt(
                                "save-B".into(),
                                AccountAddReceiptResponse {
                                    descriptor: descriptor.clone(),
                                },
                            )
                            .await
                            .expect("confirmed B");
                    }
                }
                let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
                let providers = saved_account_provider_registry();
                let management = ManagementSnapshot::new(
                    0,
                    accounts.list().to_vec(),
                    catalog_summaries(&accounts, &providers),
                );
                let mut actor = start_account_actor(AccountActorConfig {
                    store: store.clone(),
                    accounts,
                    vault: vault.clone(),
                    validator: Arc::new(ProviderCredentialValidator),
                    snapshot: snapshot.clone(),
                    management: Some(management.clone()),
                    device_discovery: DeviceDiscoverySnapshot::new(true),
                    profile_id: "astra-r4-alternate".into(),
                    default_model: saved_account_model(provider).into(),
                    providers,
                    provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                    reserved_aliases: HashSet::new(),
                    refresh_fences: RefreshFenceRegistry::default(),
                    source_registry: empty_source_registry(),
                    source_snapshot: empty_source_snapshot(),
                });
                let broker = CredentialBroker::new(
                    vault.clone(),
                    OAuthProviderCatalog::default(),
                    snapshot.clone(),
                    actor.commands(),
                )
                .expect("broker");
                let factory = AccountsProviderFactory::with_broker_and_management(
                    snapshot.clone(),
                    management,
                    VaultProvision::Available(vault),
                    TuningRecordingBuilder::new(),
                    broker,
                );
                let metadata = enterprise_metadata(provider, saved_account_model(provider));
                let limit = haider_provider::UsageLimitInfo {
                    window: "weekly".into(),
                    resets_at_ms: known_reset.then(|| unix_ms_after(Duration::from_secs(300))),
                    source: haider_provider::UsageLimitSource::BodyTyped,
                    credit_offer: false,
                };
                let context = factory
                    .quota_account(&metadata)
                    .await
                    .expect("context read");
                assert_eq!(context.is_some(), receipt != "pending");
                let health = factory
                    .record_usage_park(alias.as_str(), &limit, context.as_ref())
                    .await
                    .expect("record wait");
                let cause = factory
                    .parked_account_resume_cause(
                        &metadata,
                        alias.as_str(),
                        Some(&limit),
                        context.as_ref(),
                        health.as_ref(),
                    )
                    .await;
                assert_eq!(
                    cause,
                    Some(haider_protocol::state::RunResumeCauseV1::AccountRotated),
                    "healthy C is selected as a resume cause"
                );
                let before_health = snapshot
                    .lock()
                    .expect("rows")
                    .iter()
                    .find(|r| r.alias == alias)
                    .expect("primary")
                    .status
                    .clone();
                for explicit in ["account", "endpoint"] {
                    let mut pinned = metadata.clone();
                    if explicit == "account" {
                        pinned.account_alias = Some(alias.as_str().into());
                    } else {
                        pinned.provider_base_url = Some("http://127.0.0.1:1".into());
                    }
                    assert!(
                        factory
                            .resolve_for_usage_resume(
                                &pinned,
                                crate::worker::WebCapabilityDegrade::default(),
                                alias.as_str(),
                                &limit
                            )
                            .await
                            .is_err(),
                        "explicit route must not rotate"
                    );
                }
                let resolved = factory
                    .resolve_for_usage_resume(
                        &metadata,
                        crate::worker::WebCapabilityDegrade::default(),
                        alias.as_str(),
                        &limit,
                    )
                    .await;
                assert_eq!(
                    snapshot
                        .lock()
                        .expect("rows")
                        .iter()
                        .find(|r| r.alias == alias)
                        .expect("primary")
                        .status,
                    before_health,
                    "alternate lookup must preserve primary health"
                );
                let (ok, detail) = match resolved {
                    Ok(value) => (
                        value.account_alias.as_deref() == Some("healthy-C"),
                        format!("account={:?}", value.account_alias),
                    ),
                    Err(error) => (
                        false,
                        format!(
                            "code={:?} retryable={} message={}",
                            error.code, error.retryable, error.message
                        ),
                    ),
                };
                println!(
                    "ASTRA_R5_ACCOUNT_CHECK provider={provider} receipt={receipt} known_reset={known_reset} confirmed={} cause={cause:?} selected_C={ok} {detail}",
                    context.is_some()
                );
                if !ok {
                    failures.push(format!(
                        "{provider}/{receipt}/known={known_reset}: {detail}"
                    ));
                }
                crate::worker::worker_limit_wait_tests::assert_saved_alternate_route_publication(
                    Arc::new(factory),
                    provider,
                    &metadata.model,
                )
                .await;
                actor.shutdown().await;
                store.close().await.expect("close fixture store");
            }
        }
    }
    assert!(
        failures.is_empty(),
        "confirmed account must retain healthy alternate routing: {failures:?}"
    );
}
