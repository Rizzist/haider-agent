#![allow(clippy::expect_used)]
//! Unit tests for the daemon account seam: physical-alias namespacing,
//! staged-secret laws, the login receipt shape, and the R10 startup
//! reconciliation over every crash boundary.

use super::*;
use base64::Engine as _;
use haider_core::SqliteStoreHandle;

use crate::provider_registry::ProviderProfileV1;
use crate::session_hub::FrameSendError;
use crate::worker::ProviderFactory as _;
use haider_core::ProviderAttemptResolver as _;
use haider_rpc::{ModelDetailWire, ProviderApiFamilyWire, ProviderAuthRequirementWire};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::oauth::{
    OAuthProviderRegistration, OAuthPublicError, OAuthRefreshExchange, OAuthTokenRequestEncoding,
    oauth_import_read_count, reset_oauth_import_read_count,
};

/// A late failure may update only the intake that made the request.
#[tokio::test]
async fn intake_meter_account_actor_rejects_predecessor_status_writes() {
    for legacy in [false, true] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let alias = CredentialAlias::new("same-alias-status");
        let descriptor = CredentialDescriptor {
            credential_digest: None,
            incarnation: 0,
            alias: alias.clone(),
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "identical display".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: Some(1),
        };
        if !legacy {
            store
                .login_claim_receipt(
                    "A".into(),
                    "A".into(),
                    serde_json::json!({"physical_alias": alias}).to_string(),
                )
                .await
                .expect("A claim");
            store
                .finalize_login_receipt(
                    "A".into(),
                    LoginReceiptResponse {
                        descriptor: descriptor.clone(),
                    },
                )
                .await
                .expect("A receipt");
        }
        let predecessor = resolved_quota_account(&store, &descriptor)
            .await
            .expect("A intake");
        store
            .login_claim_receipt(
                "B".into(),
                "B".into(),
                serde_json::json!({"physical_alias": alias}).to_string(),
            )
            .await
            .expect("B claim");
        let mut accounts =
            AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                .expect("JSON store");
        accounts.add(descriptor.clone()).expect("external B");
        let vault = Arc::new(MemoryVault::new());
        vault
            .put(&alias, b"synthetic-B-only")
            .expect("external B key");
        let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
        let mut actor = start_account_actor(AccountActorConfig {
            store: store.clone(),
            accounts,
            vault,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: snapshot.clone(),
            management: None,
            device_discovery: DeviceDiscoverySnapshot::new(false),
            profile_id: "synthetic-status".into(),
            default_model: "unused".into(),
            providers: test_provider_registry(),
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: RefreshFenceRegistry::default(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        });
        for pending in [true, false] {
            if !pending {
                store
                    .finalize_login_receipt(
                        "B".into(),
                        LoginReceiptResponse {
                            descriptor: descriptor.clone(),
                        },
                    )
                    .await
                    .expect("finish B");
            }
            for stale in [Some(predecessor.clone()), None] {
                let (completed, response) = tokio::sync::oneshot::channel();
                actor
                    .commands()
                    .send(AccountCommand::MarkLimited {
                        alias: alias.clone(),
                        quota_account: stale.clone(),
                        until_ms: unix_ms_after(Duration::from_secs(300)),
                        window: Some("weekly".into()),
                        reset_unknown: false,
                        completed,
                    })
                    .await
                    .expect("late limit");
                response
                    .await
                    .expect("limit response")
                    .expect("limit ignored");
                assert_eq!(
                    snapshot.lock().expect("snapshot")[0].status,
                    CredentialStatus::Ok
                );
                let (completed, response) = tokio::sync::oneshot::channel();
                actor
                    .commands()
                    .send(AccountCommand::ResolveCredential {
                        provider: ANTHROPIC_PROVIDER_NAME.into(),
                        model: None,
                        failure: Some((alias.clone(), RotationTrigger::RefreshFailed)),
                        quota_account: stale,
                        require_quota_match: true,
                        completed,
                    })
                    .await
                    .expect("late auth failure");
                let resolved = response
                    .await
                    .expect("resolve response")
                    .expect("successor");
                assert_eq!(resolved.descriptor.status, CredentialStatus::Ok);
                assert!(resolved.rotation.is_none());
                assert_eq!(resolved.quota_account.is_none(), pending);
            }
        }
        let current = resolved_quota_account(&store, &descriptor)
            .await
            .expect("B intake");
        let (completed, response) = tokio::sync::oneshot::channel();
        actor
            .commands()
            .send(AccountCommand::MarkLimited {
                alias: alias.clone(),
                quota_account: Some(current.clone()),
                until_ms: unix_ms_after(Duration::from_secs(300)),
                window: Some("weekly".into()),
                reset_unknown: false,
                completed,
            })
            .await
            .expect("current limit");
        response.await.expect("limit response").expect("B limited");
        assert!(matches!(
            snapshot.lock().expect("snapshot")[0].status,
            CredentialStatus::Limited { .. }
        ));
        let (completed, response) = tokio::sync::oneshot::channel();
        actor
            .commands()
            .send(AccountCommand::ResolveCredential {
                provider: ANTHROPIC_PROVIDER_NAME.into(),
                model: None,
                failure: Some((alias.clone(), RotationTrigger::RefreshFailed)),
                quota_account: Some(current),
                require_quota_match: true,
                completed,
            })
            .await
            .expect("current auth failure");
        assert!(
            response.await.expect("resolve response").is_err(),
            "B has no alternate"
        );
        assert_eq!(
            snapshot.lock().expect("snapshot")[0].status,
            CredentialStatus::Expired
        );
        actor.shutdown().await;
        store.close().await.expect("close");
    }
}

/// Memory-only vault that owns a real SQLite writer after the external write.
/// It selects the same failed-finalization boundary as the independent API probe.
struct IntakeMeterWriterVault {
    memory: MemoryVault,
    database: std::path::PathBuf,
    fail_receipt: bool,
    writer: StdMutex<Option<rusqlite::Connection>>,
}

impl Vault for IntakeMeterWriterVault {
    fn put(&self, alias: &CredentialAlias, secret: &[u8]) -> haider_accounts::AccountsResult<()> {
        self.memory.put(alias, secret)?;
        if self.fail_receipt && !secret.starts_with(OAUTH_STAGE_MARKER) {
            let mut writer = self.writer.lock().expect("writer");
            if writer.is_none() {
                let connection =
                    rusqlite::Connection::open(&self.database).expect("owned SQLite writer");
                connection
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("receipt contention");
                *writer = Some(connection);
            }
        }
        Ok(())
    }
    fn resolve(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<SecretHandle> {
        self.memory.resolve(alias)
    }
    fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
        self.memory.delete(alias)
    }
    fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
        self.memory.list()
    }
}

async fn oauth_intake_meter_receipt_boundary(response: OAuthCommitResponse, add: bool) {
    use crate::usage_report::{ReqwestUsageMeterHttp, UsageReportService};
    for fail_receipt in [false, true] {
        for legacy in [false, true] {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let alias = CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME);
            let mut accounts =
                AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                    .expect("real JSON store");
            let vault = Arc::new(IntakeMeterWriterVault {
                memory: MemoryVault::new(),
                database: dir.path().join("store.sqlite"),
                fail_receipt,
                writer: StdMutex::new(None),
            });
            {
                let original = openai_import_test_bundle(b"synthetic-A", b"synthetic-refresh-A", 1);
                vault
                    .memory
                    .put(&alias, &original.encode().expect("encode A"))
                    .expect("seed A");
                accounts
                    .add(oauth_descriptor_for(
                        OPENAI_OAUTH_PROVIDER_NAME,
                        &alias,
                        &original,
                        true,
                    ))
                    .expect("persist A");
                if !legacy {
                    let identity = OAuthImportIdentity {
                        source: "codex".into(),
                        alias: alias.as_str().into(),
                        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
                        candidate: None,
                    };
                    store
                        .account_add_claim_receipt(
                            "original".into(),
                            "original".into(),
                            identity.canonical_json().expect("original coordinates"),
                        )
                        .await
                        .expect("claim original");
                    store
                        .finalize_account_add_receipt(
                            "original".into(),
                            AccountAddReceiptResponse {
                                descriptor: accounts.get(&alias).expect("A").clone(),
                            },
                        )
                        .await
                        .expect("commit A");
                } else {
                    // The legacy default slot is explicitly repairable without a receipt.
                    let mut expired = accounts.get(&alias).expect("A").clone();
                    expired.status = CredentialStatus::Expired;
                    accounts.replace(expired).expect("legacy slot");
                }
            }
            let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
            let published_before = snapshot
                .lock()
                .expect("prior execution publication")
                .clone();
            let meter = UsageReportService::with_clock(
                snapshot.clone(),
                None,
                Arc::new(ReqwestUsageMeterHttp::new()),
                Box::new(|| 1_777_075_200_000),
            )
            .with_account_store(store.clone());
            let mut replacement = openai_import_test_bundle(
                b"synthetic-B",
                b"synthetic-refresh-B",
                if add { 1 } else { 2 },
            );
            replacement.identity.subject_hash =
                blake3::hash(b"synthetic-account-B").to_hex().to_string();
            replacement.identity.display_identity = "account B".into();
            let mut providers = test_provider_registry();
            let refresh_fences = RefreshFenceRegistry::default();
            let mut discoveries = AutomaticCatalogDiscoveryQueue::new(false);
            let (sink, mut frames) = channel_sink();
            // No management subscriber or active plan recipient is installed.
            // Meter behavior must still fence the durable pending intake.
            let route = LoginRoute {
                request_id: RequestId::new("replacement"),
                sink,
            };
            if add {
                handle_oauth_add(
                    &refresh_fences,
                    &store,
                    &mut accounts,
                    vault.clone(),
                    &snapshot,
                    None,
                    &mut providers,
                    &mut discoveries,
                    &empty_source_registry(),
                    &empty_source_snapshot(),
                    "synthetic",
                    &HashSet::new(),
                    OAuthAddJob {
                        command_id: "replacement".into(),
                        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
                        display_alias: alias.as_str().into(),
                        claim: Some(OAuthReadyClaim::for_account_test(
                            OPENAI_OAUTH_PROVIDER_NAME,
                            alias.as_str(),
                            replacement,
                        )),
                        route,
                    },
                )
                .await;
            } else {
                handle_oauth_import(
                    &store,
                    &mut accounts,
                    vault.clone(),
                    &snapshot,
                    None,
                    &mut providers,
                    &mut discoveries,
                    &HashSet::new(),
                    &refresh_fences,
                    &HashSet::new(),
                    OAuthImportJob {
                        command_id: "replacement".into(),
                        source: "codex".into(),
                        route,
                    },
                    Some(OAuthImportMaterial {
                        bundle: replacement,
                        source_fingerprint: [7; 32],
                        kimi_device_id: None,
                        claude_native_owner: false,
                    }),
                    response,
                    matches!(response, OAuthCommitResponse::ImportDevice)
                        .then(|| "synthetic-confirmed-candidate".into()),
                    Some([7; 32]),
                    ClaudeNativeReadEvent::Ordinary,
                    Arc::new(StrictNoNativeCredentialStore),
                )
                .await;
            }
            let frame = frames.try_recv().expect("handler response");
            if fail_receipt {
                assert_eq!(expect_error(frame).0, ERROR_CODE_PROVIDER_ERROR);
                vault
                    .writer
                    .lock()
                    .expect("writer")
                    .take()
                    .expect("receipt failed under owned contention")
                    .execute_batch("ROLLBACK")
                    .expect("release writer");
                assert!(store.profile_fault().is_none());
            } else {
                assert!(!matches!(
                    frame,
                    WireFrame::Response {
                        body: ResponseBody::Error { .. },
                        ..
                    }
                ));
            }
            if fail_receipt {
                assert_eq!(
                    *snapshot.lock().expect("failed replacement publication"),
                    published_before,
                    "failed OAuth replacement preserves its predecessor until resolution"
                );
            }
            let resolved = resolve_account(
                &store,
                &mut accounts,
                vault.as_ref(),
                &snapshot,
                None,
                &mut providers,
                &mut discoveries,
                OPENAI_OAUTH_PROVIDER_NAME,
                None,
                None,
            )
            .await
            .expect("production resolver");
            assert_eq!(resolved.descriptor.identity, "account B");
            let saved = vault.memory.resolve(&alias).expect("saved B bundle");
            let saved = haider_accounts::OAuthTokenBundleV1::decode(saved.expose_secret())
                .expect("synthetic bundle");
            assert_eq!(
                saved.identity.subject_hash,
                blake3::hash(b"synthetic-account-B").to_hex().to_string()
            );
            assert_eq!(
                snapshot.lock().expect("execution snapshot")[0],
                resolved.descriptor
            );
            assert_eq!(resolved.quota_account.is_none(), fail_receipt);
            let reloaded =
                AccountStore::new(Box::new(JsonFileStore::new(dir.path())) as Box<dyn StoreLike>)
                    .expect("reload JSON store");
            assert_eq!(reloaded.get(&alias), Some(&resolved.descriptor));
            assert_eq!(
                meter
                    .current_identity(OPENAI_OAUTH_PROVIDER_NAME, &alias)
                    .await
                    .is_none(),
                fail_receipt,
                "failed intake has no usable quota identity; successful control remains metered"
            );
            check_saved_account_wait_decisions(
                store.clone(),
                accounts,
                vault,
                snapshot,
                &alias,
                resolved.quota_account,
            )
            .await;
            store.close().await.expect("close");
        }
    }
}

#[tokio::test]
async fn intake_meter_production_oauth_add_failed_receipt() {
    oauth_intake_meter_receipt_boundary(OAuthCommitResponse::Add, true).await;
}

#[tokio::test]
async fn intake_meter_production_legacy_import_failed_receipt() {
    oauth_intake_meter_receipt_boundary(OAuthCommitResponse::ImportLegacy, false).await;
}

#[tokio::test]
async fn intake_meter_production_confirmed_import_failed_receipt() {
    oauth_intake_meter_receipt_boundary(OAuthCommitResponse::ImportDevice, false).await;
}

#[test]
fn separate_usage_windows_on_one_alias_merge_durably_without_overwriting_models() {
    let opus = merged_limited_status(None, 10_000, Some("weekly_opus".into()), false, 1_000);
    let both = merged_limited_status(
        Some(&opus),
        9_000,
        Some("weekly_sonnet".into()),
        false,
        1_000,
    );
    let restored: CredentialStatus =
        serde_json::from_value(serde_json::to_value(&both).expect("status wire"))
            .expect("restore status");
    assert_eq!(
        haider_accounts::limited_status_for_model(&restored, Some("claude-opus-4"), 1_000),
        Some((10_000, Some("weekly_opus"), false))
    );
    assert_eq!(
        haider_accounts::limited_status_for_model(&restored, Some("claude-sonnet-4"), 1_000),
        Some((9_000, Some("weekly_sonnet"), false))
    );
    assert!(
        haider_accounts::limited_status_for_model(&restored, Some("claude-haiku-4"), 1_000)
            .is_none()
    );
    let refreshed = merged_limited_status(
        Some(&restored),
        11_000,
        Some("weekly_opus".into()),
        false,
        1_000,
    );
    let CredentialStatus::Limited {
        additional_windows, ..
    } = refreshed
    else {
        panic!("limited status");
    };
    assert_eq!(additional_windows.len(), 1, "one saved Sonnet window");
    assert_eq!(
        additional_windows[0].window.as_deref(),
        Some("weekly_sonnet")
    );
}

pub(super) fn test_store_dir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix("hacct")
            .tempdir_in("/tmp")
            .unwrap_or_else(|error| panic!("tempdir: {error}"))
    }
    #[cfg(windows)]
    {
        tempfile::Builder::new()
            .prefix("hacct")
            .tempdir()
            .unwrap_or_else(|error| panic!("tempdir: {error}"))
    }
}

pub(super) fn empty_source_registry() -> Arc<StdMutex<CredentialSourceRegistry>> {
    let dir = test_store_dir();
    Arc::new(StdMutex::new(
        CredentialSourceRegistry::load(dir.path())
            .unwrap_or_else(|error| panic!("source registry: {error:?}")),
    ))
}

pub(super) fn empty_source_snapshot() -> AccountSourcesSnapshot {
    Arc::new(StdMutex::new(Vec::new()))
}

#[test]
fn daemon_descriptor_store_reserves_incarnations_on_disk() {
    let directory = test_store_dir();
    let json = JsonFileStore::new(directory.path());
    let counter = json.path().with_extension("incarnation-counter");
    let mut accounts =
        AccountStore::new(DescriptorStore::Json(json)).expect("open durable account store");
    let mut descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: Some("synthetic-A".into()),
        alias: CredentialAlias::new("first"),
        provider: "synthetic".into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "first".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    accounts.add(descriptor.clone()).expect("add first account");
    let first = accounts
        .get(&CredentialAlias::new("first"))
        .expect("first account")
        .incarnation;
    assert_eq!(
        std::fs::read_to_string(&counter)
            .expect("read incarnation counter")
            .trim(),
        first.to_string()
    );
    accounts
        .remove(&CredentialAlias::new("first"))
        .expect("remove first account");
    drop(accounts);
    let mut restarted =
        AccountStore::new(DescriptorStore::Json(JsonFileStore::new(directory.path())))
            .expect("reopen durable account store");
    descriptor.alias = CredentialAlias::new("second");
    descriptor.credential_digest = Some("synthetic-B".into());
    restarted.add(descriptor).expect("add second account");
    assert!(
        restarted
            .get(&CredentialAlias::new("second"))
            .expect("second account")
            .incarnation
            > first
    );
    assert!(counter.exists());
}

#[test]
fn poisoned_source_registry_cannot_disable_authenticated_catalog_fence() {
    let registry = empty_source_registry();
    let poisoned = Arc::clone(&registry);
    assert!(
        std::thread::spawn(move || {
            let _guard = poisoned.lock().expect("fixture lock");
            panic!("intentional registry poison");
        })
        .join()
        .is_err()
    );
    let descriptor = CredentialDescriptor {
        incarnation: 1,
        credential_digest: Some("synthetic-digest".into()),
        alias: CredentialAlias::new("linked"),
        provider: "kimi-oauth".into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "fixture".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let error = linked_source_for_catalog(&registry, Some(&descriptor))
        .expect_err("an unavailable source registry cannot make discovery unlinked");
    assert_eq!(error.code, ErrorCode::CredentialMissing);
    assert!(
        linked_source_for_catalog(&registry, None)
            .expect("public catalog has no linked source")
            .is_none()
    );
}

#[test]
fn endpoint_boundary_mints_active_and_inactive_aliases_only_for_its_provider() {
    let mut accounts = memory_accounts();
    for (alias, provider, active) in [
        ("active", "custom", true),
        ("inactive", "custom", false),
        ("other", "unrelated", true),
    ] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: Some(format!("synthetic-{alias}")),
                alias: CredentialAlias::new(alias),
                provider: provider.into(),
                base_url: None,
                auth_method: AuthMethod::ApiKey,
                identity: alias.into(),
                status: CredentialStatus::Ok,
                active,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("add fixture");
    }
    let before = accounts
        .list()
        .iter()
        .map(|row| (row.alias.clone(), row.incarnation))
        .collect::<std::collections::HashMap<_, _>>();
    mint_provider_incarnations(&mut accounts, "custom").expect("mint profile boundary");
    for row in accounts.list() {
        let prior = before[&row.alias];
        if row.provider == "custom" {
            assert!(row.incarnation > prior, "{}", row.alias);
        } else {
            assert_eq!(row.incarnation, prior);
        }
    }
}

#[test]
fn authenticated_catalog_key_changes_with_same_alias_identity_but_survives_relogin() {
    let mut accounts = memory_accounts();
    let mut providers = test_provider_registry();
    let mut descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new("reused-source-alias"),
        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "same display".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: Some(AccountIdentity {
            subject_hash: None,
            email: Some("a@example.invalid".into()),
            display_name: None,
            account_id: Some("synthetic-a".into()),
            plan: None,
            issuer: Some("synthetic-issuer".into()),
            captured_at: 1,
            verified: false,
        }),
        created_at_ms: None,
    };
    accounts.add(descriptor.clone()).expect("add A");
    let active_key = |accounts: &AccountStore<Box<dyn StoreLike>>| {
        active_catalog_cache_key(OPENAI_OAUTH_PROVIDER_NAME, accounts, &providers)
            .expect("active catalog key")
    };
    let a_key = active_key(&accounts);
    descriptor
        .account_identity
        .as_mut()
        .expect("identity")
        .captured_at = 2;
    accounts.replace(descriptor.clone()).expect("re-login A");
    assert_eq!(
        active_key(&accounts),
        a_key,
        "same identity keeps its cache"
    );
    providers.replace_discovered_models(
        OPENAI_OAUTH_PROVIDER_NAME.into(),
        vec![DiscoveredModel {
            slug: "a-only".into(),
            display_name: "A only".into(),
            context_window: None,
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: Some(true),
            extensions: None,
        }],
        1,
    );
    let before = accounts.list().to_vec();
    descriptor
        .account_identity
        .as_mut()
        .expect("identity")
        .account_id = Some("synthetic-b".into());
    accounts
        .replace(descriptor)
        .expect("import B into same alias");
    assert_ne!(
        active_key(&accounts),
        a_key,
        "B must not read A's durable row"
    );
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    clear_catalogs_after_account_change(&before, &accounts, &mut providers, &mut pending);
    let models = providers
        .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
        .expect("summary")
        .models;
    assert!(
        !models.contains(&"a-only".to_owned()),
        "B must not see A's fetched row"
    );
    assert_eq!(models.len(), 6, "provider-level static rows remain visible");
    assert_eq!(
        pending.next_ready(&HashSet::new()).as_deref(),
        Some(OPENAI_OAUTH_PROVIDER_NAME)
    );
}

#[test]
fn linked_source_failure_health_states_remain_distinct() {
    use crate::device_discovery::LinkedSourceReadFailure;

    let cases = [
        (
            LinkedSourceReadFailure::SourceGone,
            CredentialSourceHealth::SourceGone,
        ),
        (
            LinkedSourceReadFailure::Unreadable,
            CredentialSourceHealth::Unreadable,
        ),
        (
            LinkedSourceReadFailure::SymlinkEscape,
            CredentialSourceHealth::SymlinkEscape,
        ),
        (
            LinkedSourceReadFailure::Oversized,
            CredentialSourceHealth::Oversized,
        ),
        (
            LinkedSourceReadFailure::PartialWrite,
            CredentialSourceHealth::PartialWrite,
        ),
        (
            LinkedSourceReadFailure::MissingFields,
            CredentialSourceHealth::MissingFields,
        ),
        (
            LinkedSourceReadFailure::InvalidJson,
            CredentialSourceHealth::InvalidJson,
        ),
    ];

    for (failure, expected) in cases {
        assert_eq!(source_failure_health(failure), expected);
    }
}

pub(super) fn memory_accounts() -> AccountStore<Box<dyn StoreLike>> {
    struct Ephemeral(StdMutex<Vec<CredentialDescriptor>>);
    impl StoreLike for Ephemeral {
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| current.max(floor).checked_add(1),
                )
                .map(|previous| previous.max(floor) + 1)
                .map_err(|_| {
                    HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false)
                })
        }

        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            Ok(self.0.lock().map(|view| view.clone()).unwrap_or_default())
        }
        fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            if let Ok(mut view) = self.0.lock() {
                *view = descriptors.to_vec();
            }
            Ok(())
        }
    }
    let store: Box<dyn StoreLike> = Box::new(Ephemeral(StdMutex::new(Vec::new())));
    AccountStore::new(store).unwrap_or_else(|error| panic!("accounts: {error:?}"))
}

#[test]
fn provider_availability_tracks_active_credential_health() {
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("subscription-health");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("add fixture credential");
    assert!(provider_credential_ready_for_summary(&accounts)(
        ANTHROPIC_OAUTH_PROVIDER_NAME
    ));
    accounts
        .set_status(
            &alias,
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
        )
        .expect("rate-limit credential");
    assert!(
        provider_credential_ready_for_summary(&accounts)(ANTHROPIC_OAUTH_PROVIDER_NAME),
        "a temporary quota window keeps the subscription selectable"
    );
    accounts
        .set_status(&alias, CredentialStatus::Expired)
        .expect("expire credential");
    assert!(!provider_credential_ready_for_summary(&accounts)(
        ANTHROPIC_OAUTH_PROVIDER_NAME
    ));
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: CredentialAlias::new("offline-descriptor"),
            provider: BEDROCK_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "offline fixture".into(),
            status: CredentialStatus::Expired,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("add offline fixture");
    assert!(
        !provider_credential_ready_for_summary(&accounts)(BEDROCK_PROVIDER_NAME),
        "expired credentials are definite negative evidence for every configured provider"
    );
    for (alias, provider) in [
        (alias, ANTHROPIC_OAUTH_PROVIDER_NAME),
        (
            CredentialAlias::new("offline-descriptor"),
            BEDROCK_PROVIDER_NAME,
        ),
    ] {
        for (status, selectable) in [
            (CredentialStatus::Ok, true),
            (
                CredentialStatus::Limited {
                    until_ms: u64::MAX,
                    window: None,
                    reset_unknown: false,
                    additional_windows: vec![],
                },
                true,
            ),
            (CredentialStatus::Expired, false),
            (CredentialStatus::Revoked, false),
            (
                CredentialStatus::NeedsAttention {
                    reason: haider_protocol::credential::CredentialAttentionReason::SourceGone,
                },
                false,
            ),
        ] {
            accounts.set_status(&alias, status).expect("set health");
            assert_eq!(
                provider_credential_ready_for_summary(&accounts)(provider),
                selectable,
                "credential health policy for {provider}"
            );
        }
    }
}

#[test]
fn chatgpt_model_rejection_names_the_resolved_account_only_once() {
    let error = ProviderError::new(
        haider_provider::ProviderErrorKind::Authentication,
        "model x is not supported with a ChatGPT account",
    );
    let annotated = annotate_model_rejection(error, "owner@example.test · pro");
    assert_eq!(
        annotated.message,
        "model x is not supported with a ChatGPT account (account used: owner@example.test · pro)"
    );
    let annotated_again = annotate_model_rejection(annotated, "other@example.test");
    assert_eq!(
        annotated_again.message,
        "model x is not supported with a ChatGPT account (account used: owner@example.test · pro)"
    );
}

#[test]
fn confirmed_device_import_is_bound_to_the_reviewed_source_snapshot() {
    let reviewed = [7_u8; 32];
    assert!(confirmed_source_matches(None, [9_u8; 32]));
    assert!(confirmed_source_matches(Some(reviewed), reviewed));
    assert!(!confirmed_source_matches(Some(reviewed), [8_u8; 32]));
}

#[test]
fn provider_normalized_subscription_identity_suppresses_repeat_adoption() {
    let candidate = AccountIdentity {
        subject_hash: None,
        email: None,
        display_name: Some("Claude Pro subscription".into()),
        account_id: None,
        plan: Some("pro".into()),
        issuer: Some("https://claude.ai".into()),
        captured_at: 964,
        verified: false,
    };
    let mut existing = candidate.clone();
    existing.captured_at = 965;
    assert!(account_identities_match(&candidate, &existing));
    existing.plan = Some("max".into());
    assert!(!account_identities_match(&candidate, &existing));
}

#[test]
fn api_key_fingerprint_strips_controls_before_becoming_public() {
    let identity = api_key_identity("openai", b"secret-a\x1bcd");
    let summary = identity.summary();
    assert_eq!(summary, "openai API key …-acd");
    assert!(!summary.chars().any(char::is_control));
    assert!(!summary.contains("secret"));
}

#[tokio::test]
async fn account_refresh_rederives_api_key_fingerprint_without_exposing_the_key() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("refresh-api");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: "openai".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "validated account".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("seed descriptor");
    let created = accounts.get(&alias).and_then(|row| row.created_at_ms);
    let vault = MemoryVault::new();
    vault
        .put(&alias, b"API_KEY_REFRESH_SENTINEL_abcd")
        .expect("seed key");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let management = ManagementSnapshot::new(0, accounts.list().to_vec(), Vec::new());
    let mut providers = test_provider_registry();
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    let source_registry = empty_source_registry();
    let (sink, mut frames) = channel_sink();

    handle_refresh_identity(
        &store,
        &mut accounts,
        &vault,
        &RefreshFenceRegistry::default(),
        &ProductionLegacyAnthropicProfile,
        &snapshot,
        Some(&management),
        RefreshIdentityCatalogContext {
            providers: &mut providers,
            pending: &mut pending,
            source_registry: &source_registry,
        },
        RefreshIdentityJob {
            alias: alias.as_str().to_owned(),
            route: LoginRoute {
                request_id: RequestId::new("refresh-api-request"),
                sink,
            },
        },
    )
    .await;

    let WireFrame::Response {
        body:
            ResponseBody::AccountRefresh {
                descriptor,
                revision: 1,
            },
        ..
    } = frames.try_recv().expect("refresh response")
    else {
        panic!("expected account.refresh response");
    };
    let identity = descriptor.account_identity.expect("refreshed identity");
    assert_eq!(
        identity.display_name.as_deref(),
        Some("openai API key …abcd")
    );
    assert_eq!(descriptor.created_at_ms, created);
    let encoded = serde_json::to_string(&identity).expect("identity JSON");
    assert!(!encoded.contains("API_KEY_REFRESH_SENTINEL"));

    store.close().await.expect("close");
}

#[tokio::test]
async fn startup_backfill_decodes_only_the_vaulted_id_token_without_network() {
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME);
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "legacy OpenAI account".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("seed descriptor");
    let id_token = b"fake-id-token-header.eyJlbWFpbCI6ImZha2UtcGVyc29uQGV4YW1wbGUuaW52YWxpZCIsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJmYWtlLWFjY291bnQtaWQtMSJ9fQ.fake-id-token-signature";
    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        OPENAI_OAUTH_PROVIDER_NAME.into(),
        "https://auth.openai.com".into(),
        "codex-client".into(),
        None,
        "Bearer".into(),
        Zeroizing::new(b"VAULTED_BACKFILL_ACCESS_SENTINEL".to_vec()),
        Some(Zeroizing::new(
            b"VAULTED_BACKFILL_REFRESH_SENTINEL".to_vec(),
        )),
        u64::MAX,
        None,
        vec!["openid".into()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "legacy-subject".into(),
            display_identity: "legacy OpenAI account".into(),
        },
        1,
    )
    .expect("bundle")
    .with_id_token(Zeroizing::new(id_token.to_vec()));
    let vault = MemoryVault::new();
    vault
        .put(&alias, &bundle.encode().expect("encode bundle"))
        .expect("vault bundle");

    assert!(backfill_oauth_identities(&mut accounts, &vault).await);
    let identity = accounts
        .get(&alias)
        .and_then(|descriptor| descriptor.account_identity.as_ref())
        .expect("backfilled identity");
    assert_eq!(
        identity.email.as_deref(),
        Some("fake-person@example.invalid")
    );
    assert_eq!(
        identity.account_id, None,
        "workspace-only JWT has no user dedupe key"
    );
    assert!(!identity.verified);
}

#[tokio::test]
async fn startup_backfill_marks_missing_oauth_secret_as_source_gone() {
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("legacy-missing-oauth");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "legacy account".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("seed descriptor");

    assert!(backfill_oauth_identities(&mut accounts, &MemoryVault::new()).await);
    assert_eq!(
        accounts.get(&alias).expect("retained descriptor").status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::SourceGone,
        }
    );
}

#[tokio::test]
async fn startup_backfill_synthesizes_stable_anthropic_meter_identity() {
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("legacy-anthropic-oauth");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "Claude Pro".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("seed descriptor");
    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
        "https://claude.ai".into(),
        "anthropic-client".into(),
        None,
        "Bearer".into(),
        Zeroizing::new(b"ANTHROPIC_BACKFILL_ACCESS".to_vec()),
        Some(Zeroizing::new(b"ANTHROPIC_BACKFILL_REFRESH".to_vec())),
        u64::MAX,
        None,
        vec!["user:inference".into()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "0123456789abcdefcafebabe".into(),
            display_identity: "Claude Pro".into(),
        },
        1,
    )
    .expect("bundle");
    let vault = MemoryVault::new();
    vault
        .put(&alias, &bundle.encode().expect("encode bundle"))
        .expect("vault bundle");

    assert!(backfill_oauth_identities(&mut accounts, &vault).await);
    let identity = accounts
        .get(&alias)
        .and_then(|descriptor| descriptor.account_identity.as_ref())
        .expect("synthetic identity");
    assert_eq!(
        identity.account_id.as_deref(),
        Some("anthropic:0123456789abcdef")
    );
    assert_eq!(identity.display_name.as_deref(), Some("Claude Pro"));
}

#[derive(Default)]
pub(super) struct TestProviderStore(pub(super) StdMutex<Vec<ProviderProfileV1>>);

impl ProviderRegistryStoreLike for TestProviderStore {
    fn load(&self) -> Result<Vec<ProviderProfileV1>, HaiderError> {
        Ok(self.0.lock().map(|view| view.clone()).unwrap_or_default())
    }

    fn save(&self, profiles: &[ProviderProfileV1]) -> Result<(), HaiderError> {
        if let Ok(mut view) = self.0.lock() {
            *view = profiles.to_vec();
        }
        Ok(())
    }
}

/// A fresh registry for the direct `handle_login` harness calls (G4b: the
/// login handler consults the registry for the full provider publish).
fn login_registry() -> ProviderRegistry<Box<dyn ProviderRegistryStoreLike>> {
    test_provider_registry()
}

/// A gcloud source no test may reach: any invocation is a loud failure so a
/// mis-scripted test can never shell out to a real `gcloud`.
pub(super) struct UnreachableGcloud;

impl crate::gcloud::GcloudAccessTokenSource for UnreachableGcloud {
    fn print_access_token(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, HaiderError> {
        Err(HaiderError::new(
            ErrorCode::Internal,
            "test gcloud source must not be invoked",
            false,
        ))
    }
}

pub(super) fn test_provider_registry() -> ProviderRegistry<Box<dyn ProviderRegistryStoreLike>> {
    let store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let model_source = Arc::new(CachedProviderModelSource::default());
    for provider in [
        ANTHROPIC_PROVIDER_NAME,
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        OPENAI_PROVIDER_NAME,
        OPENAI_OAUTH_PROVIDER_NAME,
        "custom",
    ] {
        model_source.replace(
            provider.to_owned(),
            ProviderInventory::Configured {
                models: ["claude-test", "gpt-test", "model-a", "model-b", "unused"]
                    .into_iter()
                    .map(|slug| haider_provider::DiscoveredModel {
                        slug: slug.to_owned(),
                        display_name: format!("Fixture {slug}"),
                        context_window: None,
                        max_output_tokens: None,
                        description: Some("provider-owned test fixture".to_owned()),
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
    ProviderRegistry::new(
        store,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([
                ANTHROPIC_PROVIDER_NAME.to_owned(),
                ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
                OPENAI_PROVIDER_NAME.to_owned(),
                OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            ]),
            "claude-test",
        ),
        model_source,
    )
    .expect("provider registry")
}

#[tokio::test]
async fn account_switch_a_b_a_never_projects_the_previous_accounts_catalog() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let account = |name: &str, active: bool| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(name),
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: name.to_owned(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    accounts.add(account("account-a", true)).expect("add A");
    accounts.add(account("account-b", false)).expect("add B");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let mut providers = test_provider_registry();
    let row = |slug: &str| DiscoveredModel {
        slug: slug.to_owned(),
        display_name: slug.to_owned(),
        context_window: None,
        max_output_tokens: None,
        description: None,
        default_effort: None,
        supported_efforts: Vec::new(),
        visible: true,
        priority: None,
        use_responses_lite: Some(true),
        extensions: None,
    };
    providers.replace_discovered_models(
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        vec![row("a-only")],
        1,
    );
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    let (sink, mut frames) = channel_sink();
    for (command_id, alias, previous) in [
        ("switch-to-b", "account-b", "a-only"),
        ("switch-back-to-a", "account-a", "b-only"),
    ] {
        if alias == "account-a" {
            providers.replace_discovered_models(
                OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
                vec![row("b-only")],
                2,
            );
        }
        handle_set_active(
            &store,
            &mut accounts,
            &snapshot,
            None,
            &mut providers,
            &mut pending,
            SetActiveJob {
                command_id: command_id.to_owned(),
                alias: alias.to_owned(),
                route: LoginRoute {
                    request_id: RequestId::new(command_id),
                    sink: Arc::clone(&sink),
                },
            },
        )
        .await;
        assert!(matches!(
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                .await
                .expect("set-active deadline"),
            Some(WireFrame::Response {
                body: ResponseBody::AccountSetActive { .. },
                ..
            })
        ));
        let summary = providers
            .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
            .expect("summary");
        assert!(
            !summary.models.contains(&previous.to_owned()),
            "{previous} must disappear at the switch boundary"
        );
        assert_eq!(summary.models.len(), 6, "only static Lite rows remain");
        assert!(matches!(
            summary.inventory,
            haider_rpc::ModelInventoryWire::Static
        ));
        assert_eq!(
            pending.next_ready(&HashSet::new()).as_deref(),
            Some(OPENAI_OAUTH_PROVIDER_NAME)
        );
        assert_eq!(
            active_catalog_cache_key(OPENAI_OAUTH_PROVIDER_NAME, &accounts, &providers),
            Some(ProviderModelCacheKey::for_account(
                OPENAI_OAUTH_PROVIDER_NAME,
                accounts
                    .get(&CredentialAlias::new(alias))
                    .expect("active descriptor")
            ))
        );
    }
    providers.replace_discovered_models(
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        vec![row("a-refetched")],
        3,
    );
    let models = providers
        .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
        .expect("A summary after refetch")
        .models;
    assert!(models.contains(&"a-refetched".to_owned()));
    assert_eq!(models.len(), 7);
}

/// Astra B1: a Kimi Code home source names the credential SOURCE
/// (`kimi:<source suffix>`), not the account. A different account signing in
/// at the same source (the credential digest changes)
/// must start a new catalog: the previous account's live rows are cleared, a
/// late completion started under A's key is fenced, A's durable row is never
/// read under B's key after a restart, and this holds whether or not the
/// sweep manages to delete A's row. An unchanged source re-read keeps its
/// catalog.
/// MUTATION CHECK: omit the incarnation from the key; A and B collide.
#[tokio::test]
async fn same_source_account_replacement_never_serves_the_previous_accounts_rows() {
    let kimi = haider_provider::KIMI_OAUTH_PROVIDER_NAME;
    let row = |slug: &str| DiscoveredModel {
        slug: slug.into(),
        display_name: slug.into(),
        context_window: None,
        max_output_tokens: None,
        description: None,
        default_effort: None,
        supported_efforts: Vec::new(),
        visible: true,
        priority: None,
        use_responses_lite: None,
        extensions: None,
    };
    let source_account = |captured_at: u64, credential: &str| CredentialDescriptor {
        incarnation: 0,
        credential_digest: Some(format!("synthetic-credential-{credential}")),
        alias: CredentialAlias::new("kimi-code-home"),
        provider: kimi.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "kimi:0123456789abcdef".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: Some(AccountIdentity {
            subject_hash: None,
            email: None,
            display_name: Some("Kimi Code subscription".into()),
            account_id: Some("kimi:0123456789abcdef".into()),
            plan: None,
            issuer: Some("https://auth.kimi.com".into()),
            captured_at,
            verified: false,
        }),
        created_at_ms: None,
    };
    let registry = || {
        ProviderRegistry::new(
            Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
            initial_provider_profiles(
                &std::collections::BTreeSet::from([kimi.to_owned()]),
                "unused",
            ),
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("provider registry")
    };
    let has_row = |providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>| {
        providers
            .summary(kimi, &|_| true)
            .expect("kimi summary")
            .models
            .contains(&"a-only".to_owned())
    };

    for prune_succeeds in [true, false] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let mut providers = registry();
        let mut accounts = memory_accounts();
        accounts.add(source_account(1_000, "A")).expect("account A");
        let key_a = ProviderModelCacheKey::for_account(
            kimi,
            accounts
                .get(&CredentialAlias::new("kimi-code-home"))
                .expect("A"),
        );
        let producer_a = catalog_producer("test-profile", kimi, &accounts, &providers)
            .expect("A catalog producer");
        store
            .put_provider_models(key_a.clone().into(), "[]".into(), Some("a-etag".into()), 1)
            .await
            .expect("A's durable catalog");
        providers.replace_discovered_models(kimi.to_owned(), vec![row("a-only")], 1);
        let mut pending = AutomaticCatalogDiscoveryQueue::new(true);

        // An unchanged source re-read is the same account: nothing moves.
        let before = accounts.list().to_vec();
        accounts
            .replace(source_account(1_000, "A"))
            .expect("unchanged re-read");
        finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending)
            .await;
        assert!(has_row(&providers), "an unchanged source keeps its catalog");
        assert!(refresh_completion_is_current(
            &producer_a,
            "test-profile",
            &accounts,
            &providers
        ));

        // Account B signs in at the same source: the file is rewritten.
        if !prune_succeeds {
            store
                .clone()
                .close()
                .await
                .expect("close store: the sweep will fail");
        }
        let before = accounts.list().to_vec();
        accounts
            .replace(source_account(1_000, "B"))
            .expect("account B at the same source");
        finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending)
            .await;
        let key_b = ProviderModelCacheKey::for_account(
            kimi,
            accounts
                .get(&CredentialAlias::new("kimi-code-home"))
                .expect("B"),
        );
        let producer_b = catalog_producer("test-profile", kimi, &accounts, &providers)
            .expect("B catalog producer");
        assert_ne!(
            key_a, key_b,
            "a same-source account replacement is a new catalog"
        );
        assert!(
            !has_row(&providers),
            "A's live rows are gone at the replacement"
        );
        assert!(
            !refresh_completion_is_current(&producer_a, "test-profile", &accounts, &providers),
            "a flight started under A's key is fenced after the replacement"
        );
        assert!(refresh_completion_is_current(
            &producer_b,
            "test-profile",
            &accounts,
            &providers
        ));

        // Restart hydration reads B's key only.
        let reopened = if prune_succeeds {
            store.clone()
        } else {
            open_store(dir.path()).await
        };
        assert!(
            reopened
                .provider_models(key_b.clone().into())
                .await
                .expect("B hydration read")
                .is_none(),
            "restart never hydrates A's rows as B's (prune_succeeds={prune_succeeds})"
        );
        assert_eq!(
            reopened
                .provider_models(key_a.clone().into())
                .await
                .expect("A row read")
                .is_some(),
            !prune_succeeds,
            "a successful sweep deletes A's row; a failed one leaves it unreadable"
        );
        reopened.close().await.expect("close");

        // A removed alias can later be reused with byte-identical source
        // content. Its retired producer must still be rejected, including
        // when the earlier prune failed.
        accounts
            .remove(&CredentialAlias::new("kimi-code-home"))
            .expect("remove B");
        accounts
            .add(source_account(1_000, "B"))
            .expect("re-add same alias and bytes");
        assert!(!refresh_completion_is_current(
            &producer_b,
            "test-profile",
            &accounts,
            &providers
        ));
    }
}

/// A login whose provider returns no account coordinate (Kimi, Grok without
/// an ID token, Anthropic) gets a synthetic identity from its grant: stable
/// across refresh of that grant, distinct for every new login, and Anthropic
/// keeps its released spelling.
#[test]
fn grant_identity_is_a_per_login_account_boundary() {
    let grant = |access: &[u8]| haider_accounts::OAuthIdentityV1 {
        subject_hash: blake3::hash(access).to_hex().to_string(),
        display_identity: "Kimi Code subscription".into(),
    };
    let kimi = haider_provider::KIMI_OAUTH_PROVIDER_NAME;
    let first =
        crate::oauth::grant_account_identity(kimi, "https://auth.kimi.com", &grant(b"a"), 1);
    let again =
        crate::oauth::grant_account_identity(kimi, "https://auth.kimi.com", &grant(b"a"), 1);
    let other =
        crate::oauth::grant_account_identity(kimi, "https://auth.kimi.com", &grant(b"b"), 2);
    assert_eq!(first, again);
    assert_ne!(first.account_id, other.account_id);
    assert!(
        first
            .account_id
            .as_deref()
            .is_some_and(|id| id.starts_with("kimi-oauth:grant-"))
    );
    let anthropic = crate::oauth::grant_account_identity(
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        "https://claude.ai",
        &grant(b"a"),
        1,
    );
    assert!(
        anthropic
            .account_id
            .as_deref()
            .is_some_and(|id| id.starts_with("anthropic:") && !id.contains("grant"))
    );
}

#[tokio::test]
async fn new_active_alias_clears_fetched_rows_but_inactive_replacement_does_not() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut providers = test_provider_registry();
    let mut accounts = memory_accounts();
    let descriptor = |alias: &str, identity: &str, active: bool| CredentialDescriptor {
        incarnation: 0,
        // This fixture uses `identity` as the synthetic credential bytes.
        credential_digest: Some(blake3::hash(identity.as_bytes()).to_hex().to_string()),
        alias: CredentialAlias::new(alias),
        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: identity.into(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let row = |slug: &str| DiscoveredModel {
        slug: slug.into(),
        display_name: slug.into(),
        context_window: None,
        max_output_tokens: None,
        description: None,
        default_effort: None,
        supported_efforts: Vec::new(),
        visible: true,
        priority: None,
        use_responses_lite: Some(true),
        extensions: None,
    };
    accounts
        .add(descriptor("a", "identity-a", true))
        .expect("A");
    accounts
        .add(descriptor("retired", "old", false))
        .expect("retired");
    providers.replace_discovered_models(OPENAI_OAUTH_PROVIDER_NAME.into(), vec![row("a-only")], 1);
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);

    let before = accounts.list().to_vec();
    accounts
        .replace(descriptor("retired", "new", false))
        .expect("replace inactive");
    finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending).await;
    assert!(
        providers
            .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
            .expect("active summary")
            .models
            .contains(&"a-only".into())
    );

    let before = accounts.list().to_vec();
    accounts
        .replace(descriptor("a", "identity-a", true))
        .expect("same identity re-login");
    finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending).await;
    assert!(
        providers
            .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
            .expect("same identity summary")
            .models
            .contains(&"a-only".into())
    );

    let before = accounts.list().to_vec();
    accounts
        .add(descriptor("b", "identity-b", true))
        .expect("new active B");
    finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending).await;
    let summary = providers
        .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
        .expect("B summary");
    assert!(!summary.models.contains(&"a-only".into()));
    assert_eq!(
        summary.models.len(),
        6,
        "only static provider truth remains"
    );
    providers.models_unavailable(OPENAI_OAUTH_PROVIDER_NAME, "synthetic 403".into());
    let failed = providers
        .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
        .expect("failed B summary");
    assert!(
        !failed.models.contains(&"a-only".into()),
        "failed B refresh cannot revive A"
    );

    providers.replace_discovered_models(OPENAI_OAUTH_PROVIDER_NAME.into(), vec![row("b-only")], 2);
    let old_b_key = ProviderModelCacheKey::for_account(
        OPENAI_OAUTH_PROVIDER_NAME,
        accounts
            .get(&CredentialAlias::new("b"))
            .expect("B descriptor"),
    );
    store
        .put_provider_models(old_b_key.clone().into(), "[]".into(), None, 2)
        .await
        .expect("seed B cache");
    let before = accounts.list().to_vec();
    accounts
        .replace(descriptor("b", "different-identity", true))
        .expect("reimport other identity");
    finish_catalog_account_mutation(&store, &before, &accounts, &mut providers, &mut pending).await;
    assert!(
        !providers
            .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
            .expect("new identity summary")
            .models
            .contains(&"b-only".into())
    );
    assert!(
        store
            .provider_models(old_b_key.into())
            .await
            .expect("old B cache read")
            .is_none()
    );
}

#[tokio::test]
async fn fresh_anthropic_oauth_add_keeps_claude_selectable_after_models_403() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let providers = test_provider_registry();
    providers.clear_discovered_models(ANTHROPIC_OAUTH_PROVIDER_NAME);
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let vault = Arc::new(MemoryVault::new());
    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Err(CatalogError::Unavailable {
                reason: "synthetic /v1/models (403)".into(),
            })),
        ])),
    });
    let broker_vault = vault.clone() as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let (mut actor, broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: vault as Arc<dyn Vault>,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management.clone()),
            device_discovery: DeviceDiscoverySnapshot::new(false),
            profile_id: "fresh-anthropic-oauth".into(),
            default_model: "unused".into(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: RefreshFenceRegistry::default(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            CredentialBroker::new(
                broker_vault,
                crate::oauth::isolated_oauth_catalog_for_test(),
                broker_snapshot,
                commands,
            )
        },
        discoverer.clone() as Arc<dyn ProviderModelDiscoverer>,
        Arc::new(UnreachableGcloud),
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
    )
    .expect("fresh subscription actor");

    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
        "https://claude.ai".into(),
        "9d1c250a-e61b-44d9-88ed-5944d1962f5e".into(),
        None,
        "Bearer".into(),
        Zeroizing::new(b"synthetic-anthropic-access".to_vec()),
        None,
        u64::MAX - 1,
        Some(u64::MAX),
        vec!["user:inference".into()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "synthetic-subject".into(),
            display_identity: "synthetic@example.invalid".into(),
        },
        1,
    )
    .expect("synthetic OAuth bundle");
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "fresh-anthropic-oauth-add".into(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
            display_alias: "fresh-claude".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                ANTHROPIC_OAUTH_PROVIDER_NAME,
                "fresh-claude",
                bundle,
            )),
            route: LoginRoute {
                request_id: RequestId::new("fresh-anthropic-oauth-add"),
                sink,
            },
        })))
        .await
        .expect("OAuth add handoff");
    let added = tokio::time::timeout(Duration::from_secs(10), frames.recv())
        .await
        .expect("OAuth add response deadline")
        .expect("OAuth add response");
    let WireFrame::Response {
        body: ResponseBody::AccountAdd { descriptor },
        ..
    } = added
    else {
        panic!("unexpected OAuth add response: {added:?}");
    };
    broker
        .resolve(&descriptor)
        .await
        .unwrap_or_else(|error| panic!("synthetic OAuth credential should resolve: {error:?}"));
    tokio::time::timeout(Duration::from_secs(10), discoverer.started.notified())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "queued /v1/models request; current summary: {:?}",
                management.read().expect("management view").providers
            )
        });
    discoverer.release.notify_one();
    let provider = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let view = management.read().expect("management view");
            let provider = view
                .providers
                .into_iter()
                .find(|row| row.provider == ANTHROPIC_OAUTH_PROVIDER_NAME)
                .expect("Anthropic OAuth summary");
            if matches!(
                provider.inventory,
                haider_rpc::ModelInventoryWire::Unavailable { .. }
            ) {
                break provider;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("failed model-list publication");
    assert_eq!(
        provider.availability,
        haider_rpc::ProviderAvailabilityWire::Available
    );
    assert!(provider.models.contains(&"claude-fable-5-1".into()));
    assert!(provider.model_details.iter().any(|row| {
        row.name == "claude-fable-5-1"
            && row.source == Some(haider_rpc::ModelDetailSourceWire::Static)
    }));
    assert!(
        discoverer
            .seen
            .lock()
            .expect("recorded discovery")
            .iter()
            .any(|(source, token, _)| {
                source.endpoint().ends_with("/v1/models")
                    && token.as_deref() == Some("synthetic-anthropic-access")
            })
    );

    actor.shutdown().await;
    store.close().await.expect("close");
}

fn identity_for(profile: &str, command: &str) -> LoginIdentity {
    LoginIdentity {
        provider: "anthropic".into(),
        resolved_model: "claude-test".into(),
        display_alias: Some("work".into()),
        physical_alias: physical_alias(profile, "anthropic", command),
        replace_existing: false,
    }
}

fn oauth_identity_for(profile: &str, command: &str) -> OAuthAddIdentity {
    OAuthAddIdentity {
        provider: "fake-oauth".into(),
        display_alias: "work-oauth".into(),
        physical_alias: physical_alias(profile, "fake-oauth", command),
        auth_method: "oauth".into(),
        recovery_target: None,
    }
}

fn oauth_bundle() -> haider_accounts::OAuthTokenBundleV1 {
    haider_accounts::OAuthTokenBundleV1::new(
        "fake-oauth".into(),
        "http://127.0.0.1:32109".into(),
        "fake-audience".into(),
        Some("fake-api-resource".into()),
        "Bearer".into(),
        Zeroizing::new(b"OAUTH_ACCESS_RECEIPT_SENTINEL_1fa2".to_vec()),
        Some(Zeroizing::new(
            b"OAUTH_REFRESH_RECEIPT_SENTINEL_9c31".to_vec(),
        )),
        u64::MAX - 1,
        Some(u64::MAX),
        vec!["openid".into(), "inference".into()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "verified-subject".into(),
            display_identity: "person@example.invalid".into(),
        },
        1,
    )
    .expect("OAuth bundle")
}

// MUTATION CHECK (W5a/B6a provider dispatch): remove either native API-key
// arm from `build_account_provider`. Expected failure: OpenAI or Gemini
// resolution returns InvalidArgument before capabilities identify the native
// adapter.
#[tokio::test]
async fn production_account_factory_dispatches_native_api_key_providers() {
    let validator = ProviderCredentialValidator;
    assert!(validator.supports(ANTHROPIC_PROVIDER_NAME));
    assert!(validator.supports(OPENAI_PROVIDER_NAME));
    assert!(validator.supports(GEMINI_PROVIDER_NAME));
    assert!(
        !validator.supports(OPENAI_COMPATIBLE_PROVIDER_NAME),
        "W5c must first carry base_url into compatible login validation"
    );

    let vault = Arc::new(MemoryVault::default());
    let anthropic_alias = CredentialAlias::new("anthropic-dispatch");
    let openai_alias = CredentialAlias::new("openai-dispatch");
    let gemini_alias = CredentialAlias::new("gemini-dispatch");
    let compatible_alias = CredentialAlias::new("compatible-dispatch");
    vault
        .put(&anthropic_alias, b"anthropic-fixture-secret")
        .unwrap_or_else(|error| panic!("{error:?}"));
    vault
        .put(&openai_alias, b"openai-fixture-secret")
        .unwrap_or_else(|error| panic!("{error:?}"));
    vault
        .put(&gemini_alias, b"gemini-fixture-secret")
        .unwrap_or_else(|error| panic!("{error:?}"));
    vault
        .put(&compatible_alias, b"compatible-fixture-secret")
        .unwrap_or_else(|error| panic!("{error:?}"));
    let snapshot = Arc::new(StdMutex::new(vec![
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: anthropic_alias.clone(),
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "anthropic fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: openai_alias.clone(),
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "openai fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: gemini_alias.clone(),
            provider: GEMINI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "gemini fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: compatible_alias.clone(),
            provider: OPENAI_COMPATIBLE_PROVIDER_NAME.into(),
            base_url: Some("http://127.0.0.1:11434".into()),
            auth_method: AuthMethod::ApiKey,
            identity: "compatible fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
    ]));
    let factory = AccountsProviderFactory::new(
        snapshot,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let metadata = |provider: &str, model: &str| haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/haider-provider-dispatch".into(),
        provider: provider.into(),
        account_alias: None,
        model_catalog_key: None,
        model: model.into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };

    let openai = factory
        .resolve_for_turn(&metadata(OPENAI_PROVIDER_NAME, "gpt-5-test"))
        .await
        .unwrap_or_else(|error| panic!("openai dispatch: {error:?}"));
    let same_openai = factory
        .resolve_for_turn(&metadata(OPENAI_PROVIDER_NAME, "gpt-5-test"))
        .await
        .unwrap_or_else(|error| panic!("second openai dispatch: {error:?}"));
    let other_openai_model = factory
        .resolve_for_turn(&metadata(OPENAI_PROVIDER_NAME, "gpt-5-other"))
        .await
        .unwrap_or_else(|error| panic!("other-model openai dispatch: {error:?}"));
    let anthropic = factory
        .resolve_for_turn(&metadata(ANTHROPIC_PROVIDER_NAME, "claude-test"))
        .await
        .unwrap_or_else(|error| panic!("anthropic dispatch: {error:?}"));
    let gemini = factory
        .resolve_for_turn(&metadata(GEMINI_PROVIDER_NAME, "gemini-2.5-flash"))
        .await
        .unwrap_or_else(|error| panic!("gemini dispatch: {error:?}"));
    let compatible = factory
        .resolve_for_turn(&metadata(OPENAI_COMPATIBLE_PROVIDER_NAME, "llama-test"))
        .await
        .unwrap_or_else(|error| panic!("compatible dispatch: {error:?}"));

    assert_eq!(
        openai.provider.capabilities().await.provider,
        OPENAI_PROVIDER_NAME
    );
    assert_eq!(openai.account_alias.as_deref(), Some(openai_alias.as_str()));
    assert!(
        Arc::ptr_eq(&openai.provider, &same_openai.provider),
        "an exact account adapter configuration reuses the adapter and its reqwest pool"
    );
    assert!(
        !Arc::ptr_eq(&openai.provider, &other_openai_model.provider),
        "a different model is a different adapter configuration"
    );
    assert_eq!(
        anthropic.provider.capabilities().await.provider,
        ANTHROPIC_PROVIDER_NAME
    );
    assert_eq!(
        anthropic.account_alias.as_deref(),
        Some(anthropic_alias.as_str())
    );
    assert_eq!(
        gemini.provider.capabilities().await.provider,
        GEMINI_PROVIDER_NAME
    );
    assert_eq!(gemini.account_alias.as_deref(), Some(gemini_alias.as_str()));
    assert_eq!(
        compatible.provider_name, OPENAI_COMPATIBLE_PROVIDER_NAME,
        "successful resolution pins the compatible dispatch arm"
    );
    assert_eq!(
        compatible.account_alias.as_deref(),
        Some(compatible_alias.as_str())
    );
}

/// MUTATION CHECK: route a pinned session through `active_for_provider`.
/// The mutable active alias then replaces the exact inactive alias below.
#[tokio::test]
async fn selected_session_account_bypasses_mutable_active_account() {
    let selected_alias = CredentialAlias::new("selected-openai");
    let active_alias = CredentialAlias::new("active-openai");
    let selected = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: selected_alias.clone(),
        provider: OPENAI_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "selected fixture".into(),
        status: CredentialStatus::Ok,
        active: false,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let active = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: active_alias,
        identity: "active fixture".into(),
        active: true,
        ..selected.clone()
    };
    let factory = AccountsProviderFactory::new(
        Arc::new(StdMutex::new(vec![active, selected])),
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let resolved = factory
        .resolve_selected_account(OPENAI_PROVIDER_NAME, selected_alias.as_str())
        .await
        .expect("selected account resolves");
    assert_eq!(resolved.descriptor.alias, selected_alias);
    assert!(resolved.rotation.is_none());
}

pub(super) fn adapter_cache_profile(provider: &str, endpoint: &str) -> ProviderSummaryWire {
    ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        endpoint: Some(endpoint.to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["adapter-cache-model".to_owned()],
        model_details: Vec::new(),
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::ApiKey],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("adapter-cache-model".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

pub(super) fn adapter_cache_descriptor(provider: &str, alias: &str) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(alias),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: format!("{provider} adapter cache fixture"),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    }
}

fn build_cached_adapter(
    builder: &ProductionAccountBuilder,
    vault: &MemoryVault,
    profile: &ProviderSummaryWire,
    descriptor: &CredentialDescriptor,
    registry: &Arc<haider_provider::GeminiCacheRegistry>,
) -> Arc<dyn Provider> {
    builder
        .build_tuned_with_cache(
            Some(profile),
            descriptor,
            vault
                .resolve(&descriptor.alias)
                .expect("resolve adapter cache credential"),
            "adapter-cache-model",
            &ProviderTuning::default(),
            None,
            Arc::clone(registry),
        )
        .expect("build cached custom adapter")
}

#[test]
fn production_adapter_cache_separates_policy_and_credential_configurations() {
    let builder = ProductionAccountBuilder::default();
    let vault = MemoryVault::default();
    let descriptor = adapter_cache_descriptor("adapter-policy", "adapter-policy-key");
    vault
        .put(&descriptor.alias, b"adapter-policy-secret")
        .expect("seed adapter policy key");
    let registry = Arc::new(haider_provider::GeminiCacheRegistry::default());
    let trusted_lan = adapter_cache_profile("adapter-policy", "http://127.0.0.1:11434/v1");
    let azure = adapter_cache_profile(
        "adapter-policy",
        "https://adapterpolicy.openai.azure.com/openai/v1",
    );

    let first = build_cached_adapter(&builder, &vault, &trusted_lan, &descriptor, &registry);
    let same = build_cached_adapter(&builder, &vault, &trusted_lan, &descriptor, &registry);
    let different_policy = build_cached_adapter(&builder, &vault, &azure, &descriptor, &registry);
    let mut slower_open = trusted_lan.clone();
    slower_open.response_open_timeout_ms = Some(75_000);
    slower_open.chunk_idle_timeout_ms = Some(95_000);
    slower_open.semantic_progress_timeout_ms = Some(305_000);
    let different_timeout =
        build_cached_adapter(&builder, &vault, &slower_open, &descriptor, &registry);

    assert!(Arc::ptr_eq(&first, &same));
    assert!(
        !Arc::ptr_eq(&first, &different_policy),
        "TrustedLan/Bearer and strict Azure/api-key configurations need distinct guarded clients"
    );
    assert!(
        !Arc::ptr_eq(&first, &different_timeout),
        "the typed profile response-open budget needs a distinct retained adapter"
    );
    assert_eq!(
        openai_transport_config(Some(&slower_open)).response_open_timeout,
        Duration::from_secs(75)
    );
    assert_eq!(
        openai_transport_config(Some(&slower_open)).chunk_idle_timeout,
        Duration::from_secs(95)
    );
    assert_eq!(
        openai_transport_config(Some(&slower_open)).semantic_progress_timeout,
        Duration::from_secs(305)
    );
    vault
        .put(&descriptor.alias, b"rotated-adapter-policy-secret")
        .expect("rotate adapter policy key");
    let rotated_credential =
        build_cached_adapter(&builder, &vault, &trusted_lan, &descriptor, &registry);
    assert!(
        !Arc::ptr_eq(&first, &rotated_credential),
        "the same alias with new credential material needs a distinct adapter"
    );
}

#[test]
fn production_adapter_cache_is_lru_bounded_for_custom_endpoints() {
    let builder = ProductionAccountBuilder::with_cache_capacity(2);
    let vault = MemoryVault::default();
    let registry = Arc::new(haider_provider::GeminiCacheRegistry::default());
    let first_descriptor = adapter_cache_descriptor("adapter-cap-a", "adapter-cap-a-key");
    let second_descriptor = adapter_cache_descriptor("adapter-cap-b", "adapter-cap-b-key");
    let third_descriptor = adapter_cache_descriptor("adapter-cap-c", "adapter-cap-c-key");
    for descriptor in [&first_descriptor, &second_descriptor, &third_descriptor] {
        vault
            .put(&descriptor.alias, b"adapter-cap-secret")
            .expect("seed adapter cap key");
    }
    let first_profile = adapter_cache_profile("adapter-cap-a", "http://127.0.0.1:11431/v1");
    let second_profile = adapter_cache_profile("adapter-cap-b", "http://127.0.0.1:11432/v1");
    let third_profile = adapter_cache_profile("adapter-cap-c", "http://127.0.0.1:11433/v1");

    let first = build_cached_adapter(
        &builder,
        &vault,
        &first_profile,
        &first_descriptor,
        &registry,
    );
    let second = build_cached_adapter(
        &builder,
        &vault,
        &second_profile,
        &second_descriptor,
        &registry,
    );
    let first_again = build_cached_adapter(
        &builder,
        &vault,
        &first_profile,
        &first_descriptor,
        &registry,
    );
    assert!(Arc::ptr_eq(&first, &first_again), "cache hit refreshes LRU");

    let _third = build_cached_adapter(
        &builder,
        &vault,
        &third_profile,
        &third_descriptor,
        &registry,
    );
    assert_eq!(builder.cached_adapter_count().expect("cache size"), 2);
    let rebuilt_second = build_cached_adapter(
        &builder,
        &vault,
        &second_profile,
        &second_descriptor,
        &registry,
    );
    assert!(
        !Arc::ptr_eq(&second, &rebuilt_second),
        "the least-recent custom endpoint was evicted at the count cap"
    );
    assert_eq!(builder.cached_adapter_count().expect("cache size"), 2);
}

/// WH1 factory half — the named DeepSeek API-key pair constructs through
/// the dedicated compatible adapter surface; OAuth cannot cross-wire it.
#[test]
fn wh1_deepseek_factory_builds_api_key_adapter() {
    let validator = ProviderCredentialValidator;
    assert!(validator.supports(DEEPSEEK_PROVIDER_NAME));
    let vault = MemoryVault::default();
    let alias = CredentialAlias::new("deepseek-factory");
    vault
        .put(&alias, b"DEEPSEEK_FACTORY_KEY_SENTINEL_7ad1")
        .expect("store DeepSeek factory key");
    let adapter = build_account_provider(
        DEEPSEEK_PROVIDER_NAME,
        None,
        None,
        AuthMethod::ApiKey,
        vault.resolve(&alias).expect("resolve DeepSeek key"),
        "deepseek-reasoner",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    )
    .expect("build DeepSeek adapter");
    assert_eq!(
        adapter.credential_surface(),
        haider_provider::ProviderCredentialSurface::ApiKey
    );

    let oauth = build_account_provider(
        DEEPSEEK_PROVIDER_NAME,
        None,
        None,
        AuthMethod::OAuth,
        vault.resolve(&alias).expect("resolve DeepSeek key again"),
        "deepseek-reasoner",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    );
    let Err(oauth) = oauth else {
        panic!("DeepSeek OAuth must not cross-wire");
    };
    assert_eq!(oauth.code, ErrorCode::InvalidArgument);
}

/// MUTATION CHECK: omit the `haider-code` builder dispatch or admit OAuth.
/// Expected runtime failure: an API-key account cannot construct its fixed
/// adapter, or an unsupported OAuth credential cross-wires into it.
#[test]
fn haider_code_factory_builds_only_the_api_key_adapter() {
    let validator = ProviderCredentialValidator;
    assert!(validator.supports(HAIDER_CODE_PROVIDER_NAME));
    let vault = MemoryVault::default();
    let alias = CredentialAlias::new("haider-code-factory");
    vault
        .put(&alias, b"HAIDER_CODE_FACTORY_KEY_SENTINEL_7ad1")
        .expect("store Haider Code factory key");
    let adapter = build_account_provider(
        HAIDER_CODE_PROVIDER_NAME,
        None,
        None,
        AuthMethod::ApiKey,
        vault.resolve(&alias).expect("resolve Haider Code key"),
        "Go",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    )
    .expect("build Haider Code adapter");
    assert_eq!(
        adapter.credential_surface(),
        haider_provider::ProviderCredentialSurface::ApiKey
    );

    let oauth = build_account_provider(
        HAIDER_CODE_PROVIDER_NAME,
        None,
        None,
        AuthMethod::OAuth,
        vault
            .resolve(&alias)
            .expect("resolve Haider Code key again"),
        "Go",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    );
    assert!(matches!(oauth, Err(error) if error.code == ErrorCode::InvalidArgument));
}

/// The production validation path deliberately remains a real provider
/// smoke: it creates the native Gemini adapter and sends the one-token ping
/// built by `validate_provider_api_key`. It is ignored unless explicitly
/// selected with a live key.
///
/// MUTATION CHECK: route Gemini through another adapter, raise max_tokens
/// above one, or surface a provider body in validation errors. Expected
/// RUNTIME failure: the live request shape/behavior changes or the key
/// sentinel appears in the public error assertion.
#[tokio::test]
#[ignore = "live Gemini validator ping; requires HAIDER_LIVE_PROVIDER_TESTS=1"]
async fn validator_ping_uses_real_adapter_and_stores_no_secret_in_errors() {
    if std::env::var("HAIDER_LIVE_PROVIDER_TESTS").as_deref() != Ok("1") {
        return;
    }
    let secret = std::env::var("HAIDER_GEMINI_API_KEY").expect("live Gemini API key");
    let model =
        std::env::var("HAIDER_GEMINI_MODEL").unwrap_or_else(|_| "gemini-2.5-flash".to_owned());
    let result = ProviderCredentialValidator
        .validate(GEMINI_PROVIDER_NAME, &model, secret.as_bytes(), None)
        .await;
    if let Err(error) = &result {
        assert!(!error.message.contains(&secret));
    }
    result.expect("live Gemini one-token validation ping");
}

/// MUTATION CHECK (W5g-5b): remove the profile API-family dispatch arm from
/// `build_account_provider`. Expected runtime failure: resolving
/// `custom-llama` returns "no account-backed adapter" instead of constructing
/// the compatible adapter from the stored profile origin.
///
/// MUTATION CHECK: prefer the credential descriptor's `base_url` over the
/// profile endpoint. Expected runtime failure: construction rejects the
/// descriptor's remote HTTP decoy rather than succeeding with the stored
/// loopback profile origin. The fixed-name assertion also pins the legacy
/// credential-owned fallback.
#[tokio::test]
async fn custom_chat_completions_profile_routes_with_profile_origin_and_legacy_fallback() {
    let provider = "custom-llama";
    let alias = CredentialAlias::new("custom-llama-key");
    let descriptor = CredentialDescriptor {
        incarnation: 90042,
        credential_digest: None,
        alias: alias.clone(),
        provider: provider.to_owned(),
        base_url: Some("http://203.0.113.7/v1".to_owned()),
        auth_method: AuthMethod::ApiKey,
        identity: "custom fixture".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: Some(42),
    };
    let summary = ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        endpoint: Some("http://127.0.0.1:11434/v1".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["llama-fixture".to_owned()],
        model_details: vec![
            ModelDetailWire {
                source: None,
                name: "llama-fixture".to_owned(),
                display_name: None,
                context_window: Some(131_072),
                max_output_tokens: Some(16_384),
                max_output_tokens_source: None,
                supported_efforts: Vec::new(),
                default_effort: None,
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
            ModelDetailWire {
                source: None,
                name: "llama-other".to_owned(),
                display_name: None,
                context_window: Some(65_536),
                max_output_tokens: Some(16_384),
                max_output_tokens_source: None,
                supported_efforts: Vec::new(),
                default_effort: None,
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
        ],
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::ApiKey],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("llama-fixture".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    };
    assert_eq!(
        account_openai_compatible_base_url(
            provider,
            Some(&summary),
            descriptor.base_url.as_deref()
        ),
        Some("http://127.0.0.1:11434/v1"),
        "the registry profile origin outranks credential metadata"
    );
    assert_eq!(
        account_openai_compatible_base_url(
            OPENAI_COMPATIBLE_PROVIDER_NAME,
            Some(&summary),
            descriptor.base_url.as_deref()
        ),
        descriptor.base_url.as_deref(),
        "the fixed-name legacy adapter remains credential-addressed"
    );

    let vault = Arc::new(MemoryVault::default());
    vault
        .put(&alias, b"custom-compatible-fixture-secret")
        .expect("seed custom key");
    let snapshot = Arc::new(StdMutex::new(vec![descriptor]));
    let management =
        ManagementSnapshot::new(0, snapshot.lock().expect("snapshot").clone(), vec![summary]);
    let factory = AccountsProviderFactory::new_with_management(
        snapshot,
        management,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let resolved = factory
        .resolve_for_turn(&haider_protocol::session::SessionMetadataV1 {
            resolved_model: None,
            selection_epoch: None,
            route_reset_epoch: None,
            budget_clamp_notice_epoch: None,
            resolved_route_alias: None,
            resolved_route_seen: false,
            launch_origin: None,
            workspace_allocation: None,
            provider_base_url: None,
            provider_rebind_id: None,
            cwd: "/tmp/custom-family-dispatch".to_owned(),
            provider: provider.to_owned(),
            account_alias: None,
            model_catalog_key: None,
            model: "llama-fixture".to_owned(),
            max_tokens: 64,
            max_tokens_source: None,
            permission_overrides: None,
            interaction_mode: Default::default(),
            system_prompt_version: None,
            title: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            context_economy: Default::default(),
            created_at_ms: 1,
            agent_type: None,
        })
        .await
        .expect("custom family dispatch");
    assert_eq!(resolved.provider_name, provider);
    assert_eq!(resolved.account_alias.as_deref(), Some(alias.as_str()));
    assert_eq!(resolved.account_incarnation, Some(90042));
    assert_eq!(resolved.context_window, Some(131_072));
    assert_eq!(
        factory.model_context_window(provider, "not-in-the-catalog", Some(alias.as_str())),
        None,
        "context windows are exact provider/model catalog facts, never fallbacks"
    );
}

/// Catalogs that declare no window (Anthropic subscription and API, Gemini,
/// DeepSeek) still give the daemon a compaction threshold: the projection
/// falls back to the single pinned limits table. Anthropic's 1M windows for
/// Opus 5.5 and Sonnet 4.6 are the documented default without a beta header
/// (platform.claude.com/docs/en/build-with-claude/context-windows, checked
/// 2026-09-25).
/// MUTATION CHECK: drop the `static_model_limits` fallback in
/// `model_detail_wire`; every window below becomes None and no automatic
/// compaction threshold exists for these sessions.
#[tokio::test]
async fn undeclared_catalog_windows_still_yield_a_daemon_compaction_threshold() {
    let windowless = |slug: &str| haider_provider::DiscoveredModel {
        slug: slug.to_owned(),
        display_name: slug.to_owned(),
        context_window: None,
        max_output_tokens: None,
        description: None,
        default_effort: None,
        supported_efforts: Vec::new(),
        visible: true,
        priority: None,
        use_responses_lite: None,
        extensions: None,
    };
    let model_source = Arc::new(CachedProviderModelSource::default());
    let cases = [
        // A fetched Anthropic subscription row with no window (the remote
        // metadata replaces the static row) and a static-only row.
        (
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            "claude-opus-5-5",
            1_000_000_u64,
        ),
        (
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            "claude-sonnet-4-6",
            1_000_000,
        ),
        (ANTHROPIC_PROVIDER_NAME, "claude-sonnet-4-6", 1_000_000),
        (
            haider_provider::GEMINI_PROVIDER_NAME,
            "gemini-3.7-flash",
            1_048_576,
        ),
        (
            haider_provider::DEEPSEEK_PROVIDER_NAME,
            "deepseek-v4-flash",
            1_000_000,
        ),
    ];
    let descriptors = [
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        ANTHROPIC_PROVIDER_NAME,
        haider_provider::GEMINI_PROVIDER_NAME,
        haider_provider::DEEPSEEK_PROVIDER_NAME,
    ]
    .into_iter()
    .map(|provider| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,

        alias: CredentialAlias::new(format!("window-{provider}")),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: if provider == ANTHROPIC_OAUTH_PROVIDER_NAME {
            AuthMethod::OAuth
        } else {
            AuthMethod::ApiKey
        },
        identity: "window-fixture".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    })
    .collect::<Vec<_>>();
    for descriptor in &descriptors {
        let provider = descriptor.provider.as_str();
        let models = cases
            .iter()
            // anthropic-oauth sonnet-4-6 stays a static-only row.
            .filter(|(case_provider, model, _)| {
                *case_provider == provider
                    && !(provider == ANTHROPIC_OAUTH_PROVIDER_NAME && *model == "claude-sonnet-4-6")
            })
            .map(|(_, model, _)| windowless(model))
            .collect::<Vec<_>>();
        model_source.replace(
            provider.to_owned(),
            ProviderInventory::Fetched {
                owner: Some(ProviderModelCacheKey::for_account(provider, descriptor)),
                models,
                fetched_at_ms: 1,
            },
        );
    }
    let registry = ProviderRegistry::new(
        Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
        initial_provider_profiles(
            &cases
                .iter()
                .map(|(provider, _, _)| (*provider).to_owned())
                .collect(),
            "claude-opus-5-5",
        ),
        model_source,
    )
    .expect("provider registry");
    let summaries = registry.summaries(&|_| true);
    let management = ManagementSnapshot::new(0, descriptors.clone(), Vec::new());
    management.publish(
        0,
        descriptors.clone(),
        summaries,
        registry.catalog_owners(),
        registry.catalog_profiles(),
    );
    let factory = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(descriptors)),
        management,
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    for (provider, model, expected_window) in cases {
        let window = factory.model_context_window(provider, model, None);
        assert_eq!(
            window,
            Some(expected_window),
            "{provider}/{model} must project its pinned window"
        );
        let reserved = haider_provider::static_model_limits(provider, model).max_output_tokens;
        let threshold = haider_core::context_soft_threshold_tokens(expected_window, reserved);
        assert!(
            threshold.is_some_and(|tokens| tokens > 0 && tokens < expected_window),
            "{provider}/{model} has an automatic compaction threshold: {threshold:?}"
        );
    }
}

/// MUTATION CHECK: skip the active-credential proof, accept an equal/smaller
/// target window, or forget to build the promotion lane. Expected runtime
/// failure: an unusable target resolves or the valid larger target disappears.
#[tokio::test]
async fn compaction_promotion_factory_requires_signed_in_strictly_larger_same_provider_lane() {
    check_compaction_promotion_policy(false).await;
}

#[tokio::test]
async fn configured_unverified_is_excluded_from_compaction_promotion() {
    check_compaction_promotion_policy(true).await;
}

async fn check_compaction_promotion_policy(unverified: bool) {
    let provider = "promotion-fixture";
    let alias = CredentialAlias::new("promotion-fixture-key");
    let summary = ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        endpoint: Some("http://127.0.0.1:11434/v1".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["model-small".to_owned(), "model-large".to_owned()],
        model_details: vec![
            ModelDetailWire {
                source: None,
                name: "model-small".to_owned(),
                display_name: None,
                context_window: Some(32_000),
                max_output_tokens: Some(8_192),
                max_output_tokens_source: None,
                supported_efforts: Vec::new(),
                default_effort: None,
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
            ModelDetailWire {
                source: None,
                name: "model-large".to_owned(),
                display_name: None,
                context_window: Some(128_000),
                max_output_tokens: Some(32_768),
                max_output_tokens_source: None,
                supported_efforts: Vec::new(),
                default_effort: None,
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
        ],
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::ApiKey],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("model-small".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    };
    let mut summary = summary;
    if unverified {
        summary.inventory = haider_rpc::ModelInventoryWire::Configured;
        summary.inventory_authority = haider_rpc::ModelInventoryAuthorityWire::Advisory;
        summary.availability_reason =
            Some("configured (unverified): server returned 404 for /models".into());
    }
    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/compaction-promotion".to_owned(),
        provider: provider.to_owned(),
        account_alias: None,
        model_catalog_key: None,
        model: "model-small".to_owned(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let resilience = |model: &str| AccountsResilienceConfig {
        fallback_chain: Vec::new(),
        promotion_targets: HashMap::from([(
            provider.to_owned(),
            ProviderTargetV1 {
                provider: provider.to_owned(),
                model: Some(model.to_owned()),
            },
        )]),
    };

    let unsigned = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(Vec::new())),
        ManagementSnapshot::new(0, Vec::new(), vec![summary.clone()]),
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    )
    .with_resilience(resilience("model-large"));
    assert!(
        unsigned
            .resolve_compaction_promotion(&metadata)
            .await
            .is_none()
    );

    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "promotion fixture".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let vault = Arc::new(MemoryVault::default());
    vault.put(&alias, b"promotion-secret").expect("seed key");
    let signed = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(vec![descriptor.clone()])),
        ManagementSnapshot::new(0, vec![descriptor], vec![summary]),
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let promoted = signed
        .clone()
        .with_resilience(resilience("model-large"))
        .resolve_compaction_promotion(&metadata)
        .await;
    if unverified {
        assert!(
            promoted.is_none(),
            "configured (unverified) must never be promoted automatically"
        );
        return;
    }
    let promoted = promoted.expect("signed larger promotion");
    assert_eq!(promoted.provider_name, provider);
    assert_eq!(promoted.model, "model-large");
    assert_eq!(promoted.context_window, Some(128_000));
    assert_eq!(promoted.account, alias);
    assert_eq!(
        promoted.cause,
        haider_core::ProviderPairSwitchCause::CompactionGuard
    );

    assert!(
        signed
            .clone()
            .with_resilience(resilience("model-small"))
            .resolve_compaction_promotion(&metadata)
            .await
            .is_none(),
        "the current/equal-window model is not a promotion"
    );
    assert!(
        signed
            .with_resilience(resilience("model-with-unknown-window"))
            .resolve_compaction_promotion(&metadata)
            .await
            .is_none(),
        "unknown catalog windows cannot prove a larger promotion"
    );
}

fn keyless_summary(provider: &str, origin: &str) -> ProviderSummaryWire {
    ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        endpoint: Some(origin.to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["llama3.1:8b".to_owned()],
        model_details: vec![ModelDetailWire {
            source: None,
            name: "llama3.1:8b".to_owned(),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            max_output_tokens_source: None,
            supported_efforts: Vec::new(),
            default_effort: None,
            supported_speeds: Vec::new(),
            supports_thinking_type: None,
            supports_vision: None,
        }],
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: Vec::new(),
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("llama3.1:8b".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

/// LAW (LK1 — keyless auth arm, G4a): an ENABLED custom chat-completions
/// profile whose auth requirement is None resolves a turn provider WITHOUT
/// any stored credential — the synthesized `{provider}-keyless` account with
/// an internal construction handle that never reaches the wire.
/// When the user DOES store a key for the same profile, the stored key wins:
/// resolution returns the vault-backed alias, never the synthesized one.
///
/// MUTATION CHECK: delete the `keyless_account` fallback in
/// `resolve_provider`. Expected runtime failure: the no-credential
/// resolution below reports CredentialMissing.
/// MUTATION CHECK: delete the keyless (empty-auth) arm from
/// `build_account_provider`. Expected runtime failure: both resolutions
/// below report "no account-backed adapter" (the key-requiring arm
/// deliberately excludes empty-auth profiles).
/// MUTATION CHECK: remove `KEYLESS_CONSTRUCTION_TOKEN`. Expected runtime
/// failure: the construction-handle equality below.
#[tokio::test]
async fn lk1_keyless_profile_resolves_placeholder_and_stored_key_wins() {
    let provider = "ollama";
    let origin = "http://127.0.0.1:11434/v1";
    let summary = keyless_summary(provider, origin);
    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/keyless-dispatch".to_owned(),
        provider: provider.to_owned(),
        account_alias: None,
        model_catalog_key: None,
        model: "llama3.1:8b".to_owned(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };

    // The construction token rides the same redacted handle machinery as a
    // secret while the selected no-auth adapter keeps it off the wire.
    assert_eq!(KEYLESS_CONSTRUCTION_TOKEN, b"no-auth");
    let construction = keyless_construction_credential().expect("keyless construction credential");
    assert_eq!(construction.expose_secret(), b"no-auth");

    // NO stored credential anywhere: resolution synthesizes the keyless
    // account instead of failing CredentialMissing.
    let vault = Arc::new(MemoryVault::default());
    let snapshot = Arc::new(StdMutex::new(Vec::new()));
    let management = ManagementSnapshot::new(0, Vec::new(), vec![summary.clone()]);
    let factory = AccountsProviderFactory::new_with_management(
        snapshot,
        management,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let resolver = AccountsAttemptResolver::new(
        factory.clone(),
        metadata.clone(),
        ProviderTuning::default(),
        None,
        true,
    );
    assert!(
        resolver.lockdown,
        "the active keyless provider must freeze the no-gateway-fallback fence"
    );
    let gateway_decision = resolver
        .resolve_fallback(
            &CredentialAlias::new(provider),
            &haider_provider::ProviderError::new(
                ProviderErrorKind::QuotaExhausted,
                "injected endpoint failed",
            ),
        )
        .await
        .expect("keyless fallback decision");
    assert!(
        matches!(gateway_decision, haider_core::ProviderAttemptDecision::Stop),
        "the active no-auth account must never enter the configured gateway chain"
    );
    let poisoned_snapshot = Arc::new(StdMutex::new(Vec::new()));
    let poison_target = Arc::clone(&poisoned_snapshot);
    assert!(
        std::thread::spawn(move || {
            let _guard = poison_target
                .lock()
                .expect("acquire snapshot before poisoning");
            panic!("poison keyless credential snapshot");
        })
        .join()
        .is_err()
    );
    let poisoned_factory = AccountsProviderFactory::new_with_management(
        poisoned_snapshot,
        ManagementSnapshot::new(0, Vec::new(), vec![summary.clone()]),
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    assert!(
        AccountsAttemptResolver::new(
            poisoned_factory,
            metadata.clone(),
            ProviderTuning::default(),
            None,
            true,
        )
        .lockdown,
        "credential-state uncertainty must retain the no-gateway-fallback fence"
    );
    let resolved = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("keyless dispatch");
    assert_eq!(resolved.provider_name, provider);
    assert!(resolved.active_no_auth);
    assert_eq!(
        resolved.account_alias.as_deref(),
        Some(provider),
        "the custom alias is the keyless account/cache scope"
    );
    assert!(resolved.initial_rotation.is_none());

    // The actual keyless route has a synthetic alias even though the
    // session has no explicit account pin. It must still receive an epoch.
    let route_profile = test_store_dir();
    let route_store = haider_store::Store::open(route_profile.path()).expect("route store");
    let route_session = haider_protocol::ids::SessionId::new("keyless-route-session");
    route_store
        .create_session(&haider_store::SessionCreateCommand {
            resolved_model: None,
            command_id: "keyless-route-create".into(),
            request_digest: "keyless-route-digest".into(),
            request_json: "{}".into(),
            session_id: route_session.clone(),
            cwd: metadata.cwd.clone(),
            provider: metadata.provider.clone(),
            model: metadata.model.clone(),
            max_tokens: metadata.max_tokens,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: "test".into(),
            event_id: haider_protocol::ids::EventId::new("keyless-route-created"),
            device_id: haider_protocol::ids::DeviceId::new("keyless-test"),
            model_catalog_key: None,
        })
        .expect("create unpinned keyless session");
    let route_device = haider_protocol::ids::DeviceId::new("keyless-test");
    assert_eq!(
        route_store
            .commit_resolved_route(
                &route_session,
                provider,
                &metadata.model,
                0,
                resolved.account_alias.as_deref(),
                &route_device,
            )
            .expect("keyless route epoch"),
        0
    );

    // A STORED KEY WINS: with an active vault-backed descriptor for the same
    // auth-None profile, resolution returns it and never synthesizes.
    let alias = CredentialAlias::new("ollama-key");
    let vault = Arc::new(MemoryVault::default());
    vault
        .put(&alias, b"stored-key-sentinel")
        .expect("seed stored key");
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "stored ollama key".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let snapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let management = ManagementSnapshot::new(0, vec![descriptor], vec![summary]);
    let factory = AccountsProviderFactory::new_with_management(
        snapshot,
        management,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let stored_resolver = AccountsAttemptResolver::new(
        factory.clone(),
        metadata.clone(),
        ProviderTuning::default(),
        None,
        false,
    );
    assert!(
        !stored_resolver.lockdown,
        "an active stored key must not be classified as the no-auth account"
    );
    let resolved = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("stored-key dispatch");
    assert_eq!(resolved.account_alias.as_deref(), Some(alias.as_str()));
    assert!(!resolved.active_no_auth);
    let switched = route_store
        .commit_resolved_route(
            &route_session,
            provider,
            &metadata.model,
            0,
            resolved.account_alias.as_deref(),
            &route_device,
        )
        .expect("stored route epoch");
    assert!(switched > 0);
    let committed = route_store
        .session_metadata(&route_session)
        .expect("metadata")
        .expect("session");
    assert_eq!(committed.selection_epoch, Some(switched));
    assert_eq!(
        committed.account_alias, None,
        "route changes must not pin the session"
    );
}

/// LAW (LK1 refusal edge): the keyless fallback is SCOPED — a provider whose
/// profile requires a key (auth_methods non-empty) still fails
/// CredentialMissing with no stored credential, and a DISABLED auth-None
/// profile is not served either.
#[tokio::test]
async fn lk1_keyless_fallback_stays_scoped_to_enabled_auth_none_profiles() {
    let keyed = ProviderSummaryWire {
        auth_methods: vec![AuthMethod::ApiKey],
        ..keyless_summary("hf-proxy", "http://127.0.0.1:9000/v1")
    };
    let disabled = ProviderSummaryWire {
        enabled: false,
        ..keyless_summary("ollama-off", "http://127.0.0.1:11434/v1")
    };
    for summary in [keyed, disabled] {
        let provider = summary.provider.clone();
        let factory = AccountsProviderFactory::new_with_management(
            Arc::new(StdMutex::new(Vec::new())),
            ManagementSnapshot::new(0, Vec::new(), vec![summary]),
            VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
            Arc::new(ProductionAccountBuilder::default()),
        );
        let Err(error) = factory
            .resolve_for_turn(&haider_protocol::session::SessionMetadataV1 {
                resolved_model: None,
                selection_epoch: None,
                route_reset_epoch: None,
                budget_clamp_notice_epoch: None,
                resolved_route_alias: None,
                resolved_route_seen: false,
                launch_origin: None,
                workspace_allocation: None,
                provider_base_url: None,
                provider_rebind_id: None,
                cwd: "/tmp/keyless-scope".to_owned(),
                provider: provider.clone(),
                account_alias: None,
                model_catalog_key: None,
                model: "llama3.1:8b".to_owned(),
                max_tokens: 64,
                max_tokens_source: None,
                permission_overrides: None,
                interaction_mode: Default::default(),
                system_prompt_version: None,
                title: None,
                effort: None,
                fast: false,
                cache_policy: Default::default(),
                context_economy: Default::default(),
                created_at_ms: 1,
                agent_type: None,
            })
            .await
        else {
            panic!("out-of-scope profile `{provider}` must not resolve keyless");
        };
        assert_eq!(
            error.code,
            if provider == "ollama-off" {
                ErrorCode::ProviderError
            } else {
                ErrorCode::CredentialMissing
            },
            "{provider}"
        );
    }
}

/// LAW (LK2 — preset configure + discovery, G4a): a keyless preset's
/// `provider.configure` persists the registry profile with the exact
/// identity (chat-completions family, auth None, Custom provenance, the
/// stated origin); `catalog_source` routes it to the credential-free
/// OpenAI-compatible source; and PRODUCTION discovery against a mock
/// loopback `/v1/models` populates the inventory and flips the summary
/// Available. Before discovery the enabled profile is honestly Unavailable
/// (the inventory rule).
///
/// MUTATION CHECK: refuse auth-None customs in `catalog_source` (require
/// ApiKey). Expected runtime failure: the source assertion below.
/// MUTATION CHECK: require a credential for compatible discovery. Expected
/// runtime failure: `discover_models(source, None, None)` errors.
#[tokio::test]
async fn lk2_keyless_preset_configure_persists_and_mock_discovery_flips_available() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind mock models server");
    let origin = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().expect("mock addr").port()
    );
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept discovery");
        let mut request = [0_u8; 2048];
        let _ = socket.read(&mut request).await.expect("read discovery");
        let body = br#"{"object":"list","data":[{"id":"llama3.1:8b"},{"id":"qwen3:4b"}]}"#;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await.expect("write head");
        socket.write_all(body).await.expect("write body");
    });

    let store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let mut providers = ProviderRegistry::new(
        store,
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    let profile = providers
        .configure(ProviderConfigureInput {
            provider: "ollama".to_owned(),
            api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
            origin: Some(origin.clone()),
            auth_requirement: Some(ProviderAuthRequirementWire::None),
            enabled: true,
            models: vec!["llama3.1:8b".to_owned()],
            default_model: Some("llama3.1:8b".to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            trust: None,
        })
        .expect("keyless preset configure");
    assert_eq!(
        profile.api_family,
        ProviderApiFamilyWire::OpenAiChatCompletions
    );
    assert_eq!(profile.auth_requirement, ProviderAuthRequirementWire::None);
    assert_eq!(profile.provenance, ProviderProvenance::Custom);
    assert_eq!(profile.base_url.as_deref(), Some(origin.as_str()));

    let (source, auth) = catalog_source("ollama", &providers).expect("keyless catalog source");
    assert_eq!(
        source,
        CatalogSource::OpenAiCompatible {
            origin: origin.clone()
        }
    );
    assert_eq!(auth, ProviderAuthRequirementWire::None);

    let before = providers
        .summary("ollama", &|_| false)
        .expect("pre-discovery summary");
    assert_eq!(before.models, vec!["llama3.1:8b"]);
    assert_eq!(
        before.availability,
        haider_rpc::ProviderAvailabilityWire::Unavailable,
        "no discovered inventory yet"
    );
    assert!(before.auth_methods.is_empty());

    let catalog = discover_models(source, None, None)
        .await
        .expect("credential-free mock discovery");
    server.await.expect("mock server served one request");
    providers.replace_discovered_models(
        "ollama".to_owned(),
        catalog.models,
        unix_ms_after(Duration::ZERO),
    );

    let after = providers
        .summary("ollama", &|_| false)
        .expect("post-discovery summary");
    assert_eq!(
        after.availability,
        haider_rpc::ProviderAvailabilityWire::Available
    );
    assert_eq!(
        after.models,
        vec!["llama3.1:8b".to_owned(), "qwen3:4b".to_owned()]
    );
    assert_eq!(after.default_model.as_deref(), Some("llama3.1:8b"));
}

/// MUTATION CHECK (review of record, W5b retrospective): weaken any component
/// of the generation/issuer/audience/resource/subject-hash fence in
/// `apply_oauth_refresh`, `expire_oauth_refresh`, or `begin_oauth_refresh`.
/// Expected failure: the late apply overwrites the replacement bundle in the
/// vault, or a stale-fence expiry/begin reports `true` and marks the
/// replacement `Expired`.
///
/// This pins the PRODUCTION account actor. The `late_refresh_*` tests in
/// `oauth_tests.rs` drive `start_status_actor`, a test double that
/// reimplements this fence, so they do not cover these functions at all —
/// the entire CAS could be deleted at all three sites with the daemon suite
/// still green.
/// Verified by revert on 2026-07-29.
#[tokio::test]
async fn stale_oauth_fences_cannot_overwrite_or_expire_a_replaced_bundle() {
    let bundle_at = |generation: u64, access: &[u8]| {
        haider_accounts::OAuthTokenBundleV1::new(
            "fake-oauth".into(),
            "http://127.0.0.1:32109".into(),
            "fake-audience".into(),
            Some("fake-api-resource".into()),
            "Bearer".into(),
            Zeroizing::new(access.to_vec()),
            Some(Zeroizing::new(
                b"OAUTH_REFRESH_FENCE_SENTINEL_4b7e".to_vec(),
            )),
            u64::MAX - 1,
            Some(u64::MAX),
            vec!["openid".into(), "inference".into()],
            haider_accounts::OAuthIdentityV1 {
                subject_hash: "verified-subject".into(),
                display_identity: "person@example.invalid".into(),
            },
            generation,
        )
        .expect("OAuth bundle")
    };
    let fence_for = |bundle: &haider_accounts::OAuthTokenBundleV1| OAuthRefreshFence {
        fence_epoch: 0,
        generation: bundle.generation,
        issuer: bundle.issuer.clone(),
        audience: bundle.audience.clone(),
        resource: bundle.resource.clone(),
        subject_hash: bundle.identity.subject_hash.clone(),
    };

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let alias = CredentialAlias::new("fenced-oauth");
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: "fake-oauth".into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "person@example.invalid".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let mut accounts = memory_accounts();
    accounts.add(descriptor.clone()).expect("descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());

    // The vault already holds generation 2: a concurrent refresh or re-login
    // replaced the bundle while an older refresh was still in flight.
    let replacement = bundle_at(2, b"ACCESS_REPLACEMENT_SENTINEL_c0de");
    vault
        .put(&alias, &replacement.encode().expect("encode replacement"))
        .expect("seed replacement");
    let superseded = bundle_at(1, b"ACCESS_SUPERSEDED_SENTINEL_0old");
    let late = bundle_at(1, b"ACCESS_LATE_SENTINEL_dead");

    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "oauth-fence".into(),
        default_model: "gpt-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();

    let (completed, applied) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::ApplyOAuthRefresh {
            descriptor: descriptor.clone(),
            expected: fence_for(&superseded),
            encoded_bundle: late.encode().expect("encode late"),
            completed,
        })
        .await
        .expect("apply command");
    assert!(matches!(
        applied.await.expect("apply response"),
        Err(RefreshApplyError::Stale)
    ));

    let stored = vault.resolve(&alias).expect("stored bundle");
    let stored =
        haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()).expect("decode stored");
    assert_eq!(
        stored.generation, 2,
        "replacement must survive a late apply"
    );
    assert_eq!(
        stored.access_token_handle().expose_secret(),
        b"ACCESS_REPLACEMENT_SENTINEL_c0de"
    );

    let (completed, expired) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::ExpireOAuthRefresh {
            descriptor: descriptor.clone(),
            expected: fence_for(&superseded),
            completed,
        })
        .await
        .expect("expire command");
    assert!(
        !expired.await.expect("expire response").expect("no error"),
        "a stale fence must not expire the replacement"
    );

    let (completed, began) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::BeginOAuthRefresh {
            descriptor: descriptor.clone(),
            expected: fence_for(&superseded),
            completed,
        })
        .await
        .expect("begin command");
    assert!(
        !began.await.expect("begin response").expect("no error"),
        "a stale fence must not open a refresh against the replacement"
    );

    {
        let current = snapshot.lock().expect("snapshot");
        assert!(
            current
                .iter()
                .any(|entry| entry.alias == alias && entry.status == CredentialStatus::Ok),
            "the replacement descriptor must remain usable"
        );
    }

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK (review of record, W5c.2b): disable both reserved-alias
/// fences (`if reserved_aliases.contains(alias.as_str())` in `handle_login`
/// and `handle_oauth_add`, e.g. via `if false && …`). Expected runtime
/// failure: both commands below succeed instead of answering the retryable
/// `busy` rejection, so a login could re-occupy an alias whose removal
/// cleanup is still pending — a crash between vault-delete retries would then
/// delete the NEW credential's secret.
/// Verified by revert on 2026-07-30.
#[tokio::test]
async fn reserved_alias_fences_login_and_oauth_add_until_remove_finalizes() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let vault = Arc::new(MemoryVault::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "reserved-fence".into(),
        default_model: "claude-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::from(["work".to_owned(), "work-oauth".to_owned()]),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });

    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: "reserved-login".into(),
            provider: "anthropic".into(),
            display_alias: Some("work".into()),
            validation_model: Some("claude-test".into()),
            replace_existing: false,
            secret: Some(Zeroizing::new(b"sk-reserved".to_vec())),
            route: LoginRoute {
                request_id: RequestId::new("reserved-login-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send login");
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("login response deadline")
        .expect("login response");
    match frame {
        WireFrame::Response {
            body: ResponseBody::Error {
                code, retryable, ..
            },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_BUSY, "reserved alias must answer busy");
            assert!(
                retryable,
                "removal cleanup is transient — must be retryable"
            );
        }
        other => panic!("reserved login must be rejected, got {other:?}"),
    }
    assert!(
        snapshot.lock().expect("snapshot").is_empty(),
        "no descriptor may be committed for a reserved alias"
    );

    actor
        .commands()
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "reserved-oauth".into(),
            provider: "fake-oauth".into(),
            display_alias: "work-oauth".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                "fake-oauth",
                "work-oauth",
                oauth_bundle(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("reserved-oauth-request"),
                sink,
            },
        })))
        .await
        .expect("send oauth add");
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("oauth response deadline")
        .expect("oauth response");
    match frame {
        WireFrame::Response {
            body: ResponseBody::Error {
                code, retryable, ..
            },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_BUSY);
            assert!(retryable);
        }
        other => panic!("reserved oauth add must be rejected, got {other:?}"),
    }
    assert!(
        vault.list().expect("vault list").is_empty(),
        "no secret may be written for a reserved alias"
    );

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK (review of record, W5c.1): drop the `error.retryable` arm
/// from the attempt resolver's rotation-failure match so the resolver error
/// propagates. Expected failure: the retryable bookkeeping error escapes as
/// `Err`, the decision is never `Wait`, and the turn dies on an error the
/// provider itself said to retry.
/// Verified by revert on 2026-07-29.
#[tokio::test]
async fn retryable_rotation_bookkeeping_failure_waits_instead_of_killing_the_turn() {
    struct WriteRefusingStore(Vec<CredentialDescriptor>);
    impl StoreLike for WriteRefusingStore {
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| current.max(floor).checked_add(1),
                )
                .map(|previous| previous.max(floor) + 1)
                .map_err(|_| {
                    HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false)
                })
        }

        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            Ok(self.0.clone())
        }
        fn save(&self, _descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            Err(HaiderError::new(
                ErrorCode::StoreLocked,
                "descriptor store is temporarily locked",
                true,
            ))
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let primary_alias = CredentialAlias::new("wedged-primary");
    let alternate_alias = CredentialAlias::new("wedged-backup");
    let descriptor = |alias: CredentialAlias, active: bool| CredentialDescriptor {
        // The refusing store cannot perform a legacy-row migration. Seed
        // already-migrated rows to exercise the intended rotation failure.
        incarnation: if active { 1 } else { 2 },
        credential_digest: None,
        alias,
        provider: OPENAI_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "wedged fixture".into(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let descriptors = vec![
        descriptor(primary_alias.clone(), true),
        descriptor(alternate_alias.clone(), false),
    ];
    let backing: Box<dyn StoreLike> = Box::new(WriteRefusingStore(descriptors.clone()));
    let accounts = AccountStore::new(backing).expect("accounts");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(descriptors));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alternate_alias, b"wedged-alternate-secret")
        .expect("alternate secret");
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "wedged-store".into(),
        default_model: "gpt-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let broker = CredentialBroker::new(
        vault.clone() as Arc<dyn Vault>,
        crate::oauth::isolated_oauth_catalog_for_test(),
        Arc::clone(&snapshot),
        actor.commands(),
    )
    .expect("broker");
    let quota_account = broker
        .resolve_selected_account(OPENAI_PROVIDER_NAME, primary_alias.as_str())
        .await
        .expect("capture the originating request's actual account")
        .quota_account;
    let factory = AccountsProviderFactory::with_broker(
        Arc::clone(&snapshot),
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
        broker.clone(),
    );
    let resolver = AccountsAttemptResolver::new(
        factory,
        haider_protocol::session::SessionMetadataV1 {
            resolved_model: None,
            selection_epoch: None,
            route_reset_epoch: None,
            budget_clamp_notice_epoch: None,
            resolved_route_alias: None,
            resolved_route_seen: false,
            launch_origin: None,
            workspace_allocation: None,
            provider_base_url: None,
            provider_rebind_id: None,
            cwd: "/tmp/wedged-store".into(),
            provider: OPENAI_PROVIDER_NAME.into(),
            account_alias: None,
            model_catalog_key: None,
            model: "gpt-test".into(),
            max_tokens: 64,
            max_tokens_source: None,
            permission_overrides: None,
            interaction_mode: Default::default(),
            system_prompt_version: None,
            title: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            context_economy: Default::default(),
            created_at_ms: 1,
            agent_type: None,
        },
        ProviderTuning::default(),
        None,
        false,
    )
    .with_quota_account(quota_account);

    let decision = resolver
        .resolve(
            &primary_alias,
            &haider_provider::ProviderError::new(
                haider_provider::ProviderErrorKind::RateLimited,
                "bounded rate limit",
            )
            .with_retry_after_ms(Some(1_000)),
        )
        .await
        .expect("a retryable bookkeeping failure is not a turn-fatal error");
    assert!(matches!(
        decision,
        haider_core::ProviderAttemptDecision::Wait
    ));

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

fn fallback_chain_resolver_fixture() -> (AccountsAttemptResolver, CredentialAlias) {
    let current = CredentialAlias::new("fallback-anthropic");
    let target = CredentialAlias::new("fallback-openai");
    let descriptors = vec![
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: current.clone(),
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "fallback current".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: target.clone(),
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "fallback target".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
    ];
    let snapshot = Arc::new(StdMutex::new(descriptors));
    let vault = Arc::new(MemoryVault::default());
    vault
        .put(&current, b"fallback-anthropic-secret")
        .expect("current secret");
    vault
        .put(&target, b"fallback-openai-secret")
        .expect("target secret");
    let factory = AccountsProviderFactory::new(
        snapshot,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    )
    .with_resilience(AccountsResilienceConfig {
        fallback_chain: vec![
            ProviderTargetV1 {
                provider: ANTHROPIC_PROVIDER_NAME.into(),
                model: Some("claude-test".into()),
            },
            // No signed-in credential: traversal must skip this entry.
            ProviderTargetV1 {
                provider: GEMINI_PROVIDER_NAME.into(),
                model: Some("gemini-test".into()),
            },
            ProviderTargetV1 {
                provider: OPENAI_PROVIDER_NAME.into(),
                model: Some("gpt-test".into()),
            },
        ],
        promotion_targets: HashMap::new(),
    });
    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/fallback-chain".into(),
        provider: ANTHROPIC_PROVIDER_NAME.into(),
        account_alias: None,
        // The current provider, not an exact optional model entry, anchors
        // traversal. Manual model selection must not disable the chain.
        model_catalog_key: None,
        model: "claude-manual-selection".into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    (
        AccountsAttemptResolver::new(factory, metadata, ProviderTuning::default(), None, false),
        current,
    )
}

/// MUTATION CHECK: include entries before the current provider, wrap at the
/// end, or stop at the first credentialless entry. Expected failure: the
/// selected pair/cursor assertions change.
#[tokio::test]
async fn fallback_chain_is_one_pass_no_wrap_and_skips_missing_credentials() {
    let (resolver, current) = fallback_chain_resolver_fixture();
    let quota = haider_provider::ProviderError::new(
        ProviderErrorKind::QuotaExhausted,
        "current provider quota wall",
    );
    let decision = resolver
        .resolve_fallback(&current, &quota)
        .await
        .expect("fallback resolution");
    let haider_core::ProviderAttemptDecision::Switch(target) = decision else {
        panic!("quota wall must select the next credentialed provider")
    };
    assert_eq!(target.provider_name, OPENAI_PROVIDER_NAME);
    assert_eq!(target.model, "gpt-test");
    assert_eq!(target.account.as_str(), "fallback-openai");
    assert_eq!(
        target.provider.capabilities().await.provider,
        OPENAI_PROVIDER_NAME
    );

    let next = target
        .attempt_resolver
        .expect("switched lane carries its forward-only cursor")
        .resolve_fallback(&target.account, &quota)
        .await
        .expect("terminal traversal");
    assert!(matches!(next, haider_core::ProviderAttemptDecision::Stop));
}

/// PROVIDER LOCKDOWN: the trust class is a turn-boundary coordinate. A
/// Lockdown lane cannot change providers mid-turn because that would retain
/// the old provider's sandbox identity, and a Full lane cannot enter a
/// Lockdown target while retaining its Full advertised pack.
///
/// MUTATION CHECK: remove either resolver fence. Expected failure: one of
/// these health failures returns `Switch` across the capability boundary.
#[tokio::test]
async fn fallback_chain_cannot_cross_a_lockdown_trust_boundary_mid_turn() {
    let quota = haider_provider::ProviderError::new(
        ProviderErrorKind::QuotaExhausted,
        "current provider quota wall",
    );

    let (mut lockdown_source, current) = fallback_chain_resolver_fixture();
    lockdown_source.lockdown = true;
    assert!(matches!(
        lockdown_source
            .resolve_fallback(&current, &quota)
            .await
            .expect("lockdown source resolution"),
        haider_core::ProviderAttemptDecision::Stop
    ));

    let (mut full_source, current) = fallback_chain_resolver_fixture();
    let mut lockdown_target = adapter_cache_profile(OPENAI_PROVIDER_NAME, "https://example.test");
    lockdown_target.trust = haider_rpc::ProviderTrustWire::Lockdown;
    full_source.factory.management = Some(ManagementSnapshot::new(
        1,
        Vec::new(),
        vec![lockdown_target],
    ));
    assert!(matches!(
        full_source
            .resolve_fallback(&current, &quota)
            .await
            .expect("full source resolution"),
        haider_core::ProviderAttemptDecision::Stop
    ));
}

/// MUTATION CHECK: broaden cross-provider fallback to request/context or
/// permission failures. Expected failure: one of these returns `Switch`.
#[tokio::test]
async fn fallback_chain_refuses_non_health_provider_failures() {
    let (resolver, current) = fallback_chain_resolver_fixture();
    for kind in [
        ProviderErrorKind::InvalidRequest,
        ProviderErrorKind::ContextExceeded,
        ProviderErrorKind::PermissionDenied,
    ] {
        let decision = resolver
            .resolve_fallback(
                &current,
                &haider_provider::ProviderError::new(kind, "not a provider-health wall"),
            )
            .await
            .expect("non-health resolution");
        assert!(matches!(
            decision,
            haider_core::ProviderAttemptDecision::Stop
        ));
    }
}

#[tokio::test]
async fn limited_primary_without_alternate_reaches_turn_preflight_without_upstream_request() {
    let alias = CredentialAlias::new("limited-preflight-primary");
    let until_ms = unix_ms_after(Duration::from_secs(600));
    let descriptor = CredentialDescriptor {
        credential_digest: None,
        incarnation: 0,
        alias: alias.clone(),
        provider: OPENAI_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "preflight fixture".into(),
        status: CredentialStatus::Limited {
            until_ms,
            window: Some("weekly".into()),
            reset_unknown: false,
            additional_windows: Vec::new(),
        },
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let snapshot = Arc::new(StdMutex::new(vec![descriptor]));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, b"local-fixture-only")
        .expect("local secret");
    let factory = AccountsProviderFactory::new(
        Arc::clone(&snapshot),
        VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let metadata = haider_protocol::session::SessionMetadataV1 {
        model_catalog_key: None,
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/limit-preflight".into(),
        provider: OPENAI_PROVIDER_NAME.into(),
        account_alias: None,
        model: "gpt-5-test".into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let resolved = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("a limited alias reaches the core park preflight");
    assert_eq!(resolved.account_alias.as_deref(), Some(alias.as_str()));
    assert!(resolved.initial_rotation.is_none());
    let preflight = factory
        .limited_usage_limit(OPENAI_PROVIDER_NAME, alias.as_str(), "gpt-5-test")
        .expect("typed preflight reset from the local descriptor");
    assert_eq!(preflight.window, "weekly");
    assert_eq!(preflight.resets_at_ms, Some(until_ms));
    let alternate = CredentialAlias::new("ready-active-alternate");
    vault
        .put(&alternate, b"local-backup-fixture")
        .expect("backup secret");
    {
        let mut descriptors = snapshot.lock().expect("descriptor snapshot");
        descriptors[0].active = false;
        let mut backup = descriptors[0].clone();
        backup.alias = alternate;
        backup.active = true;
        backup.status = CredentialStatus::Ok;
        descriptors.push(backup);
    }
    let mut pinned = metadata.clone();
    pinned.account_alias = Some(alias.as_str().to_owned());
    let selected = factory
        .resolve_for_turn(&pinned)
        .await
        .expect("pinned limited alias");
    assert_eq!(selected.account_alias.as_deref(), Some(alias.as_str()));
    assert!(
        selected.initial_rotation.is_none(),
        "an explicit pin never rotates to the active alternate"
    );
    assert_eq!(
        factory
            .limited_usage_limit(OPENAI_PROVIDER_NAME, alias.as_str(), "gpt-5-test")
            .expect("pinned preflight")
            .resets_at_ms,
        Some(until_ms)
    );
    {
        let mut descriptors = snapshot.lock().expect("descriptor snapshot");
        let _ = descriptors.pop().expect("remove active alternate");
        descriptors[0].active = true;
    }
    snapshot.lock().expect("descriptor snapshot")[0].status = CredentialStatus::Limited {
        until_ms: u64::MAX,
        window: Some("weekly".into()),
        reset_unknown: false,
        additional_windows: Vec::new(),
    };
    let absurd = factory
        .limited_usage_limit(OPENAI_PROVIDER_NAME, alias.as_str(), "gpt-5-test")
        .expect("local status still parks");
    assert_eq!(absurd.resets_at_ms, None, "bad local deadlines re-probe");
    snapshot.lock().expect("descriptor snapshot")[0].status = CredentialStatus::Limited {
        until_ms,
        window: None,
        reset_unknown: false,
        additional_windows: Vec::new(),
    };
    assert!(
        factory
            .limited_usage_limit(OPENAI_PROVIDER_NAME, alias.as_str(), "gpt-5-test")
            .is_none(),
        "plain transient cooldowns do not invent a usage park on the next run"
    );
    let error = factory
        .resolve_for_turn(&metadata)
        .await
        .err()
        .expect("ordinary credential cooldown retains its typed failure");
    assert_eq!(error.code, ErrorCode::CredentialLimited);
}

/// MUTATION CHECK (W5c.1 resolver-backed factory): bypass
/// `CredentialBroker::resolve_account` and restore direct active-snapshot
/// resolution. Expected failure: the limited active alias is rejected or
/// returned instead of the checked one-hop alternate, and no durable
/// selection/rotation metadata is visible.
/// Verified by revert (direct bypass and fabricated auth deadline) on
/// 2026-07-29.
#[tokio::test]
async fn factory_uses_checked_resolver_and_durably_selects_one_limited_alternate() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let limited_alias = CredentialAlias::new("limited-primary");
    let alternate_alias = CredentialAlias::new("usable-backup");
    let refresh_failed_alias = CredentialAlias::new("refresh-failed-primary");
    let refresh_backup_alias = CredentialAlias::new("refresh-usable-backup");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: limited_alias.clone(),
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "limited fixture".into(),
            status: CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("limited descriptor");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alternate_alias.clone(),
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "backup fixture".into(),
            status: CredentialStatus::Ok,
            active: false,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("alternate descriptor");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: refresh_failed_alias.clone(),
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "refresh failed fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("refresh-failed descriptor");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: refresh_backup_alias.clone(),
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "refresh backup fixture".into(),
            status: CredentialStatus::Ok,
            active: false,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("refresh backup descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alternate_alias, b"checked-alternate-secret")
        .expect("alternate vault secret");
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "resolver-factory".into(),
        default_model: "gpt-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let broker = CredentialBroker::new(
        vault.clone() as Arc<dyn Vault>,
        crate::oauth::isolated_oauth_catalog_for_test(),
        Arc::clone(&snapshot),
        actor.commands(),
    )
    .expect("broker");
    let factory = AccountsProviderFactory::with_broker(
        Arc::clone(&snapshot),
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
        broker.clone(),
    );
    let resolved = factory
        .resolve_for_turn(&haider_protocol::session::SessionMetadataV1 {
            resolved_model: None,
            selection_epoch: None,
            route_reset_epoch: None,
            budget_clamp_notice_epoch: None,
            resolved_route_alias: None,
            resolved_route_seen: false,
            launch_origin: None,
            workspace_allocation: None,
            provider_base_url: None,
            provider_rebind_id: None,
            cwd: "/tmp/resolver-factory".into(),
            provider: OPENAI_PROVIDER_NAME.into(),
            account_alias: None,
            model_catalog_key: None,
            model: "gpt-test".into(),
            max_tokens: 64,
            max_tokens_source: None,
            permission_overrides: None,
            interaction_mode: Default::default(),
            system_prompt_version: None,
            title: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            context_economy: Default::default(),
            created_at_ms: 1,
            agent_type: None,
        })
        .await
        .expect("checked alternate resolution");

    assert_eq!(
        resolved.account_alias.as_deref(),
        Some(alternate_alias.as_str())
    );
    assert!(resolved.rotation_budget_consumed);
    assert_eq!(
        resolved.initial_rotation,
        Some(haider_protocol::credential::RotationEvent {
            provider: OPENAI_PROVIDER_NAME.into(),
            from: limited_alias.clone(),
            to: alternate_alias.clone(),
            cause: haider_protocol::credential::RotationCause::RateLimit,
        })
    );
    factory
        .record_usage_park(
            "synthetic-no-auth",
            &haider_provider::UsageLimitInfo {
                window: "weekly".into(),
                resets_at_ms: Some(unix_ms_after(Duration::from_secs(60))),
                source: haider_provider::UsageLimitSource::BodyTyped,
                credit_offer: false,
            },
            None,
        )
        .await
        .expect("a no-auth route has no stored status to mark");
    factory
        .record_usage_park(
            alternate_alias.as_str(),
            &haider_provider::UsageLimitInfo {
                window: "weekly".into(),
                resets_at_ms: Some(unix_ms_after(Duration::from_secs(300))),
                source: haider_provider::UsageLimitSource::BodyTyped,
                credit_offer: false,
            },
            resolved.quota_account.as_ref(),
        )
        .await
        .expect("record failed rotated account independent of rotation budget");
    assert!(
        snapshot
            .lock()
            .expect("snapshot")
            .iter()
            .any(|descriptor| descriptor.alias == alternate_alias
                && matches!(descriptor.status, CredentialStatus::Limited { .. }))
    );
    let refresh_rotation = broker
        .resolve_account(
            ANTHROPIC_PROVIDER_NAME,
            None,
            Some((refresh_failed_alias.clone(), RotationTrigger::RefreshFailed)),
        )
        .await
        .expect("refresh failure uses checked alternate");
    assert_eq!(
        refresh_rotation.rotation,
        Some(haider_protocol::credential::RotationEvent {
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            from: refresh_failed_alias.clone(),
            to: refresh_backup_alias.clone(),
            cause: haider_protocol::credential::RotationCause::Error,
        })
    );
    {
        let current = snapshot.lock().expect("snapshot");
        assert!(
            current
                .iter()
                .any(|descriptor| descriptor.alias == alternate_alias && descriptor.active)
        );
        assert!(
            current
                .iter()
                .any(|descriptor| descriptor.alias == limited_alias && !descriptor.active)
        );
        assert!(current.iter().any(|descriptor| {
            descriptor.alias == refresh_failed_alias
                && matches!(descriptor.status, CredentialStatus::Expired)
                && !descriptor.active
        }));
        assert!(current.iter().any(|descriptor| {
            descriptor.alias == refresh_backup_alias
                && descriptor.status == CredentialStatus::Ok
                && descriptor.active
        }));
    }
    drop(factory);
    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: dispatch either OAuth descriptor through its API-key arm,
/// remove the sanctioned-provider match, pass the encoded bundle to an
/// adapter, or omit OpenAI from the access-fingerprint handoff used by C2's
/// re-read-on-401 adoption. The broker/factory resolution below fails before
/// capabilities or the literal OpenAI fingerprint assertion becomes `None`.
/// Verified by revert on 2026-07-29.
#[tokio::test]
async fn auth_aware_factory_routes_sanctioned_oauth_descriptors_to_subscription_adapters() {
    let vault = Arc::new(MemoryVault::default());
    let openai_alias = CredentialAlias::new("openai-oauth-dispatch");
    let anthropic_alias = CredentialAlias::new("anthropic-oauth-dispatch");
    let descriptor = |alias: CredentialAlias, provider: &str| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias,
        provider: provider.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: format!("{provider} fixture"),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let openai_descriptor = descriptor(openai_alias.clone(), OPENAI_OAUTH_PROVIDER_NAME);
    let anthropic_descriptor = descriptor(anthropic_alias.clone(), ANTHROPIC_OAUTH_PROVIDER_NAME);
    let bundle = |provider: &str, issuer: &str, audience: &str, scopes: &[&str], access: &[u8]| {
        haider_accounts::OAuthTokenBundleV1::new(
            provider.into(),
            issuer.into(),
            audience.into(),
            None,
            "Bearer".into(),
            Zeroizing::new(access.to_vec()),
            Some(Zeroizing::new(b"REFRESH_FACTORY_SENTINEL_f0b1".to_vec())),
            u64::MAX - 2,
            Some(u64::MAX - 1),
            scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            haider_accounts::OAuthIdentityV1 {
                subject_hash: format!("{provider}-subject"),
                display_identity: format!("{provider} subscription"),
            },
            1,
        )
        .expect("OAuth bundle")
    };
    vault
        .put(
            &openai_alias,
            &bundle(
                OPENAI_OAUTH_PROVIDER_NAME,
                "https://auth.openai.com",
                "app_EMoamEEZ73f0CkXaXp7hrann",
                &["openid", "profile", "email", "offline_access"],
                b"OPENAI_FACTORY_ACCESS_SENTINEL_18a4",
            )
            .encode()
            .expect("encode OpenAI bundle"),
        )
        .expect("store OpenAI bundle");
    vault
        .put(
            &anthropic_alias,
            &bundle(
                ANTHROPIC_OAUTH_PROVIDER_NAME,
                "https://claude.ai",
                "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
                // The stored grant must cover EVERY configured scope
                // (W5g-7 Claude Code parity set) or resolve refuses it.
                &[
                    "org:create_api_key",
                    "user:profile",
                    "user:inference",
                    "user:sessions:claude_code",
                    "user:mcp_servers",
                    "user:file_upload",
                ],
                b"ANTHROPIC_FACTORY_ACCESS_SENTINEL_d716",
            )
            .encode()
            .expect("encode Anthropic bundle"),
        )
        .expect("store Anthropic bundle");
    let snapshot = Arc::new(StdMutex::new(vec![
        openai_descriptor.clone(),
        anthropic_descriptor.clone(),
    ]));
    let (status_commands, mut status_receiver) = mpsc::channel(4);
    let resolver_snapshot = Arc::clone(&snapshot);
    let status_task = tokio::spawn(async move {
        while let Some(command) = status_receiver.recv().await {
            let (provider, selected, completed) = match command {
                AccountCommand::ResolveCredential {
                    provider,
                    failure: None,
                    completed,
                    ..
                } => (provider, None, completed),
                AccountCommand::ResolveSelectedCredential {
                    provider,
                    alias,
                    completed,
                } => (provider, Some(alias), completed),
                _ => continue,
            };
            let result = resolver_snapshot
                .lock()
                .ok()
                .and_then(|descriptors| {
                    descriptors
                        .iter()
                        .find(|descriptor| {
                            descriptor.provider == provider
                                && selected
                                    .as_ref()
                                    .map_or(descriptor.active, |alias| &descriptor.alias == alias)
                        })
                        .cloned()
                })
                .map(|descriptor| ResolvedAccount {
                    descriptor,
                    rotation: None,
                    quota_account: None,
                })
                .ok_or_else(|| {
                    HaiderError::new(
                        ErrorCode::CredentialMissing,
                        "test resolver has no selected descriptor",
                        false,
                    )
                });
            let _ = completed.send(result);
        }
    });
    let broker = CredentialBroker::new(
        vault.clone() as Arc<dyn Vault>,
        crate::oauth::isolated_oauth_catalog_for_test(),
        Arc::clone(&snapshot),
        status_commands,
    )
    .expect("credential broker");
    let factory = AccountsProviderFactory::with_broker(
        snapshot,
        VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
        broker,
    );
    let metadata = |provider: &str, model: &str| haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/haider-oauth-dispatch".into(),
        provider: provider.into(),
        account_alias: None,
        model_catalog_key: None,
        model: model.into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let ResolvedAccountProvider {
        oauth_access_fingerprint: openai_access_fingerprint,
        active_no_auth: openai_keyless,
        ..
    } = factory
        .resolve_provider(
            &metadata(OPENAI_OAUTH_PROVIDER_NAME, "gpt-oauth"),
            &ProviderTuning::default(),
        )
        .await
        .expect("OpenAI OAuth fingerprint handoff");
    assert_eq!(
        openai_access_fingerprint,
        Some(*blake3::hash(b"OPENAI_FACTORY_ACCESS_SENTINEL_18a4").as_bytes())
    );
    assert!(!openai_keyless);
    let ResolvedAccountProvider {
        oauth_access_fingerprint: anthropic_access_fingerprint,
        active_no_auth: anthropic_keyless,
        ..
    } = factory
        .resolve_provider(
            &metadata(ANTHROPIC_OAUTH_PROVIDER_NAME, "claude-oauth"),
            &ProviderTuning::default(),
        )
        .await
        .expect("Anthropic conservative OAuth handoff");
    assert_eq!(anthropic_access_fingerprint, None);
    assert!(!anthropic_keyless);
    let openai = factory
        .resolve_for_turn(&metadata(OPENAI_OAUTH_PROVIDER_NAME, "gpt-oauth"))
        .await
        .expect("OpenAI OAuth dispatch");
    let anthropic = factory
        .resolve_for_turn(&metadata(ANTHROPIC_OAUTH_PROVIDER_NAME, "claude-oauth"))
        .await
        .expect("Anthropic OAuth dispatch");
    assert_eq!(openai.provider_name, OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(
        openai.provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::OAuthSubscriptionBearer
    );
    assert_eq!(
        openai.provider.capabilities().await.provider,
        OPENAI_PROVIDER_NAME
    );
    assert_eq!(anthropic.provider_name, ANTHROPIC_OAUTH_PROVIDER_NAME);
    assert_eq!(
        anthropic.provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::OAuthSubscriptionBearer
    );
    assert_eq!(
        anthropic.provider.capabilities().await.provider,
        ANTHROPIC_PROVIDER_NAME
    );

    let wrong_alias = CredentialAlias::new("oauth-api-key-crosswire");
    vault
        .put(&wrong_alias, b"NEVER_CROSSWIRE_API_KEY_91f0")
        .expect("store crosswire key");
    let result = build_account_provider(
        OPENAI_OAUTH_PROVIDER_NAME,
        None,
        None,
        AuthMethod::ApiKey,
        vault.resolve(&wrong_alias).expect("resolve crosswire key"),
        "gpt-oauth",
        &wrong_alias,
        &crate::accounts::ProviderTuning::default(),
        None,
        None,
    );
    let Err(error) = result else {
        panic!("OAuth provider ID must reject API-key mode");
    };
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    drop((openai, anthropic, factory));
    status_task.await.expect("status task");
}

// MUTATION CHECK (R10 Keychain namespacing): remove the profile input from
// `physical_alias` (hash provider+command only). Expected failure: the two
// profiles below derive the SAME physical alias and the distinct-secret
// assertion fails.
#[test]
fn identical_display_aliases_in_two_profiles_resolve_distinct_secrets() {
    let a = physical_alias("profile-a", "anthropic", "command-1");
    let b = physical_alias("profile-b", "anthropic", "command-1");
    assert_ne!(a, b, "physical aliases must be profile-namespaced");
    assert_eq!(
        physical_alias("profile-a", "anthropic", "command-1"),
        a,
        "physical alias derivation must be stable for retries"
    );

    // Same display alias "work", two profiles, one shared vault backend:
    // the physical namespacing keeps the secrets distinct.
    let vault = MemoryVault::default();
    let alias_a = CredentialAlias::new(a);
    let alias_b = CredentialAlias::new(b);
    vault
        .put(&alias_a, b"secret-for-profile-a")
        .unwrap_or_else(|error| panic!("{error:?}"));
    vault
        .put(&alias_b, b"secret-for-profile-b")
        .unwrap_or_else(|error| panic!("{error:?}"));
    let resolved_a = vault
        .resolve(&alias_a)
        .unwrap_or_else(|error| panic!("{error:?}"));
    let resolved_b = vault
        .resolve(&alias_b)
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(resolved_a.expose_secret(), b"secret-for-profile-a");
    assert_eq!(resolved_b.expose_secret(), b"secret-for-profile-b");
}

#[test]
fn canonical_login_identity_excludes_vault_reference_and_secret_material() {
    let identity = identity_for("profile-a", "command-1");
    let json = identity
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert!(json.contains("anthropic") && json.contains("claude-test"));
    assert!(
        !json.contains("vaultref") && !json.contains("secret"),
        "command identity must exclude the ephemeral reference and secrets: {json}"
    );
    // Round-trips for the reconciliation reader.
    let decoded: LoginIdentity =
        serde_json::from_str(&json).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(decoded, identity);
}

#[test]
fn staged_secrets_dedupe_by_stage_id_and_claims_are_single_use() {
    let mut stages = StagedSecrets::default();
    let (reference, expires) = stages
        .stage("stage-1", StagePurpose::ApiKey, b"sk-first")
        .unwrap_or_else(|_| panic!("stage"));
    assert!(expires > 0);
    // Same id + same bytes: the SAME reference (same-connection retry).
    let (again, _) = stages
        .stage("stage-1", StagePurpose::ApiKey, b"sk-first")
        .unwrap_or_else(|_| panic!("re-stage"));
    assert_eq!(reference, again);
    // Same id + different bytes: invalid.
    assert!(matches!(
        stages.stage("stage-1", StagePurpose::ApiKey, b"sk-other"),
        Err(StageError::Mismatch)
    ));
    // Claim is single-use.
    let (purpose, secret) = stages
        .claim(&reference)
        .unwrap_or_else(|| panic!("first claim"));
    assert_eq!(purpose, StagePurpose::ApiKey);
    assert_eq!(secret.as_slice(), b"sk-first");
    assert!(
        stages.claim(&reference).is_none(),
        "references are single-use"
    );
    // Unknown references never claim.
    assert!(stages.claim("vaultref-doesnotexist").is_none());
}

#[test]
fn staged_secret_probe_borrows_a_copy_before_the_consuming_claim() {
    let mut stages = StagedSecrets::default();
    let (reference, _) = stages
        .stage(
            "custom-provider-key",
            StagePurpose::ApiKey,
            b"probe-then-login",
        )
        .expect("stage custom-provider key");
    let (probe_purpose, probe_secret) = stages.probe(&reference).expect("borrow probe copy");
    assert_eq!(probe_purpose, StagePurpose::ApiKey);
    assert_eq!(probe_secret.as_slice(), b"probe-then-login");
    let (claim_purpose, claimed_secret) = stages.claim(&reference).expect("consume after probe");
    assert_eq!(claim_purpose, StagePurpose::ApiKey);
    assert_eq!(claimed_secret.as_slice(), b"probe-then-login");
    assert!(stages.claim(&reference).is_none());
}

// MUTATION CHECK (R7 stage TTL): remove `sweep_expired` from `claim`.
// Expected failure: the expired reference below still claims.
#[tokio::test(start_paused = true)]
async fn staged_secrets_expire_after_the_five_minute_ttl() {
    let mut stages = StagedSecrets::default();
    let (reference, _) = stages
        .stage("stage-1", StagePurpose::ApiKey, b"sk-expiring")
        .unwrap_or_else(|_| panic!("stage"));
    tokio::time::advance(SECRET_TTL + Duration::from_secs(1)).await;
    assert!(
        stages.claim(&reference).is_none(),
        "an expired stage must be wiped, forcing restage_required"
    );
}

// MUTATION CHECK (R7 stage TTL): remove the expiry wake scheduled by
// `StagedSecrets::stage`. Expected failure: the idle connection retains one
// staged entry until a later RPC happens to call `sweep_expired`.
#[tokio::test(start_paused = true)]
async fn staged_secret_storage_is_released_at_ttl_without_a_followup_rpc() {
    let mut stages = StagedSecrets::default();
    stages
        .stage("stage-idle", StagePurpose::ApiKey, b"idle-expiry-fixture")
        .unwrap_or_else(|_| panic!("stage"));
    assert_eq!(
        stages.resident_entry_count(),
        1,
        "the stage must be resident initially"
    );

    tokio::time::advance(SECRET_TTL).await;
    tokio::task::yield_now().await;

    assert!(
        stages.resident_entry_count() == 0,
        "the TTL itself must release staged storage without another RPC"
    );
}

pub(super) async fn open_store(dir: &std::path::Path) -> SqliteStoreHandle {
    SqliteStoreHandle::open(dir)
        .await
        .unwrap_or_else(|error| panic!("open store: {}", error.message))
}

// ─────────────────── pending-command secret TTL (R7/R10) ────────────────────

/// Correlated responses land in an unbounded channel (the account actor
/// never awaits delivery, so the sink must never block).
struct ChannelSink(mpsc::UnboundedSender<WireFrame>);

impl FrameSink for ChannelSink {
    fn try_send(&self, frame: WireFrame) -> Result<(), FrameSendError> {
        self.0.send(frame).map_err(|_| FrameSendError)
    }
}

pub(super) fn channel_sink() -> (Arc<dyn FrameSink>, mpsc::UnboundedReceiver<WireFrame>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (Arc::new(ChannelSink(sender)), receiver)
}

fn mapped_probe_failure(error: CatalogError) -> (ProviderProbeFailureWire, bool) {
    let (sink, mut frames) = channel_sink();
    respond_provider_probe_error(
        &LoginRoute {
            request_id: RequestId::new("typed-provider-probe"),
            sink,
        },
        "router",
        error,
    );
    match frames.try_recv().expect("typed probe response") {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    retryable,
                    data: Some(ErrorData::ProviderProbeFailed { provider, failure }),
                    ..
                },
            ..
        } => {
            assert_eq!(provider, "router");
            (failure, retryable)
        }
        other => panic!("unexpected typed probe response: {other:?}"),
    }
}

/// Mutation pin for every public custom-provider probe failure class.
#[test]
fn provider_probe_failures_map_to_typed_secret_free_error_data() {
    assert_eq!(
        mapped_probe_failure(CatalogError::Transport {
            reason: "fixture unreachable".into(),
        }),
        (ProviderProbeFailureWire::Unreachable, true)
    );
    assert_eq!(
        mapped_probe_failure(CatalogError::Unauthorized),
        (ProviderProbeFailureWire::Unauthorized, false)
    );
    assert_eq!(
        mapped_probe_failure(CatalogError::InvalidBody {
            reason: "fixture invalid body".into(),
        }),
        (ProviderProbeFailureWire::NonOpenAiCompatibleBody, false)
    );
    assert_eq!(
        mapped_probe_failure(CatalogError::Empty),
        (ProviderProbeFailureWire::EmptyList, false)
    );
}

/// A newly configured no-auth provider commits before discovery. The actor
/// queue owns the subsequent catalog flight, so this handler publishes no
/// invented rows and writes no empty successful cache entry.
#[tokio::test]
async fn custom_provider_configure_commits_then_enqueues_discovery() {
    struct CanonicalEndpoint;

    #[async_trait::async_trait]
    impl ProviderEndpointValidator for CanonicalEndpoint {
        async fn validate(&self, origin: &str) -> Result<String, HaiderError> {
            Ok(origin.trim_end_matches('/').to_owned())
        }
    }

    struct ImmediateDiscovery;

    #[async_trait::async_trait]
    impl ProviderModelDiscoverer for ImmediateDiscovery {
        async fn discover(
            &self,
            source: CatalogSource,
            _destination: CatalogDestination,
            access_token: Option<&str>,
            etag: Option<&str>,
        ) -> Result<DiscoveredCatalog, CatalogError> {
            assert_eq!(
                source,
                CatalogSource::OpenAiCompatible {
                    origin: "http://127.0.0.1:18080".into()
                }
            );
            assert_eq!(access_token, None);
            assert_eq!(etag, None);
            Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "live-model".into(),
                    display_name: "Live Model".into(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: Some("fixture-etag".into()),
            })
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = MemoryVault::new();
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut providers = test_provider_registry();
    let discoverer = ImmediateDiscovery;
    let mut pending_catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(true);
    let (sink, mut frames) = channel_sink();
    handle_provider_configure(
        ProviderConfigureContext {
            profile_id: "test-profile",
            store: &store,
            accounts: &mut accounts,
            snapshot: &snapshot,
            vault: &vault,
            management: Some(&management),
            providers: &mut providers,
            pending_catalog_discoveries: &mut pending_catalog_discoveries,
            endpoint_validator: Arc::new(CanonicalEndpoint),
            model_discoverer: &discoverer,
        },
        ProviderConfigureJob {
            command_id: "configure-live-router".into(),
            input: ProviderConfigureInput {
                provider: "router".into(),
                api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
                origin: Some("http://127.0.0.1:18080/".into()),
                auth_requirement: Some(ProviderAuthRequirementWire::None),
                enabled: true,
                trust: Some(haider_rpc::ProviderTrustWire::Full),
                models: Vec::new(),
                default_model: None,
                response_open_timeout_ms: Some(45_000),
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
            },
            probe_secret: None,
            expected_revision: 0,
            route: LoginRoute {
                request_id: RequestId::new("configure-live-router-request"),
                sink,
            },
        },
    )
    .await;

    match frames.try_recv().expect("configure response") {
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { provider, revision },
            ..
        } => {
            assert_eq!(revision, 1);
            assert_eq!(provider.provider, "router");
            assert!(provider.models.is_empty());
            assert!(provider.default_model.is_none());
            assert!(provider.auth_methods.is_empty());
        }
        other => panic!("unexpected configure response: {other:?}"),
    }
    assert!(
        store
            .provider_models("router".into())
            .await
            .expect("read provider cache")
            .is_none(),
        "configuration must not fabricate an empty fetched cache"
    );
    assert_eq!(
        pending_catalog_discoveries.providers,
        HashSet::from(["router".to_owned()])
    );
    store.close().await.expect("close store");
}

#[tokio::test]
async fn endpoint_transport_failure_is_a_typed_unreachable_probe_error() {
    struct TransportFailureEndpoint;

    #[async_trait::async_trait]
    impl ProviderEndpointValidator for TransportFailureEndpoint {
        async fn validate(&self, _origin: &str) -> Result<String, HaiderError> {
            Err(HaiderError::new(
                ErrorCode::ProviderError,
                "fixture connection refused",
                true,
            ))
        }
    }

    struct UnusedDiscovery;

    #[async_trait::async_trait]
    impl ProviderModelDiscoverer for UnusedDiscovery {
        async fn discover(
            &self,
            _source: CatalogSource,
            _destination: CatalogDestination,
            _access_token: Option<&str>,
            _etag: Option<&str>,
        ) -> Result<DiscoveredCatalog, CatalogError> {
            panic!("endpoint failure must stop before discovery")
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = MemoryVault::new();
    let mut providers = test_provider_registry();
    let discoverer = UnusedDiscovery;
    let mut pending_catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(true);
    let (sink, mut frames) = channel_sink();
    handle_provider_configure(
        ProviderConfigureContext {
            profile_id: "test-profile",
            store: &store,
            accounts: &mut accounts,
            snapshot: &snapshot,
            vault: &vault,
            management: None,
            providers: &mut providers,
            pending_catalog_discoveries: &mut pending_catalog_discoveries,
            endpoint_validator: Arc::new(TransportFailureEndpoint),
            model_discoverer: &discoverer,
        },
        ProviderConfigureJob {
            command_id: "configure-unreachable-router".into(),
            input: ProviderConfigureInput {
                provider: "router".into(),
                api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
                origin: Some("http://127.0.0.1:9".into()),
                auth_requirement: Some(ProviderAuthRequirementWire::None),
                enabled: true,
                trust: Some(haider_rpc::ProviderTrustWire::Full),
                models: Vec::new(),
                default_model: None,
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
            },
            probe_secret: None,
            expected_revision: 0,
            route: LoginRoute {
                request_id: RequestId::new("configure-unreachable-router-request"),
                sink,
            },
        },
    )
    .await;
    match frames.try_recv().expect("typed endpoint response") {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    retryable: true,
                    data:
                        Some(ErrorData::ProviderProbeFailed {
                            provider,
                            failure: ProviderProbeFailureWire::Unreachable,
                        }),
                    ..
                },
            ..
        } => assert_eq!(provider, "router"),
        other => panic!("unexpected endpoint failure response: {other:?}"),
    }
    store.close().await.expect("close store");
}

#[tokio::test]
async fn custom_login_validation_authenticates_with_models_get_not_inference() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind custom login catalog");
    let origin = format!("http://{}", listener.local_addr().expect("catalog address"));
    let fixture = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept login validation");
        let mut request = vec![0_u8; 8_192];
        let read = socket
            .read(&mut request)
            .await
            .expect("read login validation");
        let request = String::from_utf8_lossy(&request[..read]);
        assert!(request.starts_with("GET /v1/models HTTP/1.1"));
        assert!(!request.contains("/chat/completions"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer custom-login-key\r\n")
        );
        let body = br#"{"data":[{"id":"router-model"}]}"#;
        let headers = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket
            .write_all(headers.as_bytes())
            .await
            .expect("write login catalog headers");
        socket
            .write_all(body)
            .await
            .expect("write login catalog body");
    });
    let validated = validate_custom_provider_key(
        &origin,
        "router",
        ProviderApiFamilyWire::OpenAiChatCompletions,
        b"custom-login-key",
    )
    .await
    .expect("custom login validation");
    assert_eq!(validated.identity, "router api key");
    fixture.await.expect("login catalog fixture");
}

const OAUTH_IMPORT_ENV_CHILD: &str = "HAIDER_TEST_OAUTH_IMPORT_ENV_CHILD";

/// P0 outer-bound pin: even a blocking worker outside Tokio's cancellation
/// domain produces a typed retryable result before the connection can hang.
#[tokio::test]
async fn device_discovery_blocking_worker_has_one_continuous_deadline() {
    let (release, blocked) = std::sync::mpsc::sync_channel(1);
    let worker = tokio::task::spawn_blocking(move || {
        let _ = blocked.recv();
    });
    let error = await_device_discovery_worker(worker, Duration::from_millis(25))
        .await
        .expect_err("blocking discovery worker must time out");
    assert_eq!(error.code, ErrorCode::ProviderError);
    assert!(error.retryable);
    assert!(error.message.contains("deadline elapsed"));
    let _ = release.send(());
}

fn run_oauth_import_env_child(test_name: &str, overrides: &[(&str, &std::path::Path)]) -> bool {
    if std::env::var_os(OAUTH_IMPORT_ENV_CHILD).is_some() {
        return false;
    }
    let mut command = std::process::Command::new(
        std::env::current_exe().expect("current daemon test executable"),
    );
    command
        .args(["--exact", test_name, "--nocapture"])
        .env(OAUTH_IMPORT_ENV_CHILD, "1");
    for (key, path) in overrides {
        command.env(key, path);
        #[cfg(windows)]
        if *key == "HOME" {
            // Production prefers USERPROFILE on Windows. Keep the respawned
            // fixture hermetic instead of inheriting the runner account.
            command.env("USERPROFILE", path);
        }
    }
    let output = command.output().expect("spawn isolated import test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated import test failed\nstderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(
        stdout.contains("running 1 test"),
        "isolated import test did not run\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    true
}

const CODEX_IMPORT_FIXTURE_1: &[u8] = br#"{
  "OPENAI_API_KEY": null,
  "tokens": {
    "id_token": "fake-id-token-1",
    "access_token": "fake-access-token-1",
    "refresh_token": "fake-refresh-token-1",
    "account_id": "fake-account-1"
  },
  "last_refresh": "2026-07-30T00:00:00Z"
}"#;

const CODEX_IMPORT_FIXTURE_2: &[u8] = br#"{
  "tokens": {
    "id_token": "fake-id-token-2",
    "access_token": "fake-access-token-2",
    "refresh_token": "fake-refresh-token-2",
    "account_id": "fake-account-1"
  }
}"#;

const CLAUDE_IMPORT_FIXTURE: &[u8] = br#"{
  "claudeAiOauth": {
    "accessToken": "fake-claude-access-token-1",
    "refreshToken": "fake-claude-refresh-token-1",
    "expiresAt": 4102444800123,
    "scopes": ["user:inference"],
    "subscriptionType": "max"
  }
}"#;

const CLAUDE_READ_THROUGH_FIXTURE: &[u8] = br#"{
  "claudeAiOauth": {
    "accessToken": "fake-claude-live-access-token-2",
    "refreshToken": "fake-claude-live-refresh-token-2",
    "expiresAt": 4102444800999,
    "scopes": ["user:inference"],
    "subscriptionType": "max"
  }
}"#;

pub(super) struct StubAccountClaudeNative {
    state: StdMutex<Result<Vec<u8>, ClaudeNativeCredentialFailure>>,
    reads: std::sync::atomic::AtomicUsize,
    events: StdMutex<Vec<ClaudeNativeReadEvent>>,
}

impl StubAccountClaudeNative {
    fn with_bytes(bytes: &[u8]) -> Self {
        Self {
            state: StdMutex::new(Ok(bytes.to_vec())),
            reads: std::sync::atomic::AtomicUsize::new(0),
            events: StdMutex::new(Vec::new()),
        }
    }

    pub(super) fn unavailable() -> Self {
        Self {
            state: StdMutex::new(Err(ClaudeNativeCredentialFailure::Missing)),
            reads: std::sync::atomic::AtomicUsize::new(0),
            events: StdMutex::new(Vec::new()),
        }
    }

    fn replace(&self, bytes: &[u8]) {
        if let Ok(mut current) = self.state.lock() {
            *current = Ok(bytes.to_vec());
        }
    }

    fn fail(&self, failure: ClaudeNativeCredentialFailure) {
        if let Ok(mut current) = self.state.lock() {
            *current = Err(failure);
        }
    }

    pub(super) fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn events(&self) -> Vec<ClaudeNativeReadEvent> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }
}

impl ClaudeNativeCredentialStore for StubAccountClaudeNative {
    fn read(
        &self,
        event: ClaudeNativeReadEvent,
    ) -> Result<crate::oauth::ClaudeCredentialInput, ClaudeNativeCredentialFailure> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.events
            .lock()
            .map_err(|_| ClaudeNativeCredentialFailure::Unavailable)?
            .push(event);
        self.state
            .lock()
            .map_err(|_| ClaudeNativeCredentialFailure::Unavailable)?
            .clone()
            .map(|bytes| crate::oauth::ClaudeCredentialInput {
                location: std::path::PathBuf::from("mock native store: Claude Code-credentials"),
                bytes: Zeroizing::new(bytes),
                native_owner: true,
            })
    }
}

struct CountingAnthropicRefreshExchange {
    calls: std::sync::atomic::AtomicUsize,
    refresh_token_fingerprints: StdMutex<Vec<[u8; 32]>>,
}

impl CountingAnthropicRefreshExchange {
    fn new() -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            refresh_token_fingerprints: StdMutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn refresh_token_fingerprints(&self) -> Vec<[u8; 32]> {
        self.refresh_token_fingerprints
            .lock()
            .map(|fingerprints| fingerprints.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl OAuthRefreshExchange for CountingAnthropicRefreshExchange {
    async fn exchange(
        &self,
        _client: &reqwest::Client,
        _registration: &OAuthProviderRegistration,
        refresh_token: &[u8],
        _device_id: Option<&SecretHandle>,
    ) -> Result<Zeroizing<Vec<u8>>, OAuthPublicError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut fingerprints) = self.refresh_token_fingerprints.lock() {
            fingerprints.push(*blake3::hash(refresh_token).as_bytes());
        }
        Ok(Zeroizing::new(
            br#"{"access_token":"fake-anthropic-grant-access-token","refresh_token":"fake-anthropic-grant-refresh-token","token_type":"Bearer","expires_in":3600,"scope":"user:inference"}"#
                .to_vec(),
        ))
    }
}

#[derive(Clone, Copy)]
enum ImportRefreshMode {
    Success,
    InvalidGrant,
}

struct ImportRefreshServer {
    address: std::net::SocketAddr,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    refresh_token_fingerprints: Arc<StdMutex<Vec<[u8; 32]>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ImportRefreshServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ImportRefreshServer {
    async fn start(mode: ImportRefreshMode) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind import refresh server");
        let address = listener.local_addr().expect("import refresh address");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh_token_fingerprints = Arc::new(StdMutex::new(Vec::new()));
        let calls_for_task = Arc::clone(&calls);
        let refresh_token_fingerprints_for_task = Arc::clone(&refresh_token_fingerprints);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let calls = Arc::clone(&calls_for_task);
                let refresh_token_fingerprints = Arc::clone(&refresh_token_fingerprints_for_task);
                tokio::spawn(async move {
                    serve_import_refresh(stream, mode, calls, refresh_token_fingerprints).await;
                });
            }
        });
        Self {
            address,
            calls,
            refresh_token_fingerprints,
            task,
        }
    }

    fn catalog(&self) -> OAuthProviderCatalog {
        import_refresh_catalog(&format!("http://{}/token", self.address))
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn refresh_token_fingerprints(&self) -> Vec<[u8; 32]> {
        self.refresh_token_fingerprints
            .lock()
            .map(|fingerprints| fingerprints.clone())
            .unwrap_or_default()
    }
}

fn import_refresh_catalog(token_endpoint: &str) -> OAuthProviderCatalog {
    let registration = OAuthProviderRegistration::new(
        OPENAI_OAUTH_PROVIDER_NAME,
        "https://auth.openai.com",
        "http://127.0.0.1:1/authorize",
        token_endpoint,
        "app_EMoamEEZ73f0CkXaXp7hrann",
        ["openid", "profile", "email", "offline_access"].map(str::to_owned),
        "app_EMoamEEZ73f0CkXaXp7hrann",
        None,
        true,
        Arc::new(UnusedIdentityVerifier),
    )
    .expect("import refresh registration")
    .with_test_refresh_shape(OAuthTokenRequestEncoding::Json, false);
    OAuthProviderCatalog::with_test_registrations([registration]).expect("import refresh catalog")
}

fn anthropic_import_refresh_catalog(token_endpoint: &str) -> OAuthProviderCatalog {
    let registration = OAuthProviderRegistration::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        "https://claude.ai",
        "http://127.0.0.1:1/authorize",
        token_endpoint,
        crate::oauth::CLAUDE_DEFAULT_CLIENT_ID,
        ["user:inference".to_owned()],
        crate::oauth::CLAUDE_DEFAULT_CLIENT_ID,
        None,
        true,
        Arc::new(UnusedIdentityVerifier),
    )
    .expect("Anthropic import refresh registration")
    .with_test_refresh_shape(OAuthTokenRequestEncoding::Json, false);
    OAuthProviderCatalog::with_test_registrations([registration])
        .expect("Anthropic import refresh catalog")
}

async fn serve_import_refresh(
    mut stream: TcpStream,
    mode: ImportRefreshMode,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    refresh_token_fingerprints: Arc<StdMutex<Vec<[u8; 32]>>>,
) {
    let mut request = Vec::new();
    let body_start = loop {
        let mut chunk = [0_u8; 1024];
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..read]);
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.strip_prefix("Content-Length:")
                    .or_else(|| line.strip_prefix("content-length:"))
            })
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if request.len() >= header_end.saturating_add(4).saturating_add(content_length) {
            break header_end.saturating_add(4);
        }
    };
    if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request[body_start..])
        && let Some(refresh_token) = body
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
        && let Ok(mut fingerprints) = refresh_token_fingerprints.lock()
    {
        fingerprints.push(*blake3::hash(refresh_token.as_bytes()).as_bytes());
    }
    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = match mode {
        ImportRefreshMode::Success => (
            "200 OK",
            r#"{"access_token":"fake-refreshed-access-token","refresh_token":"fake-rotated-refresh-token","token_type":"Bearer","expires_in":3600,"scope":"openid profile email offline_access"}"#,
        ),
        ImportRefreshMode::InvalidGrant => (
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"expired fixture grant"}"#,
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn start_oauth_import_test_actor(
    store: &SqliteStoreHandle,
    vault: Arc<MemoryVault>,
    reserved_aliases: HashSet<String>,
    refresh_fences: RefreshFenceRegistry,
) -> (AccountActorHandle, AccountsSnapshot, ManagementSnapshot) {
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: Some(management.clone()),
        // Isolated import tests drive discovery through their explicit
        // commands. Automatic catalog work would add an actor-scheduled
        // flight after a credential commit and race their revision checks.
        device_discovery: DeviceDiscoverySnapshot::new(true),
        profile_id: "oauth-import-test".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases,
        refresh_fences,
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    (actor, snapshot, management)
}

fn start_oauth_import_heal_test_actor(
    store: &SqliteStoreHandle,
    vault: Arc<MemoryVault>,
    catalog: OAuthProviderCatalog,
) -> (
    AccountActorHandle,
    CredentialBroker,
    AccountsSnapshot,
    RefreshFenceRegistry,
) {
    start_oauth_import_heal_test_actor_with_native(
        store,
        vault,
        catalog,
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
        None,
    )
}

fn start_oauth_import_heal_test_actor_with_native(
    store: &SqliteStoreHandle,
    vault: Arc<MemoryVault>,
    catalog: OAuthProviderCatalog,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
    refresh_exchange: Option<Arc<dyn OAuthRefreshExchange>>,
) -> (
    AccountActorHandle,
    CredentialBroker,
    AccountsSnapshot,
    RefreshFenceRegistry,
) {
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let refresh_fences = RefreshFenceRegistry::default();
    let broker_vault = vault.clone() as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let broker_fences = refresh_fences.clone();
    let (actor, broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: vault as Arc<dyn Vault>,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management),
            // Import-healing tests drive every broker resolution explicitly.
            // Automatic catalog discovery would start an unrelated resolution
            // flight after import and make the result depend on actor timing.
            device_discovery: DeviceDiscoverySnapshot::new(true),
            profile_id: "oauth-import-heal-test".into(),
            default_model: "unused".into(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: refresh_fences.clone(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            let broker = CredentialBroker::new_with_fences(
                broker_vault,
                catalog,
                broker_snapshot,
                commands,
                broker_fences,
            )?;
            match refresh_exchange {
                Some(exchange) => broker.with_refresh_exchange(exchange),
                None => Ok(broker),
            }
        },
        Arc::new(ProductionProviderModelDiscoverer),
        Arc::new(UnreachableGcloud),
        claude_native,
    )
    .expect("OAuth import heal actor");
    (actor, broker, snapshot, refresh_fences)
}

/// Always reports the R10 "validation unavailable" arm — the retryable
/// failure that leaves the secret with the COMMAND — and counts its calls,
/// so a reused expired secret is visible as a second validation.
#[derive(Default)]
struct UnavailableValidator {
    calls: std::sync::atomic::AtomicUsize,
}

impl UnavailableValidator {
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CredentialValidator for UnavailableValidator {
    fn supports(&self, provider: &str) -> bool {
        provider == "anthropic"
    }

    async fn validate(
        &self,
        _provider: &str,
        _model: &str,
        _secret: &[u8],
        _endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ValidationError {
            kind: ValidationFailureKind::Unavailable,
            message: "credential validation reported Overloaded".into(),
        })
    }
}

fn login_job(
    command_id: &str,
    request_id: &str,
    secret: Option<&[u8]>,
    sink: &Arc<dyn FrameSink>,
) -> LoginJob {
    LoginJob {
        command_id: command_id.to_owned(),
        provider: "anthropic".into(),
        display_alias: Some("work".into()),
        validation_model: Some("claude-test".into()),
        replace_existing: false,
        secret: secret.map(|bytes| Zeroizing::new(bytes.to_vec())),
        route: LoginRoute {
            request_id: RequestId::new(request_id),
            sink: Arc::clone(sink),
        },
    }
}

pub(super) fn expect_error(frame: WireFrame) -> (String, bool) {
    match frame {
        WireFrame::Response {
            body: ResponseBody::Error {
                code, retryable, ..
            },
            ..
        } => (code, retryable),
        other => panic!("expected a correlated error, got {other:?}"),
    }
}

/// A failed receipt/revision commit retains the prior management revision,
/// while the execution snapshot reflects the externally persisted account.
///
/// MUTATION CHECK: move `publish_management_snapshot` above
/// `finalize_login_receipt` in `finalize_and_respond`. Expected runtime
/// failure: after receipt finalization is refused, the management descriptor appears
/// even though the response is an error and its revision is still zero.
#[tokio::test]
async fn login_publishes_only_after_receipt_and_revision_commit() {
    struct HeldSuccessValidator {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl CredentialValidator for HeldSuccessValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == "anthropic"
        }

        async fn validate(
            &self,
            _provider: &str,
            _model: &str,
            _secret: &[u8],
            _endpoint: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(ValidatedIdentity {
                identity: "held success".into(),
            })
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let vault = Arc::new(MemoryVault::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(HeldSuccessValidator {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }),
        snapshot: Arc::clone(&snapshot),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "publish-order".into(),
        default_model: "claude-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::Login(Box::new(login_job(
            "publish-order-command",
            "publish-order-request",
            Some(b"publish-order-secret"),
            &sink,
        ))))
        .await
        .expect("send login");

    entered.notified().await;
    let database =
        rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("fixture database");
    database.execute_batch("CREATE TRIGGER login_pause_finalization BEFORE UPDATE OF state ON command_receipts WHEN NEW.command_id = 'publish-order-command' AND NEW.state = 'committed' BEGIN SELECT RAISE(ABORT, 'synthetic finalization failure'); END;").expect("refuse receipt finalization after lifecycle intent and account persistence");
    release.notify_one();
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("response deadline")
        .expect("response");
    let (code, retryable) = expect_error(frame);
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(retryable);
    assert!(
        !vault.list().expect("vault list").is_empty(),
        "external vault mutation must have succeeded before finalization failed"
    );
    assert_eq!(
        snapshot.lock().expect("resolver snapshot").len(),
        1,
        "execution sees the externally saved account despite the failed receipt"
    );
    let view = management.read().expect("management snapshot");
    assert_eq!(view.revision, 0);
    assert!(view.descriptors.is_empty());

    actor.shutdown().await;
}

// MUTATION CHECK (R7/R10 pending-command secret TTL): disable BOTH
// enforcement sites — `handle_login`'s claim guard
// `Some(entry) if entry.claimed_at.elapsed() < SECRET_TTL` and the actor
// loop's `pending.retain(|_, entry| entry.claimed_at.elapsed() < SECRET_TTL)`
// — by replacing each condition with `true`. Expected failure: the expired
// secret is reused, so the stage-less retry validates a SECOND time and
// answers `provider_error` instead of `restage_required`, the pending map is
// not empty at the assertion, and the validator call count is 2.
#[tokio::test(start_paused = true)]
async fn pending_login_secret_past_the_ttl_is_wiped_and_forces_restage() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let vault = MemoryVault::default();
    let validator = UnavailableValidator::default();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let mut pending: HashMap<String, PendingSecret> = HashMap::new();
    let (sink, mut frames) = channel_sink();

    // Retryable validation failure: the COMMAND keeps the claimed secret so
    // the same command can retry without retyping the key.
    handle_login(
        &RefreshFenceRegistry::default(),
        &store,
        &mut accounts,
        &vault,
        &validator,
        &snapshot,
        None,
        &mut login_registry(),
        "profile-ttl",
        "claude-test",
        &mut pending,
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        &HashSet::new(),
        login_job("command-ttl", "req-1", Some(b"sk-retained"), &sink),
    )
    .await;
    let (code, retryable) = expect_error(
        frames
            .try_recv()
            .unwrap_or_else(|error| panic!("first login response: {error}")),
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(retryable, "validation unavailability must be retryable");
    assert!(
        pending.contains_key("command-ttl"),
        "a retryable validation must retain the command-owned secret"
    );
    assert_eq!(validator.calls(), 1);

    tokio::time::advance(SECRET_TTL + Duration::from_secs(1)).await;

    // Stage-less retry of the SAME command, now past the TTL.
    handle_login(
        &RefreshFenceRegistry::default(),
        &store,
        &mut accounts,
        &vault,
        &validator,
        &snapshot,
        None,
        &mut login_registry(),
        "profile-ttl",
        "claude-test",
        &mut pending,
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        &HashSet::new(),
        login_job("command-ttl", "req-2", None, &sink),
    )
    .await;
    let (code, retryable) = expect_error(
        frames
            .try_recv()
            .unwrap_or_else(|error| panic!("retry response: {error}")),
    );
    // The WIRE literal, not just the constant (see the haider-rpc golden
    // `account_and_vault_stable_codes_pin_their_wire_literals`).
    assert_eq!(
        code, "restage_required",
        "an expired command-owned secret must force an explicit restage"
    );
    assert_eq!(code, ERROR_CODE_RESTAGE_REQUIRED);
    assert!(retryable, "restage_required is retryable once re-staged");

    // WIPED, not merely unreachable: the entry is gone from the pending map,
    // dropping (and zeroizing) the secret with it.
    assert!(
        pending.is_empty(),
        "an expired pending secret must be wiped, not parked"
    );
    assert_eq!(
        validator.calls(),
        1,
        "an expired secret must never reach the validator again"
    );

    // Neither leg persisted anything.
    assert!(
        vault
            .list()
            .unwrap_or_else(|error| panic!("{error:?}"))
            .is_empty(),
        "no vault entries"
    );
    assert!(accounts.list().is_empty(), "no descriptors");

    store
        .close()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
}

// MUTATION CHECK (same two TTL sites, driven through the ACTOR loop): with
// both conditions replaced by `true` the expired secret survives the actor's
// pre-command sweep and is handed to validation again, so the second
// response below is `provider_error`, not `restage_required`.
#[tokio::test(start_paused = true)]
async fn account_actor_answers_restage_required_after_the_pending_ttl() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let validator = Arc::new(UnavailableValidator::default());
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::default()) as Arc<dyn Vault>,
        validator: Arc::clone(&validator) as Arc<dyn CredentialValidator>,
        snapshot,
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "profile-ttl-actor".into(),
        default_model: "claude-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    commands
        .send(AccountCommand::Login(Box::new(login_job(
            "command-actor-ttl",
            "req-actor-1",
            Some(b"sk-retained"),
            &sink,
        ))))
        .await
        .unwrap_or_else(|_| panic!("actor admits the first login"));
    let (code, retryable) = expect_error(
        frames
            .recv()
            .await
            .unwrap_or_else(|| panic!("first login response")),
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(retryable);

    tokio::time::advance(SECRET_TTL + Duration::from_secs(1)).await;

    commands
        .send(AccountCommand::Login(Box::new(login_job(
            "command-actor-ttl",
            "req-actor-2",
            None,
            &sink,
        ))))
        .await
        .unwrap_or_else(|_| panic!("actor admits the stage-less retry"));
    let (code, retryable) = expect_error(
        frames
            .recv()
            .await
            .unwrap_or_else(|| panic!("retry response")),
    );
    assert_eq!(
        code, "restage_required",
        "the actor must not hand an expired secret back to validation"
    );
    assert!(retryable);
    assert_eq!(
        validator.calls(),
        1,
        "an expired secret must never reach the validator again"
    );

    actor.shutdown().await;
    store
        .close()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
}

/// Receipt-shape laws for the login command (the first non-wire receipt
/// caller): fresh claim, pending resume, committed replay, digest mismatch,
/// failed-terminal replay, and the reconciliation scan.
#[tokio::test]
async fn login_receipt_claims_replay_and_reject_like_every_r2_command() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let identity = identity_for("profile-a", "command-1");
    let json = identity
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest = blake3::hash(json.as_bytes()).to_hex().to_string();

    // Fresh claim, then pending resume on re-claim.
    let claim = store
        .login_claim_receipt("command-1".into(), digest.clone(), json.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    assert_eq!(claim, LoginClaim::Fresh);
    let claim = store
        .login_claim_receipt("command-1".into(), digest.clone(), json.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    assert_eq!(claim, LoginClaim::ResumePending);

    // Same command with a DIFFERENT semantic body is rejected (R7: changing
    // provider/resolved-model/alias under a reused command id).
    let other = LoginIdentity {
        provider: "anthropic".into(),
        resolved_model: "claude-other".into(),
        display_alias: None,
        physical_alias: identity.physical_alias.clone(),
        replace_existing: false,
    };
    let other_json = other
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let other_digest = blake3::hash(other_json.as_bytes()).to_hex().to_string();
    let mismatch = store
        .login_claim_receipt("command-1".into(), other_digest, other_json)
        .await
        .expect_err("different body under a reused command id must be rejected");
    assert!(mismatch.message.contains("different method or semantic"));

    // The scan sees the pending row.
    let rows = store
        .login_receipts()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "pending");

    // Finalize commits the descriptor response; a replay returns it.
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(identity.physical_alias.clone()),
        provider: "anthropic".into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "work".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    store
        .finalize_login_receipt(
            "command-1".into(),
            LoginReceiptResponse {
                descriptor: descriptor.clone(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let claim = store
        .login_claim_receipt("command-1".into(), digest, json)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    match claim {
        LoginClaim::Committed(response) => {
            assert_eq!(response.descriptor, descriptor);
        }
        other => panic!("expected committed replay, got {other:?}"),
    }

    // A definitive failure records terminally and a replay is a typed error.
    let identity_2 = identity_for("profile-a", "command-2");
    let json_2 = identity_2
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_2 = blake3::hash(json_2.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-2".into(), digest_2.clone(), json_2.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    store
        .fail_login_receipt(
            "command-2".into(),
            LoginReceiptFailure {
                code: "unauthorized".into(),
                message: "credential validation reported Authentication".into(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let replay = store
        .login_claim_receipt("command-2".into(), digest_2, json_2)
        .await
        .expect_err("failed login receipts are terminal");
    assert!(replay.message.contains("already recorded as failed"));

    // Failed receipts are excluded from the reconciliation scan.
    let rows = store
        .login_receipts()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    assert_eq!(
        rows.len(),
        1,
        "only the committed receipt remains scannable"
    );
    assert_eq!(rows[0].state, "committed");

    store
        .close()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
}

/// Pre-ready reconciliation allocates the missing final revision once after
/// durable descriptor state proves the external mutation succeeded.
///
/// MUTATION CHECK: remove the `finalize_reconciled` call from the
/// pending-plus-descriptor branch of `reconcile_login_receipts`. Expected
/// runtime failure: the first reconciliation leaves revision zero and the
/// receipt pending instead of committing revision one.
#[tokio::test]
async fn login_reconciliation_advances_a_missing_revision_exactly_once() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let identity = identity_for("reconcile-revision", "reconcile-command");
    let request_json = identity.canonical_json().expect("request JSON");
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    store
        .login_claim_receipt("reconcile-command".into(), request_digest, request_json)
        .await
        .expect("claim receipt");

    let alias = CredentialAlias::new(identity.physical_alias.clone());
    let mut accounts = memory_accounts();
    accounts
        .add(descriptor_for(
            &identity,
            &alias,
            Some("reconciled".into()),
            None,
        ))
        .expect("persist descriptor");
    let vault = VaultProvision::Available(Arc::new(MemoryVault::new()) as Arc<dyn Vault>);

    reconcile_login_receipts(&store, &mut accounts, &vault)
        .await
        .expect("first reconciliation");
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    let rows = store.login_receipts().await.expect("receipt rows");
    assert_eq!(rows[0].state, "committed");
    assert_eq!(rows[0].final_revision, Some(1));

    reconcile_login_receipts(&store, &mut accounts, &vault)
        .await
        .expect("second reconciliation");
    assert_eq!(
        store.management_revision().await.expect("stable revision"),
        1
    );
}

// MUTATION CHECK (R10 step 10): make `reconcile_login_receipts` skip the
// vault-only arm (treat pending+vault as "neither"). Expected failure: the
// vault-only boundary below never produces a descriptor and its receipt
// stays pending.
#[tokio::test]
async fn reconciliation_closes_every_login_crash_boundary() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::default());
    let provision = VaultProvision::Available(vault.clone() as Arc<dyn Vault>);
    let mut accounts = memory_accounts();

    // Boundary A — claimed, nothing else (crash before vault write): stays
    // pending, waiting for the same command with a fresh stage.
    let identity_a = identity_for("profile-r", "command-a");
    let json_a = identity_a
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_a = blake3::hash(json_a.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-a".into(), digest_a, json_a)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));

    // Boundary B — vault written, descriptor missing (crash between
    // Keychain and descriptor save): resume the descriptor commit and
    // finalize.
    let identity_b = identity_for("profile-r", "command-b");
    let json_b = identity_b
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_b = blake3::hash(json_b.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-b".into(), digest_b, json_b)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    vault
        .put(
            &CredentialAlias::new(identity_b.physical_alias.clone()),
            b"sk-vault-only",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));

    // Boundary C — vault + descriptor, receipt still pending (crash before
    // finalization): finalize the committed response.
    let identity_c = identity_for("profile-r", "command-c");
    let json_c = identity_c
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_c = blake3::hash(json_c.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-c".into(), digest_c, json_c)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    vault
        .put(
            &CredentialAlias::new(identity_c.physical_alias.clone()),
            b"sk-both",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
    accounts
        .add(descriptor_for(
            &identity_c,
            &CredentialAlias::new(identity_c.physical_alias.clone()),
            None,
            None,
        ))
        .unwrap_or_else(|error| panic!("{error:?}"));

    // Boundary D — committed receipt but the descriptor file lost the row
    // (descriptor-store rollback after the fact): self-heal from the
    // durable response without stealing active.
    let identity_d = identity_for("profile-r", "command-d");
    let json_d = identity_d
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_d = blake3::hash(json_d.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-d".into(), digest_d, json_d)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let descriptor_d = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(identity_d.physical_alias.clone()),
        provider: "anthropic".into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "healed".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    store
        .finalize_login_receipt(
            "command-d".into(),
            LoginReceiptResponse {
                descriptor: descriptor_d.clone(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));

    // Boundary E — an in-place replacement starts with BOTH old facts
    // present. Their presence is ambiguous, so startup must leave the
    // replacement pending for a same-command fresh stage.
    let mut identity_e = identity_for("profile-r", "command-e");
    identity_e.replace_existing = true;
    let json_e = identity_e
        .canonical_json()
        .unwrap_or_else(|error| panic!("{error:?}"));
    let digest_e = blake3::hash(json_e.as_bytes()).to_hex().to_string();
    let _ = store
        .login_claim_receipt("command-e".into(), digest_e, json_e)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let alias_e = CredentialAlias::new(identity_e.physical_alias.clone());
    vault
        .put(&alias_e, b"old-replacement-key")
        .unwrap_or_else(|error| panic!("{error:?}"));
    let mut descriptor_e = descriptor_for(&identity_e, &alias_e, Some("old identity".into()), None);
    descriptor_e.active = false;
    accounts
        .add(descriptor_e)
        .unwrap_or_else(|error| panic!("{error:?}"));

    reconcile_login_receipts(&store, &mut accounts, &provision)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));

    // A: still pending (fresh-stage retry path).
    let rows = store
        .login_receipts()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let state_of = |command: &str| {
        rows.iter()
            .find(|row| row.command_id == command)
            .map(|row| row.state.clone())
            .unwrap_or_else(|| panic!("receipt {command} missing"))
    };
    assert_eq!(state_of("command-a"), "pending");
    assert_eq!(state_of("command-b"), "committed");
    assert_eq!(state_of("command-c"), "committed");
    assert_eq!(state_of("command-d"), "committed");
    assert_eq!(state_of("command-e"), "pending");

    // B and C produced descriptors; D self-healed WITHOUT stealing the
    // provider's active slot (C's earlier active survives).
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_b.physical_alias.clone()))
            .is_some()
    );
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_d.physical_alias.clone()))
            .is_some_and(|descriptor| !descriptor.active)
    );
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_a.physical_alias.clone()))
            .is_none(),
        "boundary A must not fabricate a descriptor"
    );
    assert_eq!(
        accounts
            .get(&alias_e)
            .expect("old replacement descriptor remains")
            .identity,
        "old identity"
    );

    store
        .close()
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
}

#[tokio::test]
async fn oauth_account_add_receipt_is_distinct_idempotent_and_secret_free() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let identity = oauth_identity_for("profile-o", "oauth-command");
    let request_json = identity.canonical_json().expect("canonical OAuth identity");
    let digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    for secret in [
        "OAUTH_ACCESS_RECEIPT_SENTINEL_1fa2",
        "OAUTH_REFRESH_RECEIPT_SENTINEL_9c31",
        "oauth-ready-ref-must-not-persist",
    ] {
        assert!(!request_json.contains(secret));
    }
    assert_eq!(
        store
            .account_add_claim_receipt(
                "oauth-command".into(),
                digest.clone(),
                request_json.clone(),
            )
            .await
            .expect("fresh"),
        AccountAddClaim::Fresh
    );
    assert_eq!(
        store
            .account_add_claim_receipt(
                "oauth-command".into(),
                digest.clone(),
                request_json.clone(),
            )
            .await
            .expect("resume"),
        AccountAddClaim::ResumePending
    );
    let descriptor = oauth_descriptor(
        &identity,
        &CredentialAlias::new(identity.physical_alias.clone()),
        &oauth_bundle(),
    );
    store
        .finalize_account_add_receipt(
            "oauth-command".into(),
            AccountAddReceiptResponse {
                descriptor: descriptor.clone(),
            },
        )
        .await
        .expect("finalize");
    assert!(matches!(
        store
            .account_add_claim_receipt("oauth-command".into(), digest, request_json)
            .await
            .expect("replay"),
        AccountAddClaim::Committed(response) if response.descriptor == descriptor
    ));

    // The method is deliberately not aliased to account.login_api.
    let login_identity = identity_for("profile-o", "oauth-command");
    let login_json = login_identity.canonical_json().expect("login identity");
    let login_digest = blake3::hash(login_json.as_bytes()).to_hex().to_string();
    let collision = store
        .login_claim_receipt("oauth-command".into(), login_digest, login_json)
        .await
        .expect_err("different durable methods cannot share a command id");
    assert!(collision.message.contains("different method or semantic"));

    store.close().await.expect("close");
}

#[tokio::test]
async fn oauth_account_add_never_exposes_initial_token_before_vault_persistence() {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct BlockingPutVault {
        inner: MemoryVault,
        entered: AtomicBool,
        release: (StdMutex<bool>, Condvar),
    }

    impl Vault for BlockingPutVault {
        fn put(
            &self,
            alias: &CredentialAlias,
            secret: &[u8],
        ) -> haider_accounts::AccountsResult<()> {
            self.entered.store(true, Ordering::SeqCst);
            let (lock, wake) = &self.release;
            let mut released = lock.lock().expect("release lock");
            while !*released {
                released = wake.wait(released).expect("release wait");
            }
            self.inner.put(alias, secret)
        }

        fn resolve(
            &self,
            alias: &CredentialAlias,
        ) -> haider_accounts::AccountsResult<haider_accounts::SecretHandle> {
            self.inner.resolve(alias)
        }

        fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
            self.inner.delete(alias)
        }

        fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
            self.inner.list()
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let vault = Arc::new(BlockingPutVault {
        inner: MemoryVault::new(),
        entered: AtomicBool::new(false),
        release: (StdMutex::new(false), Condvar::new()),
    });
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "profile-initial-persist".into(),
        default_model: "unused".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "oauth-initial-persist".into(),
            provider: "fake-oauth".into(),
            display_alias: "work-oauth".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                "fake-oauth",
                "work-oauth",
                oauth_bundle(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("oauth-initial-persist-request"),
                sink,
            },
        })))
        .await
        .expect("actor command");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !vault.entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("vault put entered");
    let alias = CredentialAlias::new("work-oauth");
    assert!(frames.try_recv().is_err(), "no response before vault put");
    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert!(
        vault.resolve(&alias).is_err(),
        "token is not yet resolvable"
    );
    {
        let (release, wake) = &vault.release;
        *release.lock().expect("release") = true;
        wake.notify_all();
    }
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("account response")
        .expect("account frame");
    assert!(matches!(
        frame,
        WireFrame::Response {
            body: ResponseBody::AccountAdd { .. },
            ..
        }
    ));
    assert!(vault.resolve(&alias).is_ok());
    assert_eq!(snapshot.lock().expect("snapshot").len(), 1);
    actor.shutdown().await;
    store.close().await.expect("close");
}

#[tokio::test]
async fn oauth_account_add_actor_crash_after_vault_put_reconciles_production_receipt() {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct PutThenBlockVault {
        inner: MemoryVault,
        target: CredentialAlias,
        persisted: AtomicBool,
        release: (StdMutex<bool>, Condvar),
    }

    impl Vault for PutThenBlockVault {
        fn put(
            &self,
            alias: &CredentialAlias,
            secret: &[u8],
        ) -> haider_accounts::AccountsResult<()> {
            self.inner.put(alias, secret)?;
            if alias != &self.target {
                return Ok(());
            }
            self.persisted.store(true, Ordering::SeqCst);
            let (lock, wake) = &self.release;
            let mut released = lock.lock().expect("release lock");
            while !*released {
                released = wake.wait(released).expect("release wait");
            }
            Ok(())
        }

        fn resolve(
            &self,
            alias: &CredentialAlias,
        ) -> haider_accounts::AccountsResult<haider_accounts::SecretHandle> {
            self.inner.resolve(alias)
        }

        fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
            self.inner.delete(alias)
        }

        fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
            self.inner.list()
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let vault = Arc::new(PutThenBlockVault {
        inner: MemoryVault::new(),
        target: CredentialAlias::new("work-oauth"),
        persisted: AtomicBool::new(false),
        release: (StdMutex::new(false), Condvar::new()),
    });
    let actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "profile-oauth-crash".into(),
        default_model: "unused".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "oauth-crash-command".into(),
            provider: "fake-oauth".into(),
            display_alias: "work-oauth".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                "fake-oauth",
                "work-oauth",
                oauth_bundle(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("oauth-crash-request"),
                sink,
            },
        })))
        .await
        .expect("actor command");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !vault.persisted.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("vault persisted before crash");
    assert!(
        vault
            .resolve(&oauth_staging_alias("oauth-crash-command"))
            .is_ok()
    );

    // Crash at the production seam: SQLite receipt is pending and the vault
    // write is durable, but the actor has not observed the worker return, so
    // neither descriptor nor response can have been published.
    actor.crash();
    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert!(frames.try_recv().is_err());
    {
        let (release, wake) = &vault.release;
        *release.lock().expect("release") = true;
        wake.notify_all();
    }
    let alias = CredentialAlias::new("work-oauth");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while vault.resolve(&alias).is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("durable vault value");

    let mut restarted_accounts = memory_accounts();
    reconcile_oauth_add_receipts(
        &store,
        &mut restarted_accounts,
        &VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
    )
    .await
    .expect("restart reconciliation");
    assert!(
        restarted_accounts.get(&alias).is_some(),
        "restart reconstructs the descriptor from the durable bundle"
    );
    let receipts = store.account_add_receipts().await.expect("receipt rows");
    assert!(receipts.iter().any(|receipt| {
        receipt.command_id == "oauth-crash-command" && receipt.state == "committed"
    }));
    store.close().await.expect("close");
}

#[tokio::test]
async fn oauth_reconciliation_closes_crash_before_and_after_vault_put() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let provision = VaultProvision::Available(vault.clone() as Arc<dyn Vault>);
    let mut accounts = memory_accounts();

    // A: receipt claimed, crash before vault put. Browser/ready objects are
    // gone after restart, so this stays pending for a fresh flow.
    let identity_a = oauth_identity_for("profile-r", "oauth-a");
    let json_a = identity_a.canonical_json().expect("identity A");
    let digest_a = blake3::hash(json_a.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .account_add_claim_receipt("oauth-a".into(), digest_a, json_a)
            .await
            .expect("claim A"),
        AccountAddClaim::Fresh
    );

    // B: vault bundle durable, crash before descriptor save. Reconciliation
    // verifies the versioned bundle, creates the OAuth descriptor, finalizes.
    let identity_b = oauth_identity_for("profile-r", "oauth-b");
    let json_b = identity_b.canonical_json().expect("identity B");
    let digest_b = blake3::hash(json_b.as_bytes()).to_hex().to_string();
    let _ = store
        .account_add_claim_receipt("oauth-b".into(), digest_b, json_b)
        .await
        .expect("claim B");
    let bundle_b = oauth_bundle();
    put_oauth_staging(
        Arc::clone(&vault) as Arc<dyn Vault>,
        &oauth_staging_alias("oauth-b"),
        &bundle_b,
    )
    .await
    .expect("current write stage B");
    vault
        .put(
            &CredentialAlias::new(identity_b.physical_alias.clone()),
            &bundle_b.encode().expect("encode B"),
        )
        .expect("vault B");

    // C: a historical writer without stages saved the bundle and descriptor,
    // then stopped before receipt finalization. Preserve its recovery too.
    let identity_c = oauth_identity_for("profile-r", "oauth-c");
    let json_c = identity_c.canonical_json().expect("identity C");
    let digest_c = blake3::hash(json_c.as_bytes()).to_hex().to_string();
    let _ = store
        .account_add_claim_receipt("oauth-c".into(), digest_c, json_c)
        .await
        .expect("claim C");
    let database = rusqlite::Connection::open(dir.path().join("store.sqlite"))
        .expect("historical fixture database");
    database.execute(
        "UPDATE command_receipts SET request_json = ?1, recovery_json = NULL WHERE command_id = 'oauth-c'",
        [identity_c.canonical_json().expect("historical coordinates C")],
    ).expect("historical unstaged receipt C");
    let bundle_c = oauth_bundle();
    vault
        .put(
            &CredentialAlias::new(identity_c.physical_alias.clone()),
            &bundle_c.encode().expect("encode C"),
        )
        .expect("vault C");
    accounts
        .add(oauth_descriptor(
            &identity_c,
            &CredentialAlias::new(identity_c.physical_alias.clone()),
            &bundle_c,
        ))
        .expect("descriptor C");

    // D: committed receipt survives a lost descriptor and self-heals without
    // stealing the active slot from the later credential.
    let identity_d = oauth_identity_for("profile-r", "oauth-d");
    let json_d = identity_d.canonical_json().expect("identity D");
    let digest_d = blake3::hash(json_d.as_bytes()).to_hex().to_string();
    let _ = store
        .account_add_claim_receipt("oauth-d".into(), digest_d, json_d)
        .await
        .expect("claim D");
    let mut descriptor_d = oauth_descriptor(
        &identity_d,
        &CredentialAlias::new(identity_d.physical_alias.clone()),
        &oauth_bundle(),
    );
    descriptor_d.active = true;
    store
        .finalize_account_add_receipt(
            "oauth-d".into(),
            AccountAddReceiptResponse {
                descriptor: descriptor_d.clone(),
            },
        )
        .await
        .expect("finalize D");

    reconcile_oauth_add_receipts(&store, &mut accounts, &provision)
        .await
        .expect("OAuth reconciliation");
    let rows = store.account_add_receipts().await.expect("receipt rows");
    let state = |command: &str| {
        rows.iter()
            .find(|row| row.command_id == command)
            .map(|row| row.state.as_str())
            .unwrap_or("missing")
    };
    assert_eq!(state("oauth-a"), "pending");
    assert_eq!(state("oauth-b"), "committed");
    assert_eq!(state("oauth-c"), "committed");
    assert_eq!(state("oauth-d"), "committed");
    assert!(vault.resolve(&oauth_staging_alias("oauth-b")).is_err());
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_a.physical_alias))
            .is_none()
    );
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_b.physical_alias))
            .is_some()
    );
    assert!(
        accounts
            .get(&CredentialAlias::new(identity_d.physical_alias))
            .is_some_and(|descriptor| !descriptor.active)
    );

    store.close().await.expect("close");
}

/// The revision-ordered durable lifecycle, not the historical add receipts,
/// is the authority used to rebuild the account projection.
///
/// MUTATION CHECK: stop recording/applying `DurableAccountMutation::Remove`
/// in startup reconciliation. Expected runtime failure: the fresh projection
/// below resurrects `removed-on-restart`; the neighbor/re-add assertions also
/// pin that the tombstone selects only its exact older incarnation.
#[tokio::test]
async fn committed_remove_tombstone_beats_only_the_fenced_add_incarnation() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let removed_alias = CredentialAlias::new("removed-on-restart");
    let neighbor_alias = CredentialAlias::new("neighbor-survives");
    let login_identity = |alias: &CredentialAlias| LoginIdentity {
        provider: "anthropic".into(),
        resolved_model: "claude-test".into(),
        display_alias: Some(alias.as_str().to_owned()),
        physical_alias: alias.as_str().to_owned(),
        replace_existing: false,
    };
    let descriptor = |alias: &CredentialAlias, identity: &str, active: bool| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: "anthropic".into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: identity.into(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };

    for (command, alias, identity, active) in [
        (
            "add-removed-old",
            &removed_alias,
            "removed old incarnation",
            true,
        ),
        (
            "add-neighbor",
            &neighbor_alias,
            "neighbor incarnation",
            false,
        ),
    ] {
        let coordinates = login_identity(alias);
        let request_json = coordinates.canonical_json().expect("login coordinates");
        let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
        assert!(matches!(
            store
                .login_claim_receipt(command.into(), request_digest, request_json)
                .await
                .expect("claim login"),
            LoginClaim::Fresh
        ));
        store
            .finalize_login_receipt(
                command.into(),
                LoginReceiptResponse {
                    descriptor: descriptor(alias, identity, active),
                },
            )
            .await
            .expect("finalize login");
    }

    let remove_identity = RemoveIdentity {
        alias: removed_alias.as_str().to_owned(),
        expected_revision: Some(2),
    };
    let (request_json, request_digest) = command_json(&remove_identity).expect("remove identity");
    let recovery_json = serde_json::to_string(&RemoveRecovery {
        provider: "anthropic".into(),
        was_active: true,
    })
    .expect("remove recovery");
    assert!(matches!(
        store
            .account_remove_claim_receipt::<RemoveReceipt>(
                "remove-fenced-account".into(),
                request_digest,
                request_json,
                recovery_json,
                Some(2),
                removed_alias.as_str().to_owned(),
                "anthropic".into(),
                true,
            )
            .await
            .expect("claim remove"),
        ManagementClaim::Fresh
    ));
    assert_eq!(
        store
            .finalize_account_remove_receipt(
                "remove-fenced-account".into(),
                RemoveReceipt {
                    removed_alias: removed_alias.clone(),
                    replacement_active_alias: Some(neighbor_alias.clone()),
                },
            )
            .await
            .expect("finalize remove"),
        3
    );

    // Even a stale/tampered projection is rewritten from the committed head:
    // only the fenced alias is deleted and its neighbor is promoted.
    let mut stale_projection = memory_accounts();
    stale_projection
        .add(descriptor(&removed_alias, "stale projection", true))
        .expect("stale removed descriptor");
    stale_projection
        .add(descriptor(&neighbor_alias, "neighbor incarnation", false))
        .expect("neighbor descriptor");
    reconcile_remove_receipts(
        &store,
        &mut stale_projection,
        &VaultProvision::Available(Arc::new(MemoryVault::new()) as Arc<dyn Vault>),
    )
    .await
    .expect("apply committed tombstone");
    assert!(stale_projection.get(&removed_alias).is_none());
    assert!(
        stale_projection
            .get(&neighbor_alias)
            .is_some_and(|neighbor| neighbor.active)
    );

    let mut restarted = memory_accounts();
    let vault = VaultProvision::Available(Arc::new(MemoryVault::new()) as Arc<dyn Vault>);
    reconcile_login_receipts(&store, &mut restarted, &vault)
        .await
        .expect("rebuild after remove");
    assert!(
        restarted.get(&removed_alias).is_none(),
        "the durable tombstone must beat the historical add receipt"
    );
    assert!(restarted.get(&neighbor_alias).is_some());

    // A later OAuth add receives a later revision and is therefore a distinct
    // live incarnation, even across add families; the old API-key remove must
    // not become a permanent alias ban.
    let readd_identity = OAuthAddIdentity {
        provider: "fake-oauth".into(),
        display_alias: removed_alias.as_str().to_owned(),
        physical_alias: removed_alias.as_str().to_owned(),
        auth_method: "oauth".into(),
        recovery_target: None,
    };
    let request_json = readd_identity.canonical_json().expect("re-add coordinates");
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .account_add_claim_receipt("readd-removed".into(), request_digest, request_json)
            .await
            .expect("claim re-add"),
        AccountAddClaim::Fresh
    );
    assert_eq!(
        store
            .finalize_account_add_receipt(
                "readd-removed".into(),
                AccountAddReceiptResponse {
                    descriptor: CredentialDescriptor {
                        incarnation: 0,
                        credential_digest: None,
                        alias: removed_alias.clone(),
                        provider: "fake-oauth".into(),
                        base_url: None,
                        auth_method: AuthMethod::OAuth,
                        identity: "new OAuth incarnation".into(),
                        status: CredentialStatus::Ok,
                        active: true,
                        label: None,
                        account_identity: None,
                        created_at_ms: None,
                    },
                },
            )
            .await
            .expect("finalize re-add"),
        4
    );
    let mut restarted_after_readd = memory_accounts();
    reconcile_login_receipts(&store, &mut restarted_after_readd, &vault)
        .await
        .expect("rebuild after re-add");
    reconcile_oauth_add_receipts(&store, &mut restarted_after_readd, &vault)
        .await
        .expect("rebuild OAuth re-add");
    assert!(restarted_after_readd.get(&neighbor_alias).is_some());
    assert!(
        restarted_after_readd
            .get(&removed_alias)
            .is_some_and(|account| account.identity == "new OAuth incarnation")
    );

    // The request identity is the revision-fenced authority. A corrupt
    // response naming a neighbor must fail closed before projection mutation.
    let corrupt_identity = RemoveIdentity {
        alias: "fenced-alias-not-neighbor".into(),
        expected_revision: Some(4),
    };
    let (request_json, request_digest) =
        command_json(&corrupt_identity).expect("corrupt remove identity");
    let recovery_json = serde_json::to_string(&RemoveRecovery {
        provider: "anthropic".into(),
        was_active: false,
    })
    .expect("corrupt remove recovery");
    assert!(matches!(
        store
            .account_remove_claim_receipt::<RemoveReceipt>(
                "corrupt-remove-response".into(),
                request_digest,
                request_json,
                recovery_json,
                Some(4),
                corrupt_identity.alias.clone(),
                "anthropic".into(),
                false,
            )
            .await
            .expect("claim corrupt fixture"),
        ManagementClaim::Fresh
    ));
    store
        .finalize_account_remove_receipt(
            "corrupt-remove-response".into(),
            RemoveReceipt {
                removed_alias: neighbor_alias.clone(),
                replacement_active_alias: None,
            },
        )
        .await
        .expect("finalize corrupt fixture");
    let error = reconcile_remove_receipts(&store, &mut restarted_after_readd, &vault)
        .await
        .expect_err("mismatched remove alias must fail closed");
    assert_eq!(error.code, ErrorCode::StoreCorrupt);
    assert!(
        restarted_after_readd.get(&neighbor_alias).is_some(),
        "a corrupt remove response must never select its named neighbor"
    );

    store.close().await.expect("close");
}

#[tokio::test]
async fn refresh_cas_ignores_benign_status_and_selection_changes() {
    let revision_dir = test_store_dir();
    let revision_store = open_store(revision_dir.path()).await;
    let mut accounts = memory_accounts();
    let identity = oauth_identity_for("profile-cas", "oauth-cas");
    let alias = CredentialAlias::new(identity.physical_alias.clone());
    let original = oauth_bundle();
    let captured = oauth_descriptor(&identity, &alias, &original);
    accounts
        .add(captured.clone())
        .expect("add OAuth descriptor");
    let other_alias = CredentialAlias::new("other-oauth-account");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: other_alias.clone(),
            provider: captured.provider.clone(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "other@example.invalid".into(),
            status: CredentialStatus::Ok,
            active: false,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("add other descriptor");
    accounts
        .set_status(
            &alias,
            CredentialStatus::Limited {
                until_ms: 123_456,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
        )
        .expect("limit captured descriptor");
    accounts
        .select(&other_alias)
        .expect("change active selection");
    let prior_incarnation = accounts.get(&alias).expect("captured account").incarnation;
    let prior_catalog_key = ProviderModelCacheKey::for_account(
        &captured.provider,
        accounts.get(&alias).expect("captured account"),
    );
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, &original.encode().expect("encode original"))
        .expect("seed vault");
    let rotated = haider_accounts::OAuthTokenBundleV1::new(
        original.provider_id.clone(),
        original.issuer.clone(),
        original.audience.clone(),
        original.resource.clone(),
        "Bearer".into(),
        Zeroizing::new(b"ROTATED_CAS_ACCESS_58af".to_vec()),
        Some(Zeroizing::new(b"ROTATED_CAS_REFRESH_914b".to_vec())),
        u64::MAX - 2,
        Some(u64::MAX),
        original.granted_scopes.clone(),
        original.identity.clone(),
        2,
    )
    .expect("rotated bundle");
    apply_oauth_refresh(
        &mut accounts,
        vault.clone() as Arc<dyn Vault>,
        &snapshot,
        None,
        &revision_store,
        &captured,
        &OAuthRefreshFence {
            fence_epoch: 0,
            generation: 1,
            issuer: original.issuer.clone(),
            audience: original.audience.clone(),
            resource: original.resource.clone(),
            subject_hash: original.identity.subject_hash.clone(),
        },
        rotated.encode().expect("encode rotated"),
        &RefreshFenceRegistry::default(),
        &watch::channel(false).1,
    )
    .await
    .expect("benign fields do not fence rotation");
    let current = accounts.get(&alias).expect("descriptor remains");
    assert_eq!(
        current.incarnation, prior_incarnation,
        "token refresh keeps the account incarnation"
    );
    assert_eq!(
        ProviderModelCacheKey::for_account(&captured.provider, current),
        prior_catalog_key,
        "token refresh keeps the durable catalog key",
    );
    assert!(!current.active);
    assert!(matches!(
        &current.status,
        CredentialStatus::Limited {
            until_ms: 123_456,
            window: None,
            reset_unknown: false,
            additional_windows,
        } if additional_windows.is_empty()
    ));
    let stored = vault.resolve(&alias).expect("rotated vault");
    assert_eq!(
        haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
            .expect("decode rotated")
            .generation,
        2
    );
}

#[tokio::test]
async fn production_expiry_sink_rejects_a_late_failure_for_a_newer_generation() {
    let revision_dir = test_store_dir();
    let revision_store = open_store(revision_dir.path()).await;
    let mut accounts = memory_accounts();
    let identity = oauth_identity_for("profile-expiry-fence", "oauth-fence");
    let alias = CredentialAlias::new(identity.physical_alias.clone());
    let original = oauth_bundle();
    let captured = oauth_descriptor(&identity, &alias, &original);
    accounts
        .add(captured.clone())
        .expect("add captured descriptor");
    let vault = Arc::new(MemoryVault::new());
    let replacement = haider_accounts::OAuthTokenBundleV1::new(
        original.provider_id.clone(),
        original.issuer.clone(),
        original.audience.clone(),
        original.resource.clone(),
        "Bearer".into(),
        Zeroizing::new(b"NEWER_EXPIRY_FENCE_ACCESS_41c8".to_vec()),
        Some(Zeroizing::new(b"NEWER_EXPIRY_FENCE_REFRESH_911d".to_vec())),
        u64::MAX - 2,
        Some(u64::MAX),
        original.granted_scopes.clone(),
        original.identity.clone(),
        9,
    )
    .expect("replacement");
    vault
        .put(&alias, &replacement.encode().expect("encode replacement"))
        .expect("seed replacement");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let expired = expire_oauth_refresh(
        &mut accounts,
        vault.clone() as Arc<dyn Vault>,
        &snapshot,
        None,
        &revision_store,
        &captured,
        &OAuthRefreshFence {
            fence_epoch: 0,
            generation: 1,
            issuer: original.issuer.clone(),
            audience: original.audience.clone(),
            resource: original.resource.clone(),
            subject_hash: original.identity.subject_hash.clone(),
        },
        &RefreshFenceRegistry::default(),
    )
    .await
    .expect("expiry sink");
    assert!(!expired, "late failure must be a no-op");
    assert!(matches!(
        accounts.get(&alias).expect("replacement descriptor").status,
        CredentialStatus::Ok
    ));
    assert_eq!(
        haider_accounts::OAuthTokenBundleV1::decode(
            vault
                .resolve(&alias)
                .expect("replacement retained")
                .expose_secret()
        )
        .expect("decode replacement")
        .generation,
        9
    );
}

#[tokio::test]
async fn production_refresh_begin_durably_fences_restart_before_the_endpoint() {
    struct SharedDescriptorStore(Arc<StdMutex<Vec<CredentialDescriptor>>>);

    impl StoreLike for SharedDescriptorStore {
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| current.max(floor).checked_add(1),
                )
                .map(|previous| previous.max(floor) + 1)
                .map_err(|_| {
                    HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false)
                })
        }

        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            Ok(self
                .0
                .lock()
                .map(|descriptors| descriptors.clone())
                .unwrap_or_default())
        }

        fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            if let Ok(mut durable) = self.0.lock() {
                *durable = descriptors.to_vec();
            }
            Ok(())
        }
    }

    let durable = Arc::new(StdMutex::new(Vec::new()));
    let revision_dir = test_store_dir();
    let revision_store = open_store(revision_dir.path()).await;
    let store: Box<dyn StoreLike> = Box::new(SharedDescriptorStore(Arc::clone(&durable)));
    let mut accounts = AccountStore::new(store).expect("accounts");
    let identity = oauth_identity_for("profile-refresh-begin", "oauth-begin");
    let alias = CredentialAlias::new(identity.physical_alias.clone());
    let original = oauth_bundle();
    let descriptor = oauth_descriptor(&identity, &alias, &original);
    accounts.add(descriptor.clone()).expect("seed descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, &original.encode().expect("encode original"))
        .expect("seed vault");
    let begun = begin_oauth_refresh(
        &mut accounts,
        vault.clone() as Arc<dyn Vault>,
        &snapshot,
        None,
        &revision_store,
        &descriptor,
        &OAuthRefreshFence {
            fence_epoch: 0,
            generation: original.generation,
            issuer: original.issuer.clone(),
            audience: original.audience.clone(),
            resource: original.resource.clone(),
            subject_hash: original.identity.subject_hash.clone(),
        },
        &RefreshFenceRegistry::default(),
    )
    .await
    .expect("begin");
    assert!(begun);
    assert!(matches!(
        snapshot.lock().expect("snapshot")[0].status,
        CredentialStatus::Expired
    ));
    assert!(
        vault.resolve(&alias).is_ok(),
        "ordinary begin retains the original bundle for audit"
    );

    let restarted: Box<dyn StoreLike> = Box::new(SharedDescriptorStore(durable));
    let restarted = AccountStore::new(restarted).expect("restart descriptors");
    assert!(matches!(
        restarted.get(&alias).expect("descriptor").status,
        CredentialStatus::Expired
    ));
}

#[tokio::test]
async fn production_descriptor_failure_tombstones_the_dead_rotated_refresh_token() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailingDescriptorStore {
        durable: Arc<StdMutex<Vec<CredentialDescriptor>>>,
        fail: Arc<AtomicBool>,
    }

    impl StoreLike for FailingDescriptorStore {
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |current| current.max(floor).checked_add(1),
                )
                .map(|previous| previous.max(floor) + 1)
                .map_err(|_| {
                    HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false)
                })
        }

        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            Ok(self
                .durable
                .lock()
                .map(|descriptors| descriptors.clone())
                .unwrap_or_default())
        }

        fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "injected production descriptor persistence failure",
                    false,
                ));
            }
            if let Ok(mut durable) = self.durable.lock() {
                *durable = descriptors.to_vec();
            }
            Ok(())
        }
    }

    struct FailingRotationVault {
        inner: MemoryVault,
        fail_put: AtomicBool,
    }

    impl Vault for FailingRotationVault {
        fn put(
            &self,
            alias: &CredentialAlias,
            secret: &[u8],
        ) -> haider_accounts::AccountsResult<()> {
            if self.fail_put.load(Ordering::SeqCst) {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "injected rotated bundle persistence failure",
                    false,
                ));
            }
            self.inner.put(alias, secret)
        }

        fn resolve(
            &self,
            alias: &CredentialAlias,
        ) -> haider_accounts::AccountsResult<haider_accounts::SecretHandle> {
            self.inner.resolve(alias)
        }

        fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
            self.inner.delete(alias)
        }

        fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
            self.inner.list()
        }
    }

    let durable = Arc::new(StdMutex::new(Vec::new()));
    let revision_dir = test_store_dir();
    let revision_store = open_store(revision_dir.path()).await;
    let fail_descriptor = Arc::new(AtomicBool::new(false));
    let store: Box<dyn StoreLike> = Box::new(FailingDescriptorStore {
        durable: Arc::clone(&durable),
        fail: Arc::clone(&fail_descriptor),
    });
    let mut accounts = AccountStore::new(store).expect("accounts");
    let identity = oauth_identity_for("profile-durable-expiry", "oauth-refresh");
    let alias = CredentialAlias::new(identity.physical_alias.clone());
    let original = oauth_bundle();
    let descriptor = oauth_descriptor(&identity, &alias, &original);
    accounts.add(descriptor.clone()).expect("seed descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(FailingRotationVault {
        inner: MemoryVault::new(),
        fail_put: AtomicBool::new(false),
    });
    vault
        .put(&alias, &original.encode().expect("encode original"))
        .expect("seed vault");
    vault.fail_put.store(true, Ordering::SeqCst);
    fail_descriptor.store(true, Ordering::SeqCst);

    let rotated = haider_accounts::OAuthTokenBundleV1::new(
        original.provider_id.clone(),
        original.issuer.clone(),
        original.audience.clone(),
        original.resource.clone(),
        "Bearer".into(),
        Zeroizing::new(b"ROTATED_DURABILITY_ACCESS_d431".to_vec()),
        Some(Zeroizing::new(b"ROTATED_DURABILITY_REFRESH_9e2a".to_vec())),
        u64::MAX - 2,
        Some(u64::MAX),
        original.granted_scopes.clone(),
        original.identity.clone(),
        2,
    )
    .expect("rotated");
    assert!(matches!(
        apply_oauth_refresh(
            &mut accounts,
            vault.clone() as Arc<dyn Vault>,
            &snapshot,
            None,
            &revision_store,
            &descriptor,
            &OAuthRefreshFence {
                fence_epoch: 0,
                generation: 1,
                issuer: original.issuer.clone(),
                audience: original.audience.clone(),
                resource: original.resource.clone(),
                subject_hash: original.identity.subject_hash.clone(),
            },
            rotated.encode().expect("encode rotated"),
            &RefreshFenceRegistry::default(),
            &watch::channel(false).1,
        )
        .await,
        Err(RefreshApplyError::Persist)
    ));
    assert!(
        vault.resolve(&alias).is_err(),
        "descriptor persistence failure must durably delete the dead token"
    );
    assert!(matches!(
        snapshot.lock().expect("snapshot")[0].status,
        CredentialStatus::Expired
    ));
    assert!(matches!(
        durable.lock().expect("durable")[0].status,
        CredentialStatus::Ok
    ));

    // Restart sees the production descriptor save failure, but the durable
    // vault tombstone prevents any resolver from obtaining/retrying the dead
    // generation-1 refresh token.
    let restarted: Box<dyn StoreLike> = Box::new(FailingDescriptorStore {
        durable,
        fail: fail_descriptor,
    });
    let restarted = AccountStore::new(restarted).expect("restart descriptors");
    assert!(matches!(
        restarted.get(&alias).expect("descriptor").status,
        CredentialStatus::Ok
    ));
    assert!(vault.resolve(&alias).is_err());
}

/// Durable set-active/remove publication, deterministic successor selection,
/// committed replay, and the remove/re-add refresh epoch all run through the
/// production account actor.
///
/// MUTATION CHECK: remove `refresh_fences.invalidate(&alias)` from
/// `handle_remove_account`. Expected runtime failure: the late refresh below
/// returns `Ok(())` and replaces the re-added generation-one vault bundle
/// with `LATE_REMOVE_REFRESH_ACCESS_7cc1`.
#[tokio::test]
async fn durable_remove_fences_late_refresh_across_same_alias_readd() {
    let bundle = oauth_bundle();
    let primary_alias = CredentialAlias::new("oauth-primary");
    let removed_alias = CredentialAlias::new("oauth-removed");
    let descriptor = |alias: CredentialAlias, active: bool| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias,
        provider: "fake-oauth".into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: bundle.identity.display_identity.clone(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let mut accounts = memory_accounts();
    accounts
        .add(descriptor(primary_alias.clone(), true))
        .expect("primary descriptor");
    accounts
        .add(descriptor(removed_alias.clone(), false))
        .expect("secondary descriptor");

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let encoded = bundle.encode().expect("encode original bundle");
    vault
        .put(&primary_alias, &encoded)
        .expect("seed primary bundle");
    vault
        .put(&removed_alias, &encoded)
        .expect("seed removable bundle");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let management = ManagementSnapshot::new(0, accounts.list().to_vec(), Vec::new());
    let refresh_fences = RefreshFenceRegistry::default();
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "remove-refresh-fence".into(),
        default_model: "unused".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: refresh_fences.clone(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    commands
        .send(AccountCommand::SetActive(Box::new(SetActiveJob {
            command_id: "set-active-before-remove".into(),
            alias: removed_alias.as_str().into(),
            route: LoginRoute {
                request_id: RequestId::new("set-active-before-remove-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send set-active");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("set-active deadline")
        .expect("set-active response")
    {
        WireFrame::Response {
            body:
                ResponseBody::AccountSetActive {
                    descriptor,
                    prior_alias,
                    revision,
                },
            ..
        } => {
            assert_eq!(descriptor.alias, removed_alias);
            assert_eq!(prior_alias, Some(primary_alias.clone()));
            assert_eq!(revision, 1);
        }
        other => panic!("unexpected set-active response: {other:?}"),
    }

    commands
        .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
            command_id: "remove-active-oauth".into(),
            alias: removed_alias.as_str().into(),
            expected_revision: Some(1),
            route: LoginRoute {
                request_id: RequestId::new("remove-active-oauth-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send remove");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("remove deadline")
        .expect("remove response")
    {
        WireFrame::Response {
            body:
                ResponseBody::AccountRemove {
                    removed_alias: response_alias,
                    replacement_active_alias,
                    revision,
                },
            ..
        } => {
            assert_eq!(response_alias, removed_alias);
            assert_eq!(replacement_active_alias, Some(primary_alias.clone()));
            assert_eq!(revision, 2);
        }
        other => panic!("unexpected remove response: {other:?}"),
    }
    assert!(vault.resolve(&removed_alias).is_err());
    assert!(
        store
            .reserved_account_aliases()
            .await
            .expect("reservations")
            .is_empty()
    );
    let after_remove = management.read().expect("management snapshot");
    assert_eq!(after_remove.revision, 2);
    assert_eq!(after_remove.descriptors.len(), 1);
    assert_eq!(after_remove.descriptors[0].alias, primary_alias);
    assert!(after_remove.descriptors[0].active);
    drop(after_remove);

    commands
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "readd-removed-oauth".into(),
            provider: "fake-oauth".into(),
            display_alias: removed_alias.as_str().into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                "fake-oauth",
                removed_alias.as_str(),
                oauth_bundle(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("readd-removed-oauth-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send re-add");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("re-add deadline")
            .expect("re-add response"),
        WireFrame::Response {
            body: ResponseBody::AccountAdd { .. },
            ..
        }
    ));

    let late = haider_accounts::OAuthTokenBundleV1::new(
        bundle.provider_id.clone(),
        bundle.issuer.clone(),
        bundle.audience.clone(),
        bundle.resource.clone(),
        "Bearer".into(),
        Zeroizing::new(b"LATE_REMOVE_REFRESH_ACCESS_7cc1".to_vec()),
        Some(Zeroizing::new(b"LATE_REMOVE_REFRESH_REFRESH_91ea".to_vec())),
        u64::MAX - 2,
        Some(u64::MAX),
        bundle.granted_scopes.clone(),
        bundle.identity.clone(),
        2,
    )
    .expect("late bundle");
    let (completed, result) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::ApplyOAuthRefresh {
            descriptor: descriptor(removed_alias.clone(), true),
            expected: OAuthRefreshFence {
                fence_epoch: 0,
                generation: bundle.generation,
                issuer: bundle.issuer.clone(),
                audience: bundle.audience.clone(),
                resource: bundle.resource.clone(),
                subject_hash: bundle.identity.subject_hash.clone(),
            },
            encoded_bundle: late.encode().expect("encode late bundle"),
            completed,
        })
        .await
        .expect("send late refresh");
    assert!(matches!(
        result.await.expect("late refresh completion"),
        Err(RefreshApplyError::Stale)
    ));
    let retained = haider_accounts::OAuthTokenBundleV1::decode(
        vault
            .resolve(&removed_alias)
            .expect("re-added bundle retained")
            .expose_secret(),
    )
    .expect("decode retained bundle");
    assert_eq!(retained.generation, 1);

    commands
        .send(AccountCommand::SetActive(Box::new(SetActiveJob {
            command_id: "set-active-before-remove".into(),
            alias: removed_alias.as_str().into(),
            route: LoginRoute {
                request_id: RequestId::new("set-active-replay-request"),
                sink,
            },
        })))
        .await
        .expect("send set-active replay");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("replay deadline")
        .expect("replay response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountSetActive { revision, .. },
            ..
        } => assert_eq!(revision, 1),
        other => panic!("unexpected replay response: {other:?}"),
    }

    actor.shutdown().await;
}

/// An omitted API alias is command-derived before secret validation and is
/// retained in the durable semantic identity for replay.
///
/// MUTATION CHECK: hash `provider.as_bytes()` instead of
/// `command_id.as_bytes()` in `canonical_api_alias`. Expected runtime
/// failure: the response alias differs from the independently command-derived
/// alias asserted below.
#[tokio::test]
async fn omitted_api_alias_is_stable_command_derived_and_secret_free() {
    struct SuccessValidator;

    #[async_trait::async_trait]
    impl CredentialValidator for SuccessValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == "anthropic"
        }

        async fn validate(
            &self,
            _provider: &str,
            _model: &str,
            _secret: &[u8],
            _endpoint: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            Ok(ValidatedIdentity {
                identity: "validated-person@example.invalid".into(),
            })
        }
    }

    let command_id = "omitted-alias-command";
    let mut expected_hasher = blake3::Hasher::new();
    expected_hasher.update(b"haider-account-api-alias-v1\n");
    expected_hasher.update(command_id.as_bytes());
    let expected_digest = expected_hasher.finalize().to_hex();
    let expected_alias = format!("anthropic-api-{}", &expected_digest.as_str()[..12]);
    assert_eq!(canonical_api_alias("anthropic", command_id), expected_alias);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(SuccessValidator),
        snapshot,
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "omitted-alias".into(),
        default_model: "claude-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    commands
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: command_id.into(),
            provider: "anthropic".into(),
            display_alias: None,
            validation_model: Some("claude-test".into()),
            replace_existing: false,
            secret: Some(Zeroizing::new(
                b"OMITTED_ALIAS_SECRET_SENTINEL_86b2".to_vec(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("omitted-alias-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send login");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("login deadline")
        .expect("login response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { descriptor },
            ..
        } => {
            assert_eq!(descriptor.alias.as_str(), expected_alias);
            assert_eq!(descriptor.identity, "validated-person@example.invalid");
        }
        other => panic!("unexpected login response: {other:?}"),
    }
    assert!(
        vault
            .resolve(&CredentialAlias::new(expected_alias.clone()))
            .is_ok()
    );
    let receipts = store.login_receipts().await.expect("login receipts");
    let identity: LoginIdentity =
        serde_json::from_str(&receipts[0].request_json).expect("login identity");
    assert_eq!(
        identity.display_alias.as_deref(),
        Some(expected_alias.as_str())
    );
    assert_eq!(identity.physical_alias, expected_alias);
    assert!(!receipts[0].request_json.contains("SENTINEL"));
    assert!(!receipts[0].request_json.contains("validated-person"));

    commands
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: command_id.into(),
            provider: "anthropic".into(),
            display_alias: None,
            validation_model: Some("claude-test".into()),
            replace_existing: false,
            secret: None,
            route: LoginRoute {
                request_id: RequestId::new("omitted-alias-replay"),
                sink,
            },
        })))
        .await
        .expect("send replay");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("replay deadline")
            .expect("replay response"),
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { .. },
            ..
        }
    ));
    actor.shutdown().await;
}

/// Q1 update law: a staged API key may re-authenticate the stable existing
/// alias in place, including after one retryable validation failure. The
/// actor-owned secret survives the stage-less retry; the descriptor remains
/// singular/active, its operator label survives replacement, and the vault
/// contains only the new bytes.
///
/// MUTATION CHECK: always call `AccountStore::add` after validation. The
/// login returns a duplicate-alias error and the assertions below fail.
#[tokio::test]
async fn api_login_rekeys_an_existing_alias_in_place() {
    #[derive(Default)]
    struct RekeyValidator {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CredentialValidator for RekeyValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == "anthropic"
        }

        async fn validate(
            &self,
            _provider: &str,
            _model: &str,
            secret: &[u8],
            _endpoint: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            assert_eq!(secret, b"REPLACEMENT_API_KEY_SENTINEL_9d31");
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(ValidationError {
                    kind: ValidationFailureKind::Unavailable,
                    message: "scripted retryable probe failure".into(),
                });
            }
            Ok(ValidatedIdentity {
                identity: "replacement identity".into(),
            })
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let alias = CredentialAlias::new("stable-api-alias");
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: "anthropic".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "prior identity".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: Some("operator label".into()),
            account_identity: None,
            created_at_ms: None,
        })
        .expect("seed API descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault.put(&alias, b"prior-key").expect("seed prior key");
    let mut actor = start_account_actor(AccountActorConfig {
        store,
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(RekeyValidator::default()),
        snapshot: Arc::clone(&snapshot),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "api-rekey".into(),
        default_model: "claude-test".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: "api-rekey-command".into(),
            provider: "anthropic".into(),
            display_alias: Some(alias.as_str().into()),
            validation_model: Some("claude-test".into()),
            replace_existing: true,
            secret: Some(Zeroizing::new(
                b"REPLACEMENT_API_KEY_SENTINEL_9d31".to_vec(),
            )),
            route: LoginRoute {
                request_id: RequestId::new("api-rekey-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send API re-key");

    let (code, retryable) = expect_error(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("first API re-key deadline")
            .expect("first API re-key response"),
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(retryable);

    actor
        .commands()
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: "api-rekey-command".into(),
            provider: "anthropic".into(),
            display_alias: Some(alias.as_str().into()),
            validation_model: Some("claude-test".into()),
            replace_existing: true,
            secret: None,
            route: LoginRoute {
                request_id: RequestId::new("api-rekey-retry"),
                sink,
            },
        })))
        .await
        .expect("retry API re-key without another stage");

    let descriptor = match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("API re-key deadline")
        .expect("API re-key response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { descriptor },
            ..
        } => descriptor,
        other => panic!("unexpected API re-key response: {other:?}"),
    };
    assert_eq!(descriptor.alias, alias);
    assert_eq!(descriptor.identity, "replacement identity");
    assert_eq!(descriptor.label.as_deref(), Some("operator label"));
    assert_eq!(
        descriptor
            .account_identity
            .as_ref()
            .and_then(|identity| identity.display_name.as_deref()),
        Some("anthropic API key …9d31")
    );
    assert!(descriptor.created_at_ms.is_some());
    assert!(descriptor.active);
    {
        let published = snapshot.lock().expect("account snapshot");
        assert_eq!(published.len(), 1);
        assert_eq!(published[0], descriptor);
    }
    assert_eq!(
        vault
            .resolve(&alias)
            .expect("replacement key")
            .expose_secret(),
        b"REPLACEMENT_API_KEY_SENTINEL_9d31"
    );

    actor.shutdown().await;
}

/// Provider configuration and default-model mutation share the account actor,
/// coherent snapshot, receipt replay, and revision CAS.
///
/// MUTATION CHECK: move `validate_default_model` above
/// `management_receipt_preflight` in `handle_set_default_model`. Expected
/// runtime failure: replaying `set-custom-default-b` after model B is removed
/// returns `invalid_argument` instead of its committed revision-two receipt.
#[tokio::test]
async fn provider_mutations_replay_before_validation_and_publish_one_snapshot() {
    struct CanonicalEndpointValidator {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ProviderEndpointValidator for CanonicalEndpointValidator {
        async fn validate(&self, origin: &str) -> Result<String, HaiderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(origin.trim_end_matches('/').to_owned())
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let endpoint_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let model_source = Arc::new(CachedProviderModelSource::default());
    let providers = ProviderRegistry::new(
        Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
        Vec::new(),
        model_source.clone(),
    )
    .expect("synthetic provider registry");
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot,
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "provider-mutations".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(CanonicalEndpointValidator {
            calls: Arc::clone(&endpoint_calls),
        }),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    let configure = |command_id: &str,
                     request_id: &str,
                     input: ProviderConfigureInput,
                     expected_revision: u64| {
        AccountCommand::ConfigureProvider(Box::new(ProviderConfigureJob {
            command_id: command_id.into(),
            input,
            probe_secret: None,
            expected_revision,
            route: LoginRoute {
                request_id: RequestId::new(request_id),
                sink: Arc::clone(&sink),
            },
        }))
    };
    commands
        .send(configure(
            "configure-custom",
            "configure-custom-request",
            ProviderConfigureInput {
                provider: "custom".into(),
                api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
                origin: Some("https://models.example.invalid/".into()),
                auth_requirement: Some(ProviderAuthRequirementWire::None),
                enabled: true,
                trust: Some(haider_rpc::ProviderTrustWire::Full),
                models: vec!["model-a".into(), "model-b".into()],
                default_model: Some("model-a".into()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
            },
            0,
        ))
        .await
        .expect("send configure");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("configure deadline")
        .expect("configure response")
    {
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { provider, revision },
            ..
        } => {
            assert_eq!(provider.provider, "custom");
            assert_eq!(
                provider.endpoint.as_deref(),
                Some("https://models.example.invalid")
            );
            assert_eq!(provider.default_model.as_deref(), Some("model-a"));
            assert_eq!(revision, 1);
        }
        other => panic!("unexpected configure response: {other:?}"),
    }
    assert_eq!(endpoint_calls.load(Ordering::SeqCst), 1);

    let fetched_models = |slugs: &[&str]| ProviderInventory::Fetched {
        owner: None,

        models: slugs
            .iter()
            .map(|slug| DiscoveredModel {
                slug: (*slug).into(),
                display_name: (*slug).into(),
                context_window: None,
                max_output_tokens: None,
                description: None,
                default_effort: None,
                supported_efforts: Vec::new(),
                visible: true,
                priority: None,
                use_responses_lite: None,
                extensions: None,
            })
            .collect(),
        fetched_at_ms: u64::MAX,
    };
    model_source.replace("custom".into(), fetched_models(&["model-a", "model-b"]));
    let set_default = |command_id: &str, request_id: &str, model: &str, expected_revision| {
        AccountCommand::SetDefaultModel(Box::new(SetDefaultModelJob {
            command_id: command_id.into(),
            provider: "custom".into(),
            model: model.into(),
            expected_revision,
            route: LoginRoute {
                request_id: RequestId::new(request_id),
                sink: Arc::clone(&sink),
            },
        }))
    };
    commands
        .send(set_default(
            "set-custom-default-b",
            "set-custom-default-b-request",
            "model-b",
            1,
        ))
        .await
        .expect("send default");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("default deadline")
            .expect("default response"),
        WireFrame::Response {
            body: ResponseBody::AccountSetDefaultModel { revision: 2, .. },
            ..
        }
    ));

    model_source.replace("custom".into(), fetched_models(&["model-a"]));
    commands
        .send(configure(
            "configure-custom-models",
            "configure-custom-models-request",
            ProviderConfigureInput {
                provider: "custom".into(),
                api_family: None,
                origin: None,
                auth_requirement: None,
                enabled: true,
                trust: Some(haider_rpc::ProviderTrustWire::Full),
                models: vec!["model-a".into()],
                default_model: Some("model-a".into()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
            },
            2,
        ))
        .await
        .expect("send model update");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("model update deadline")
            .expect("model update response"),
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { revision: 3, .. },
            ..
        }
    ));
    assert_eq!(endpoint_calls.load(Ordering::SeqCst), 1);

    commands
        .send(set_default(
            "set-custom-default-b",
            "set-custom-default-b-replay",
            "model-b",
            1,
        ))
        .await
        .expect("send committed replay");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("replay deadline")
        .expect("replay response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountSetDefaultModel { provider, revision },
            ..
        } => {
            assert_eq!(revision, 2);
            assert_eq!(provider.default_model.as_deref(), Some("model-b"));
        }
        other => panic!("unexpected default replay: {other:?}"),
    }

    commands
        .send(set_default(
            "stale-custom-default",
            "stale-custom-default-request",
            "model-b",
            1,
        ))
        .await
        .expect("send stale mutation");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("stale deadline")
        .expect("stale response")
    {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    retryable,
                    data:
                        Some(ErrorData::RevisionConflict {
                            expected_revision,
                            current_revision,
                        }),
                    ..
                },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_REVISION_CONFLICT);
            assert!(retryable);
            assert_eq!(expected_revision, 1);
            assert_eq!(current_revision, 3);
        }
        other => panic!("unexpected stale response: {other:?}"),
    }

    let view = management.read().expect("management snapshot");
    assert_eq!(view.revision, 3);
    let custom = view
        .providers
        .iter()
        .find(|provider| provider.provider == "custom")
        .expect("custom provider");
    assert_eq!(
        custom.models,
        vec!["model-a".to_owned()],
        "management publishes the complete current synthetic catalog"
    );
    assert_eq!(custom.default_model.as_deref(), Some("model-a"));
    drop(view);
    // The committed model-b receipt above must still replay even though
    // this fresh command proves B was removed from the actual inventory.
    commands
        .send(set_default(
            "removed-custom-default",
            "removed-custom-default-request",
            "model-b",
            3,
        ))
        .await
        .expect("send removed-model selection");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("removed-model deadline")
            .expect("removed-model response"),
        WireFrame::Response {
            body: ResponseBody::Error { code, .. },
            ..
        } if code == ERROR_CODE_INVALID_ARGUMENT
    ));
    assert_eq!(management.read().expect("stable management").revision, 3);
    actor.shutdown().await;
}

/// MUTATION CHECK: finalize trust before journaling, omit the recovery
/// coordinates, or render only prose. Expected failure: the response/replay
/// revision or exact raw `provider.trust_changed` payload below diverges.
#[tokio::test]
async fn provider_trust_toggle_is_receipted_persisted_and_journaled_raw() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let session_id = haider_protocol::ids::SessionId::new("trust-session");
    store
        .create_session(haider_core::SessionCreateCommand {
            resolved_model: None,
            command_id: "trust-session-create".into(),
            request_digest: "trust-session-digest".into(),
            request_json: r#"{"fixture":"provider-trust"}"#.into(),
            session_id: session_id.clone(),
            cwd: dir.path().to_string_lossy().into_owned(),
            provider: OPENAI_PROVIDER_NAME.into(),
            model_catalog_key: None,
            model: "gpt-test".into(),
            max_tokens: 4_096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: "test-system-v1".into(),
            event_id: haider_protocol::ids::EventId::new("trust-session-created"),
            device_id: haider_protocol::ids::DeviceId::new("trust-test"),
        })
        .await
        .expect("create trust session");

    let providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "provider-trust".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::SetProviderTrust(Box::new(
            ProviderSetTrustJob {
                command_id: "provider-trust-command".into(),
                provider: OPENAI_PROVIDER_NAME.into(),
                trust: ProviderTrustWire::Lockdown,
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("provider-trust-request"),
                    sink,
                },
            },
        )))
        .await
        .expect("send trust toggle");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("trust response deadline")
            .expect("trust response"),
        WireFrame::Response {
            body: ResponseBody::ProviderSetTrust {
                provider: ProviderSummaryWire {
                    trust: ProviderTrustWire::Lockdown,
                    ..
                },
                revision: 1,
            },
            ..
        }
    ));
    assert_eq!(management.read().expect("management").revision, 1);

    let events = haider_core::StoreHandle::read(&store, &session_id, 0, 64)
        .await
        .expect("read trust journal");
    let trust = events
        .iter()
        .find(|event| event.payload["type"] == "provider.trust_changed")
        .expect("raw trust event");
    assert_eq!(trust.payload["provider"], OPENAI_PROVIDER_NAME);
    assert_eq!(trust.payload["previous"], "full");
    assert_eq!(trust.payload["trust"], "lockdown");
    assert_eq!(trust.payload["revision"], 1);

    actor.shutdown().await;
    store.close().await.expect("close store");
}

#[derive(Clone)]
pub(super) struct EndpointEditProviderStore {
    profiles: Arc<StdMutex<Vec<ProviderProfileV1>>>,
}

impl EndpointEditProviderStore {
    pub(super) fn new(profiles: Vec<ProviderProfileV1>) -> Self {
        Self {
            profiles: Arc::new(StdMutex::new(profiles)),
        }
    }

    pub(super) fn snapshot(&self) -> Vec<ProviderProfileV1> {
        self.profiles
            .lock()
            .map(|profiles| profiles.clone())
            .unwrap_or_default()
    }
}

impl ProviderRegistryStoreLike for EndpointEditProviderStore {
    fn load(&self) -> Result<Vec<ProviderProfileV1>, HaiderError> {
        Ok(self.snapshot())
    }

    fn save(&self, profiles: &[ProviderProfileV1]) -> Result<(), HaiderError> {
        let mut stored = self.profiles.lock().map_err(|_| {
            HaiderError::new(
                ErrorCode::Internal,
                "endpoint-edit provider store lock is unavailable",
                true,
            )
        })?;
        *stored = profiles.to_vec();
        Ok(())
    }
}

struct EndpointEditCanonicalValidator {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl ProviderEndpointValidator for EndpointEditCanonicalValidator {
    async fn validate(&self, origin: &str) -> Result<String, HaiderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(origin.trim_end_matches('/').to_owned())
    }
}

pub(super) fn endpoint_edit_profile(provider: &str, origin: &str) -> ProviderProfileV1 {
    ProviderProfileV1 {
        provider_id: provider.to_owned(),
        display_name: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        base_url: Some(origin.to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        enabled: true,
        auth_requirement: ProviderAuthRequirementWire::ApiKey,
        configured_models: vec!["model-a".to_owned()],
        default_model: Some("model-a".to_owned()),
        promotion_model: None,
        catalog_selection_key: None,
        provenance: ProviderProvenance::Custom,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

fn endpoint_edit_registry(
    provider_store: EndpointEditProviderStore,
    provider_names: &[&str],
) -> ProviderRegistry<Box<dyn ProviderRegistryStoreLike>> {
    let model_source = Arc::new(CachedProviderModelSource::default());
    for provider in provider_names {
        model_source.replace(
            (*provider).to_owned(),
            ProviderInventory::Configured {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "model-a".to_owned(),
                    display_name: "Model A".to_owned(),
                    context_window: None,
                    max_output_tokens: None,
                    description: Some("endpoint-edit fixture".to_owned()),
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
            },
        );
    }
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(provider_store);
    ProviderRegistry::new(provider_store, Vec::new(), model_source)
        .expect("endpoint-edit provider registry")
}

pub(super) fn endpoint_repoint_input(provider: &str, origin: &str) -> ProviderConfigureInput {
    ProviderConfigureInput {
        provider: provider.to_owned(),
        api_family: None,
        origin: Some(origin.to_owned()),
        auth_requirement: None,
        enabled: true,
        models: vec!["model-a".to_owned()],
        default_model: Some("model-a".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    }
}

fn endpoint_create_input(provider: &str, origin: &str) -> ProviderConfigureInput {
    ProviderConfigureInput {
        provider: provider.to_owned(),
        api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
        origin: Some(origin.to_owned()),
        auth_requirement: Some(ProviderAuthRequirementWire::ApiKey),
        enabled: true,
        models: vec!["model-a".to_owned()],
        default_model: Some("model-a".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    }
}

fn endpoint_configure_command(
    sink: &Arc<dyn FrameSink>,
    command_id: &str,
    input: ProviderConfigureInput,
    expected_revision: u64,
) -> AccountCommand {
    AccountCommand::ConfigureProvider(Box::new(ProviderConfigureJob {
        command_id: command_id.to_owned(),
        input,
        probe_secret: None,
        expected_revision,
        route: LoginRoute {
            request_id: RequestId::new(format!("{command_id}-request")),
            sink: Arc::clone(sink),
        },
    }))
}

/// MUTATION-CHECK: remove the custom-origin assignment from
/// `ProviderRegistry::configured_profiles_with_inventory`. Expected RUNTIME
/// failure: the response and durable provider-store snapshot retain the old
/// origin even though the configure revision advances.
#[tokio::test]
async fn custom_provider_origin_repoint_updates_stored_origin_and_revision() {
    let old_origin = "https://old-models.example.invalid/v1";
    let new_origin = "https://new-models.example.invalid/v1";
    let provider_store =
        EndpointEditProviderStore::new(vec![endpoint_edit_profile("custom", old_origin)]);
    let providers = endpoint_edit_registry(provider_store.clone(), &["custom"]);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let alias = CredentialAlias::new("custom-endpoint-key");
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: "custom".to_owned(),
            base_url: Some(old_origin.to_owned()),
            auth_method: AuthMethod::ApiKey,
            identity: "custom endpoint key".to_owned(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("custom descriptor");
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, b"CUSTOM_ENDPOINT_KEY_SENTINEL_91bd")
        .expect("seed custom key");
    let validation_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let management = ManagementSnapshot::new(0, accounts.list().to_vec(), Vec::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone(),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "endpoint-repoint".to_owned(),
        default_model: "unused".to_owned(),
        providers,
        provider_endpoint_validator: Arc::new(EndpointEditCanonicalValidator {
            calls: Arc::clone(&validation_calls),
        }),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-repoint",
            endpoint_repoint_input("custom", &format!("{new_origin}/")),
            0,
        ))
        .await
        .expect("send origin repoint");

    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("repoint deadline")
        .expect("repoint response")
    {
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { provider, revision },
            ..
        } => {
            assert_eq!(provider.provider, "custom", "the name remains the identity");
            assert_eq!(provider.endpoint.as_deref(), Some(new_origin));
            assert_eq!(revision, 1);
        }
        other => panic!("unexpected repoint response: {other:?}"),
    }
    assert_eq!(validation_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    let stored = provider_store.snapshot();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].provider_id, "custom");
    assert_eq!(stored[0].display_name, "custom");
    assert_eq!(stored[0].base_url.as_deref(), Some(new_origin));
    assert_eq!(stored[0].configured_models, vec!["model-a".to_owned()]);
    assert_eq!(stored[0].default_model.as_deref(), Some("model-a"));
    assert_eq!(
        vault
            .resolve(&alias)
            .expect("preserved custom key")
            .expose_secret(),
        b"CUSTOM_ENDPOINT_KEY_SENTINEL_91bd"
    );
    let view = management.read().expect("management snapshot");
    assert_eq!(view.revision, 1);
    assert_eq!(
        view.descriptors.len(),
        1,
        "the credential descriptor is preserved"
    );
    assert_eq!(view.descriptors[0].provider, "custom");
    assert_eq!(view.descriptors[0].base_url.as_deref(), Some(old_origin));
    drop(view);

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// MUTATION-CHECK (origin CAS): ignore `expected_revision` in both the fresh
/// configure preflight and receipt claim. Expected RUNTIME failure: the stale
/// origin-only repoint below succeeds at revision 2 instead of returning the
/// typed `revision_conflict`, and the stored endpoint changes.
#[tokio::test]
async fn stale_expected_revision_refuses_origin_only_repoint() {
    let original_origin = "https://original-models.example.invalid/v1";
    let current_origin = "https://current-models.example.invalid/v1";
    let stale_origin = "https://stale-models.example.invalid/v1";
    let provider_store =
        EndpointEditProviderStore::new(vec![endpoint_edit_profile("custom", original_origin)]);
    let providers = endpoint_edit_registry(provider_store.clone(), &["custom"]);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let validation_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "endpoint-repoint-stale".to_owned(),
        default_model: "unused".to_owned(),
        providers,
        provider_endpoint_validator: Arc::new(EndpointEditCanonicalValidator {
            calls: Arc::clone(&validation_calls),
        }),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-current",
            endpoint_repoint_input("custom", current_origin),
            0,
        ))
        .await
        .expect("send current repoint");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("current repoint deadline")
            .expect("current repoint response"),
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { revision: 1, .. },
            ..
        }
    ));

    // Every semantic field except origin is unchanged. The revision is the
    // stale snapshot observed before the successful repoint above.
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-stale",
            endpoint_repoint_input("custom", stale_origin),
            0,
        ))
        .await
        .expect("send stale repoint");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("stale repoint deadline")
        .expect("stale repoint response")
    {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    retryable,
                    data:
                        Some(ErrorData::RevisionConflict {
                            expected_revision,
                            current_revision,
                        }),
                    ..
                },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_REVISION_CONFLICT);
            assert!(retryable);
            assert_eq!(expected_revision, 0);
            assert_eq!(current_revision, 1);
        }
        other => panic!("unexpected stale repoint response: {other:?}"),
    }
    assert_eq!(
        validation_calls.load(Ordering::SeqCst),
        1,
        "the stale command is refused before endpoint validation"
    );
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    assert_eq!(
        provider_store.snapshot()[0].base_url.as_deref(),
        Some(current_origin),
        "a stale origin is never merged"
    );

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// MUTATION-CHECK: remove the changed-custom-origin arm or its local origin-
/// claim preflight from `handle_provider_configure`. Expected RUNTIME failure:
/// the link-local repoint bypasses `ProductionProviderEndpointValidator`, or
/// the already-claimed HTTPS origin reaches the live `.invalid` probe and
/// surfaces `provider_error` instead of the typed local `invalid_argument`.
#[tokio::test]
async fn custom_provider_origin_repoint_rejects_invalid_origin() {
    let old_origin = "https://old-models.example.invalid/v1";
    let duplicate_origin = "https://claimed-models.example.invalid/v1";
    let provider_store = EndpointEditProviderStore::new(vec![
        endpoint_edit_profile("custom", old_origin),
        endpoint_edit_profile("claimed", duplicate_origin),
    ]);
    let providers = endpoint_edit_registry(provider_store.clone(), &["custom", "claimed"]);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "endpoint-repoint-invalid".to_owned(),
        default_model: "unused".to_owned(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-invalid",
            endpoint_repoint_input("custom", "http://169.254.169.254/v1"),
            0,
        ))
        .await
        .expect("send invalid repoint");

    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("invalid repoint deadline")
        .expect("invalid repoint response")
    {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    retryable,
                    message,
                    ..
                },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_INVALID_ARGUMENT);
            assert!(!retryable);
            assert!(message.contains("must not target"));
        }
        other => panic!("unexpected invalid repoint response: {other:?}"),
    }

    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-duplicate",
            endpoint_repoint_input("custom", duplicate_origin),
            0,
        ))
        .await
        .expect("send duplicate repoint");
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("duplicate repoint deadline")
        .expect("duplicate repoint response")
    {
        WireFrame::Response {
            body: ResponseBody::Error { code, message, .. },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_INVALID_ARGUMENT);
            assert!(message.contains("already registered"));
        }
        other => panic!("unexpected duplicate repoint response: {other:?}"),
    }
    assert_eq!(store.management_revision().await.expect("revision"), 0);
    let stored = provider_store.snapshot();
    let custom = stored
        .iter()
        .find(|profile| profile.provider_id == "custom")
        .expect("stored custom provider");
    assert_eq!(custom.base_url.as_deref(), Some(old_origin));

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// MUTATION-CHECK: make `finalize_management_command_receipt` always advance
/// the management revision. Expected RUNTIME failure: the same-origin command
/// returns revision one instead of zero, and its replay cannot return the
/// original no-op revision after the later disable mutation.
#[tokio::test]
async fn custom_provider_origin_repoint_same_origin_is_revision_noop() {
    let origin = "https://models.example.invalid/v1";
    let provider_store =
        EndpointEditProviderStore::new(vec![endpoint_edit_profile("custom", origin)]);
    let providers = endpoint_edit_registry(provider_store.clone(), &["custom"]);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let validation_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "endpoint-repoint-noop".to_owned(),
        default_model: "unused".to_owned(),
        providers,
        provider_endpoint_validator: Arc::new(EndpointEditCanonicalValidator {
            calls: Arc::clone(&validation_calls),
        }),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-noop",
            endpoint_repoint_input("custom", origin),
            0,
        ))
        .await
        .expect("send same-origin repoint");

    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("same-origin deadline")
        .expect("same-origin response")
    {
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { provider, revision },
            ..
        } => {
            assert_eq!(provider.provider, "custom");
            assert_eq!(provider.endpoint.as_deref(), Some(origin));
            assert_eq!(revision, 0);
        }
        other => panic!("unexpected same-origin response: {other:?}"),
    }
    assert_eq!(validation_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.management_revision().await.expect("revision"), 0);
    let no_op_receipts = store
        .management_receipts(PROVIDER_CONFIGURE_METHOD.to_owned())
        .await
        .expect("no-op receipt");
    assert_eq!(no_op_receipts.len(), 1);
    assert_eq!(no_op_receipts[0].state, "committed");
    assert_eq!(no_op_receipts[0].final_revision, Some(0));
    assert_eq!(management.read().expect("management snapshot").revision, 0);
    assert_eq!(
        provider_store.snapshot(),
        vec![endpoint_edit_profile("custom", origin)]
    );

    let mut disable = endpoint_repoint_input("custom", origin);
    disable.origin = None;
    disable.enabled = false;
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-disable",
            disable,
            0,
        ))
        .await
        .expect("send later provider mutation");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("later mutation deadline")
            .expect("later mutation response"),
        WireFrame::Response {
            body:
                ResponseBody::ProviderConfigure {
                    provider,
                    revision: 1,
                },
            ..
        } if !provider.enabled
    ));

    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-noop",
            endpoint_repoint_input("custom", origin),
            0,
        ))
        .await
        .expect("replay same-origin repoint");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("same-origin replay deadline")
            .expect("same-origin replay response"),
        WireFrame::Response {
            body:
                ResponseBody::ProviderConfigure {
                    provider,
                    revision: 0,
                },
            ..
        } if provider.enabled
    ));
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    assert_eq!(management.read().expect("management snapshot").revision, 1);
    assert!(!provider_store.snapshot()[0].enabled);

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// MUTATION-CHECK: change the missing-name branch in
/// `handle_provider_configure` to skip endpoint validation as though it were
/// a repoint. Expected RUNTIME failure: the brand-new provider either stores
/// the trailing-slash spelling or the validator call count remains zero,
/// breaking the existing create contract.
#[tokio::test]
async fn custom_provider_origin_create_semantics_remain_unchanged() {
    let provider = "brand-new";
    let canonical_origin = "https://brand-new.example.invalid/v1";
    let provider_store = EndpointEditProviderStore::new(Vec::new());
    let providers = endpoint_edit_registry(provider_store.clone(), &[provider]);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let validation_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "endpoint-create-regression".to_owned(),
        default_model: "unused".to_owned(),
        providers,
        provider_endpoint_validator: Arc::new(EndpointEditCanonicalValidator {
            calls: Arc::clone(&validation_calls),
        }),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    commands
        .send(endpoint_configure_command(
            &sink,
            "custom-origin-create",
            endpoint_create_input(provider, &format!("{canonical_origin}/")),
            0,
        ))
        .await
        .expect("send provider create");

    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("create deadline")
        .expect("create response")
    {
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { provider, revision },
            ..
        } => {
            assert_eq!(provider.provider, "brand-new");
            assert_eq!(provider.endpoint.as_deref(), Some(canonical_origin));
            assert_eq!(provider.default_model.as_deref(), Some("model-a"));
            assert!(provider.enabled);
            assert_eq!(revision, 1);
        }
        other => panic!("unexpected create response: {other:?}"),
    }
    assert_eq!(validation_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    let stored = provider_store.snapshot();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].provider_id, provider);
    assert_eq!(
        stored[0].api_family,
        ProviderApiFamilyWire::OpenAiChatCompletions
    );
    assert_eq!(stored[0].base_url.as_deref(), Some(canonical_origin));
    assert_eq!(
        stored[0].auth_requirement,
        ProviderAuthRequirementWire::ApiKey
    );
    assert_eq!(stored[0].configured_models, vec!["model-a".to_owned()]);
    assert_eq!(stored[0].default_model.as_deref(), Some("model-a"));

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// Startup reconciliation keeps a failed vault deletion pending and reserved,
/// then completes it idempotently on the next reconciliation attempt.
///
/// MUTATION CHECK: remove the `continue` from the failed-delete branch in
/// `reconcile_remove_receipts`, allowing receipt finalization after a failed
/// vault delete. Expected runtime failure: the first-phase reservation and
/// pending-receipt assertions below observe an empty/committed state while
/// the orphan secret is still present.
#[tokio::test]
async fn pending_remove_reconciliation_retries_orphan_deletion_before_release() {
    struct DeleteGateVault {
        inner: MemoryVault,
        fail_delete: AtomicBool,
    }

    impl Vault for DeleteGateVault {
        fn put(
            &self,
            alias: &CredentialAlias,
            secret: &[u8],
        ) -> haider_accounts::AccountsResult<()> {
            self.inner.put(alias, secret)
        }

        fn resolve(
            &self,
            alias: &CredentialAlias,
        ) -> haider_accounts::AccountsResult<haider_accounts::SecretHandle> {
            self.inner.resolve(alias)
        }

        fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err(HaiderError::new(
                    ErrorCode::Internal,
                    "injected vault deletion failure",
                    true,
                ));
            }
            self.inner.delete(alias)
        }

        fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
            self.inner.list()
        }
    }

    let alias = CredentialAlias::new("remove-orphan");
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: "anthropic".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "orphan fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("descriptor");
    let vault = Arc::new(DeleteGateVault {
        inner: MemoryVault::new(),
        fail_delete: AtomicBool::new(true),
    });
    vault
        .put(&alias, b"ORPHAN_REMOVE_SECRET_441a")
        .expect("seed secret");
    let provision = VaultProvision::Available(vault.clone() as Arc<dyn Vault>);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let request_json = r#"{"alias":"remove-orphan","expected_revision":0}"#.to_owned();
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    assert!(matches!(
        store
            .account_remove_claim_receipt::<RemoveReceipt>(
                "pending-remove-orphan".into(),
                request_digest,
                request_json,
                r#"{"provider":"anthropic","was_active":true}"#.into(),
                Some(0),
                alias.as_str().into(),
                "anthropic".into(),
                true,
            )
            .await
            .expect("claim remove"),
        ManagementClaim::Fresh
    ));

    reconcile_remove_receipts(&store, &mut accounts, &provision)
        .await
        .expect("first reconciliation");
    assert!(accounts.get(&alias).is_none());
    assert!(vault.resolve(&alias).is_ok(), "failed delete leaves orphan");
    assert_eq!(
        store
            .reserved_account_aliases()
            .await
            .expect("reserved aliases"),
        vec![alias.as_str().to_owned()]
    );
    assert_eq!(
        store
            .account_remove_receipts()
            .await
            .expect("pending receipt")
            .len(),
        1
    );
    assert_eq!(store.management_revision().await.expect("revision"), 0);

    vault.fail_delete.store(false, Ordering::SeqCst);
    reconcile_remove_receipts(&store, &mut accounts, &provision)
        .await
        .expect("second reconciliation");
    assert!(vault.resolve(&alias).is_err());
    assert!(
        store
            .reserved_account_aliases()
            .await
            .expect("released reservation")
            .is_empty()
    );
    assert!(
        store
            .account_remove_receipts()
            .await
            .expect("finalized receipt")
            .is_empty()
    );
    assert_eq!(store.management_revision().await.expect("revision"), 1);
}

/// Pending W5c provider receipts remain recoverable immediately after the
/// v8 migration, before any discovered catalog exists.
///
/// MUTATION CHECK: replace the `reconcile_set_default_model` and
/// `reconcile_configure` calls in `reconcile_provider_receipts` with their
/// normal discovered-only twins. Expected runtime failure:
/// `reconcile_provider_receipts` returns `InvalidArgument` because the
/// migrated cache is empty, leaving both receipts pending.
/// Verified by revert on 2026-07-30.
#[tokio::test]
async fn pre_v8_pending_provider_receipts_reconcile_without_a_discovered_cache() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let legacy_profiles = vec![
        ProviderProfileV1 {
            provider_id: "legacy-default".to_owned(),
            display_name: "legacy-default".to_owned(),
            api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
            base_url: Some("https://legacy-default.example.invalid".to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            enabled: true,
            auth_requirement: ProviderAuthRequirementWire::ApiKey,
            configured_models: vec![
                "frontier-legacy-a".to_owned(),
                "frontier-legacy-b".to_owned(),
            ],
            default_model: Some("frontier-legacy-a".to_owned()),
            promotion_model: None,
            catalog_selection_key: None,
            provenance: crate::provider_registry::ProviderProvenance::Custom,
            trust: haider_rpc::ProviderTrustWire::Full,
        },
        ProviderProfileV1 {
            provider_id: "legacy-configure".to_owned(),
            display_name: "legacy-configure".to_owned(),
            api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
            base_url: Some("https://legacy-configure.example.invalid".to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            enabled: true,
            auth_requirement: ProviderAuthRequirementWire::ApiKey,
            configured_models: vec!["frontier-legacy-old".to_owned()],
            default_model: Some("frontier-legacy-old".to_owned()),
            promotion_model: None,
            catalog_selection_key: None,
            provenance: crate::provider_registry::ProviderProvenance::Custom,
            trust: haider_rpc::ProviderTrustWire::Full,
        },
    ];
    let provider_store: Box<dyn ProviderRegistryStoreLike> =
        Box::new(TestProviderStore(StdMutex::new(legacy_profiles.clone())));
    let mut providers = ProviderRegistry::new(
        provider_store,
        legacy_profiles,
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("legacy provider registry");

    let default_identity = SetDefaultModelIdentity {
        provider: "legacy-default".to_owned(),
        model: "frontier-legacy-b".to_owned(),
        expected_revision: 0,
    };
    let (default_json, default_digest) = command_json(&default_identity).expect("default identity");
    assert!(matches!(
        store
            .management_claim_receipt::<ProviderReceipt>(
                "legacy-default-pending".to_owned(),
                ACCOUNT_SET_DEFAULT_MODEL_METHOD.to_owned(),
                default_digest,
                default_json,
                None,
                Some(0),
            )
            .await
            .expect("claim legacy default"),
        ManagementClaim::Fresh
    ));

    let configure_input = ProviderConfigureInput {
        provider: "legacy-configure".to_owned(),
        api_family: None,
        origin: None,
        auth_requirement: None,
        enabled: true,
        models: vec!["frontier-legacy-new".to_owned()],
        default_model: Some("frontier-legacy-new".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    };
    let configure_identity = ProviderConfigureIdentity {
        input: configure_input.clone(),
        expected_revision: 0,
    };
    let (configure_json, configure_digest) =
        command_json(&configure_identity).expect("configure identity");
    assert!(matches!(
        store
            .management_claim_receipt::<ProviderReceipt>(
                "legacy-configure-pending".to_owned(),
                PROVIDER_CONFIGURE_METHOD.to_owned(),
                configure_digest,
                configure_json,
                Some(serde_json::to_string(&configure_input).expect("recovery JSON")),
                Some(0),
            )
            .await
            .expect("claim legacy configure"),
        ManagementClaim::Fresh
    ));

    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut providers)
        .await
        .expect("legacy receipt reconciliation");
    assert_eq!(store.management_revision().await.expect("revision"), 2);
    assert!(
        store
            .management_receipts(ACCOUNT_SET_DEFAULT_MODEL_METHOD.to_owned())
            .await
            .expect("default receipts")
            .iter()
            .all(|row| row.state == "committed")
    );
    assert!(
        store
            .management_receipts(PROVIDER_CONFIGURE_METHOD.to_owned())
            .await
            .expect("configure receipts")
            .iter()
            .all(|row| row.state == "committed")
    );
    let configured = providers
        .get("legacy-configure")
        .expect("reconciled configured profile");
    assert_eq!(configured.configured_models, vec!["frontier-legacy-new"]);
    let summary = providers
        .summary("legacy-configure", &|_| false)
        .expect("legacy summary");
    assert_eq!(summary.models, vec!["frontier-legacy-new"]);
    assert_eq!(
        summary.availability,
        haider_rpc::ProviderAvailabilityWire::Unavailable
    );
    // A custom OpenAI-compatible provider's configured default survives an empty
    // discovered catalog (v0.0.958 defect-1 fix: discovery is advisory inventory,
    // it cannot erase the configured wire model). Pre-958 this was erroneously None.
    assert_eq!(
        summary.default_model,
        Some("frontier-legacy-new".to_owned())
    );
    store.close().await.expect("close");
}

/// Q1 crash law: once discovery has authenticated and the configure receipt
/// owns its public catalog, startup reconciliation restores both the profile
/// and the live picker inventory without retaining or requesting a secret.
///
/// MUTATION CHECK: ignore `discovered_models` in
/// `reconcile_provider_receipts`. The summary and durable cache assertions
/// below become empty after the simulated crash boundary.
#[tokio::test]
async fn pending_custom_configure_reconciliation_restores_discovered_inventory() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let model_source = Arc::new(CachedProviderModelSource::default());
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let mut providers = ProviderRegistry::new(provider_store, Vec::new(), model_source)
        .expect("empty provider registry");
    let input = ProviderConfigureInput {
        provider: "recovered-router".into(),
        api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
        origin: Some("https://router.example.invalid/v1".into()),
        auth_requirement: Some(ProviderAuthRequirementWire::None),
        enabled: true,
        models: vec!["recovered-model".into()],
        default_model: Some("recovered-model".into()),
        response_open_timeout_ms: Some(45_000),
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    };
    let identity = ProviderConfigureIdentity {
        input: input.clone(),
        expected_revision: 0,
    };
    let (request_json, request_digest) = command_json(&identity).expect("configure identity");
    let recovery = ProviderConfigureRecovery {
        catalog_producer: configure_catalog_producer(
            "test-profile",
            "recovered-router",
            Some("https://router.example.invalid/v1"),
            ProviderAuthRequirementWire::None,
            &memory_accounts(),
        ),
        previous_origin: None,
        input,
        previous_auth_requirement: None,
        discovered_models: Some(vec![haider_provider::DiscoveredModel {
            slug: "recovered-model".into(),
            display_name: "Recovered Model".into(),
            context_window: Some(128_000),
            max_output_tokens: Some(32_768),
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        }]),
        discovered_etag: Some("recovered-etag".into()),
        revision_unchanged: false,
        revision_unchanged_response: None,
    };
    assert!(matches!(
        store
            .management_claim_receipt::<ProviderReceipt>(
                "recovered-custom-configure".into(),
                PROVIDER_CONFIGURE_METHOD.into(),
                request_digest,
                request_json,
                Some(serde_json::to_string(&recovery).expect("recovery JSON")),
                Some(0),
            )
            .await
            .expect("claim pending configure"),
        ManagementClaim::Fresh
    ));

    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut providers)
        .await
        .expect("reconcile custom configure");
    let summary = providers
        .summary("recovered-router", &|_| false)
        .expect("recovered summary");
    assert_eq!(summary.models, vec!["recovered-model"]);
    assert_eq!(summary.model_details[0].context_window, Some(128_000));
    assert!(summary.inventory.fetched_at_ms().is_some());
    let cached = store
        .provider_models("recovered-router".into())
        .await
        .expect("read recovered cache")
        .expect("recovered cache row");
    assert_eq!(cached.etag.as_deref(), Some("recovered-etag"));
    assert!(cached.models_json.contains("recovered-model"));
    assert_eq!(store.management_revision().await.expect("revision"), 1);
    store.close().await.expect("close");
}

#[tokio::test]
async fn recovered_authenticated_custom_catalog_without_account_has_no_durable_row() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let model_source = Arc::new(CachedProviderModelSource::default());
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let mut providers = ProviderRegistry::new(provider_store, Vec::new(), model_source)
        .expect("empty provider registry");
    let input = ProviderConfigureInput {
        provider: "auth-router".into(),
        api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
        origin: Some("https://router.example.invalid/v1".into()),
        auth_requirement: Some(ProviderAuthRequirementWire::ApiKey),
        enabled: true,
        models: vec!["remote-model".into()],
        default_model: Some("remote-model".into()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    };
    let (request_json, request_digest) = command_json(&ProviderConfigureIdentity {
        input: input.clone(),
        expected_revision: 0,
    })
    .expect("configure identity");
    let recovery = ProviderConfigureRecovery {
        catalog_producer: None,
        previous_origin: None,
        input,
        previous_auth_requirement: None,
        discovered_models: Some(vec![DiscoveredModel {
            slug: "remote-model".into(),
            display_name: "Remote Model".into(),
            context_window: Some(10_000),
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        }]),
        discovered_etag: Some("synthetic-etag".into()),
        revision_unchanged: false,
        revision_unchanged_response: None,
    };
    store
        .management_claim_receipt::<ProviderReceipt>(
            "recover-auth-router".into(),
            PROVIDER_CONFIGURE_METHOD.into(),
            request_digest,
            request_json,
            Some(serde_json::to_string(&recovery).expect("recovery JSON")),
            Some(0),
        )
        .await
        .expect("claim");
    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut providers)
        .await
        .expect("reconcile");
    assert!(
        store
            .provider_models("auth-router".into())
            .await
            .expect("read")
            .is_none()
    );
    assert!(
        providers
            .summary("auth-router", &|_| false)
            .expect("summary")
            .models
            .contains(&"remote-model".into())
    );
    store.close().await.expect("close");
}

#[tokio::test]
async fn legacy_staged_configure_receipt_restores_only_explicit_models() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let model_source = Arc::new(CachedProviderModelSource::default());
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let mut providers =
        ProviderRegistry::new(provider_store, Vec::new(), model_source).expect("provider registry");
    let requested = ProviderConfigureInput {
        provider: "legacy-staged-router".into(),
        api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
        origin: Some("https://router.example.invalid/v1".into()),
        auth_requirement: Some(ProviderAuthRequirementWire::ApiKey),
        enabled: true,
        models: vec!["explicit-static".into()],
        default_model: Some("explicit-static".into()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    };
    let (request_json, request_digest) = command_json(&ProviderConfigureIdentity {
        input: requested.clone(),
        expected_revision: 0,
    })
    .expect("request identity");
    let mut contaminated = requested;
    contaminated.models = vec!["staged-B-private".into()];
    contaminated.default_model = Some("staged-B-private".into());
    let recovery = ProviderConfigureRecovery {
        input: contaminated,
        previous_auth_requirement: None,
        previous_origin: None,
        discovered_models: Some(vec![DiscoveredModel {
            slug: "staged-B-private".into(),
            display_name: "staged B".into(),
            context_window: None,
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        }]),
        discovered_etag: None,
        catalog_producer: None,
        revision_unchanged: false,
        revision_unchanged_response: None,
    };
    store
        .management_claim_receipt::<ProviderReceipt>(
            "legacy-staged".into(),
            PROVIDER_CONFIGURE_METHOD.into(),
            request_digest,
            request_json,
            Some(serde_json::to_string(&recovery).expect("recovery JSON")),
            Some(0),
        )
        .await
        .expect("claim receipt");
    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut providers)
        .await
        .expect("recover legacy configure");
    let summary = providers
        .summary("legacy-staged-router", &|_| false)
        .expect("summary");
    assert!(summary.models.contains(&"explicit-static".into()));
    assert!(!summary.models.contains(&"staged-B-private".into()));
    assert!(
        store
            .provider_models("legacy-staged-router".into())
            .await
            .expect("catalog")
            .is_none()
    );
    store.close().await.expect("close");
}

struct UnusedIdentityVerifier;

#[async_trait::async_trait]
impl crate::oauth::OAuthIdentityVerifier for UnusedIdentityVerifier {
    async fn verify(
        &self,
        _id_token: &[u8],
        _expected: crate::oauth::OAuthIdentityExpectation<'_>,
    ) -> Result<haider_accounts::OAuthIdentityV1, crate::oauth::OAuthPublicError> {
        panic!("the unexpired model-refresh fixture must not verify an ID token")
    }
}

type ModelDiscoveryObservation = (CatalogSource, Option<String>, Option<String>);

pub(super) struct BlockingModelDiscoverer {
    pub(super) started: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) seen: StdMutex<Vec<ModelDiscoveryObservation>>,
    pub(super) results: StdMutex<std::collections::VecDeque<ModelDiscoveryFixture>>,
}

pub(super) enum ModelDiscoveryFixture {
    Return(Result<DiscoveredCatalog, CatalogError>),
    Panic,
}

/// MUTATION CHECK: omit Haider Code from `catalog_source`. Expected runtime
/// failure: first-class model refresh cannot select its fixed authenticated
/// provider catalog.
#[test]
fn haider_code_catalog_source_is_public_without_an_account() {
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let providers = ProviderRegistry::new(
        provider_store,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([HAIDER_CODE_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("Haider Code provider registry");
    let (source, auth) =
        catalog_source(HAIDER_CODE_PROVIDER_NAME, &providers).expect("Haider Code catalog source");
    assert_eq!(source, CatalogSource::HaiderCodeApi);
    assert_eq!(source.endpoint(), "https://haidercode.ai/v1/models");
    assert_eq!(auth, ProviderAuthRequirementWire::None);
}

/// WH3 registry/refresh projection half — the named source resolves to the
/// fixed DeepSeek catalog and an authenticated mocked discovery replaces
/// the fallback inventory while lighting the pair Available.
#[tokio::test]
async fn wh3_deepseek_catalog_source_populates_models_and_flips_available() {
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let providers = ProviderRegistry::new(
        provider_store,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([DEEPSEEK_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("DeepSeek provider registry");
    let (source, auth) =
        catalog_source(DEEPSEEK_PROVIDER_NAME, &providers).expect("DeepSeek catalog source");
    assert_eq!(source, CatalogSource::DeepSeekApi);
    assert_eq!(source.endpoint(), "https://api.deepseek.com/models");
    assert_eq!(auth, ProviderAuthRequirementWire::ApiKey);

    let before = providers
        .summary(DEEPSEEK_PROVIDER_NAME, &|_| false)
        .expect("signed-out DeepSeek");
    assert_eq!(
        before.availability,
        haider_rpc::ProviderAvailabilityWire::Unavailable
    );

    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "deepseek-live-fixture".to_owned(),
                    display_name: "DeepSeek Live Fixture".to_owned(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: None,
            })),
        ])),
    });
    let discovery = {
        let discoverer = Arc::clone(&discoverer);
        let source = source.clone();
        tokio::spawn(async move {
            discoverer
                .discover(
                    source,
                    CatalogDestination::InProcess,
                    Some("DEEPSEEK_DISCOVERY_KEY_SENTINEL_43af"),
                    None,
                )
                .await
        })
    };
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("mock DeepSeek GET started");
    discoverer.release.notify_one();
    let discovered = discovery
        .await
        .expect("mock DeepSeek discovery task")
        .expect("mock DeepSeek /models response");
    assert_eq!(
        discoverer.seen.lock().expect("seen").as_slice(),
        [(
            CatalogSource::DeepSeekApi,
            Some("DEEPSEEK_DISCOVERY_KEY_SENTINEL_43af".to_owned()),
            None,
        )]
    );
    providers.replace_discovered_models(
        DEEPSEEK_PROVIDER_NAME.to_owned(),
        discovered.models,
        unix_ms_after(Duration::ZERO),
    );
    let after = providers
        .summary(DEEPSEEK_PROVIDER_NAME, &|provider| {
            provider == DEEPSEEK_PROVIDER_NAME
        })
        .expect("discovered DeepSeek");
    assert_eq!(after.models, ["deepseek-live-fixture"]);
    assert_eq!(
        after.availability,
        haider_rpc::ProviderAvailabilityWire::Available
    );
    assert!(after.model_details[0].supported_efforts.is_empty());
    assert!(after.model_details[0].supported_speeds.is_empty());
}

#[async_trait::async_trait]
impl ProviderModelDiscoverer for BlockingModelDiscoverer {
    async fn discover(
        &self,
        source: CatalogSource,
        _destination: CatalogDestination,
        access_token: Option<&str>,
        etag: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        self.seen.lock().expect("seen lock").push((
            source,
            access_token.map(str::to_owned),
            etag.map(str::to_owned),
        ));
        self.started.notify_one();
        self.release.notified().await;
        let result = self
            .results
            .lock()
            .expect("results lock")
            .pop_front()
            .expect("queued discovery result");
        match result {
            ModelDiscoveryFixture::Return(result) => result,
            ModelDiscoveryFixture::Panic => panic!("injected model discovery panic"),
        }
    }
}

struct GeminiCatalogLoginValidator;

#[async_trait::async_trait]
impl CredentialValidator for GeminiCatalogLoginValidator {
    fn supports(&self, provider: &str) -> bool {
        provider == GEMINI_PROVIDER_NAME
    }

    async fn validate(
        &self,
        provider: &str,
        _model: &str,
        _secret: &[u8],
        _endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        assert_eq!(provider, GEMINI_PROVIDER_NAME);
        Ok(ValidatedIdentity {
            identity: "Gemini catalog fixture".into(),
        })
    }
}

async fn start_gemini_catalog_test_actor(
    discovery_disabled: bool,
) -> (
    tempfile::TempDir,
    SqliteStoreHandle,
    AccountActorHandle,
    CredentialBroker,
    Arc<BlockingModelDiscoverer>,
) {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let vault = Arc::new(MemoryVault::new());
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let providers = ProviderRegistry::new(
        provider_store,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([GEMINI_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("Gemini provider registry");
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "gemini-2.5-flash".to_owned(),
                    display_name: "Gemini 2.5 Flash".to_owned(),
                    context_window: Some(1_048_576),
                    max_output_tokens: Some(65_536),
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: None,
            })),
        ])),
    });
    let discoverer_trait: Arc<dyn ProviderModelDiscoverer> = discoverer.clone();
    let broker_vault = vault.clone() as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let (actor, broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: vault as Arc<dyn Vault>,
            validator: Arc::new(GeminiCatalogLoginValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management),
            device_discovery: DeviceDiscoverySnapshot::new(discovery_disabled),
            profile_id: "gemini-catalog-flight".to_owned(),
            default_model: "unused".to_owned(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: RefreshFenceRegistry::default(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            CredentialBroker::new(
                broker_vault,
                crate::oauth::isolated_oauth_catalog_for_test(),
                broker_snapshot,
                commands,
            )
        },
        discoverer_trait,
        Arc::new(UnreachableGcloud),
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
    )
    .expect("Gemini catalog actor");
    (dir, store, actor, broker, discoverer)
}

async fn login_gemini_catalog_fixture(actor: &AccountActorHandle, suffix: &str) {
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::Login(Box::new(LoginJob {
            command_id: format!("gemini-catalog-login-{suffix}"),
            provider: GEMINI_PROVIDER_NAME.to_owned(),
            display_alias: Some(format!("gemini-catalog-{suffix}")),
            validation_model: Some("gemini-2.5-flash".to_owned()),
            replace_existing: false,
            secret: Some(Zeroizing::new(
                format!("GEMINI_CATALOG_KEY_{suffix}").into_bytes(),
            )),
            route: LoginRoute {
                request_id: RequestId::new(format!("gemini-catalog-login-{suffix}")),
                sink,
            },
        })))
        .await
        .expect("Gemini login handoff");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("Gemini login response deadline")
            .expect("Gemini login response"),
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { .. },
            ..
        }
    ));
}

/// Credential-triggered discovery is invisible to foreground refreshes: a
/// foreground caller adopts the one active automatic flight. The daemon-wide
/// discovery-off policy suppresses only that automatic work; an explicit
/// refresh remains available and still performs exactly one bounded flight.
#[tokio::test]
async fn automatic_catalog_flight_coalesces_foreground_and_honors_discovery_disabled() {
    let (_dir, store, mut actor, broker, discoverer) = start_gemini_catalog_test_actor(false).await;
    login_gemini_catalog_fixture(&actor, "coalesce").await;
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("automatic catalog flight started");

    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: GEMINI_PROVIDER_NAME.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("gemini-foreground-refresh"),
                sink,
            }),
        })
        .await
        .expect("foreground refresh handoff");
    assert!(
        tokio::time::timeout(Duration::from_millis(25), frames.recv())
            .await
            .is_err(),
        "foreground refresh must await the automatic flight, not answer busy"
    );
    discoverer.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("coalesced refresh deadline")
            .expect("coalesced refresh response"),
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { .. },
            ..
        }
    ));
    assert_eq!(discoverer.seen.lock().expect("seen").len(), 1);
    actor.shutdown().await;
    assert!(broker.shutdown().await);
    store.close().await.expect("close coalescing store");

    let (_dir, store, mut actor, broker, discoverer) = start_gemini_catalog_test_actor(true).await;
    login_gemini_catalog_fixture(&actor, "disabled").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), discoverer.started.notified())
            .await
            .is_err(),
        "discovery-disabled daemon must not launch an automatic catalog flight"
    );
    assert!(discoverer.seen.lock().expect("seen").is_empty());

    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: GEMINI_PROVIDER_NAME.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("gemini-explicit-refresh"),
                sink,
            }),
        })
        .await
        .expect("explicit refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("explicit catalog flight remains available");
    discoverer.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("explicit refresh deadline")
            .expect("explicit refresh response"),
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { .. },
            ..
        }
    ));
    assert_eq!(discoverer.seen.lock().expect("seen").len(), 1);
    actor.shutdown().await;
    assert!(broker.shutdown().await);
    store.close().await.expect("close disabled store");
}

pub(super) fn refresh_oauth_catalog() -> OAuthProviderCatalog {
    let registration = crate::oauth::OAuthProviderRegistration::new(
        OPENAI_OAUTH_PROVIDER_NAME,
        "http://127.0.0.1:32111",
        "http://127.0.0.1:32111/authorize",
        "http://127.0.0.1:32111/token",
        "model-refresh-client",
        vec!["inference".to_owned()],
        "model-refresh-audience",
        Some("model-refresh-resource".to_owned()),
        true,
        Arc::new(UnusedIdentityVerifier),
    )
    .expect("test registration");
    OAuthProviderCatalog::with_test_registrations([registration]).expect("test catalog")
}

fn refresh_oauth_bundle() -> haider_accounts::OAuthTokenBundleV1 {
    refresh_oauth_bundle_with_access(b"MODEL_REFRESH_ACCESS_SENTINEL_73c1")
}

#[test]
fn oauth_intake_digest_covers_refresh_and_id_token_bytes() {
    let first = refresh_oauth_bundle();
    assert_eq!(
        oauth_credential_digest(&first),
        oauth_credential_digest(&refresh_oauth_bundle())
    );
    let changed_refresh = haider_accounts::OAuthTokenBundleV1::new(
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        "http://127.0.0.1:32111".to_owned(),
        "model-refresh-audience".to_owned(),
        Some("model-refresh-resource".to_owned()),
        "Bearer".to_owned(),
        Zeroizing::new(b"MODEL_REFRESH_ACCESS_SENTINEL_73c1".to_vec()),
        Some(Zeroizing::new(b"different-synthetic-refresh".to_vec())),
        u64::MAX - 1,
        Some(u64::MAX),
        vec!["inference".to_owned()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "model-refresh-subject".to_owned(),
            display_identity: "model refresh fixture".to_owned(),
        },
        2,
    )
    .expect("changed refresh bundle");
    assert_ne!(
        oauth_credential_digest(&first),
        oauth_credential_digest(&changed_refresh)
    );
    let changed_id =
        refresh_oauth_bundle().with_id_token(Zeroizing::new(b"synthetic-id-token".to_vec()));
    assert_ne!(
        oauth_credential_digest(&first),
        oauth_credential_digest(&changed_id)
    );
}

/// MUTATION CHECK (W5g-5b): drop the custom-profile arm from
/// `catalog_source`. Expected runtime failure: the first refresh answers
/// unavailable instead of publishing `custom-key-model` in its summary.
///
/// MUTATION CHECK: source custom discovery from the credential descriptor.
/// Expected runtime failure: the fake observes the descriptor's decoy origin
/// instead of the registry profile's stored origin.
///
/// MUTATION CHECK: always attach a bearer credential. Expected runtime
/// failure: the no-auth profile's second discovery observation contains a
/// token instead of `None`.
#[tokio::test]
async fn custom_provider_refresh_uses_stored_origin_and_publishes_discovered_slugs() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let key_provider = "custom-refresh-key";
    let no_auth_provider = "custom-refresh-none";
    let key_origin = "http://127.0.0.1:12401/v1";
    let no_auth_origin = "https://no-auth-models.example.invalid/v1";
    let profiles = vec![
        ProviderProfileV1 {
            provider_id: key_provider.to_owned(),
            display_name: key_provider.to_owned(),
            api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
            base_url: Some(key_origin.to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            enabled: true,
            auth_requirement: ProviderAuthRequirementWire::ApiKey,
            configured_models: vec!["seed-key".to_owned()],
            default_model: Some("seed-key".to_owned()),
            promotion_model: None,
            catalog_selection_key: None,
            provenance: ProviderProvenance::Custom,
            trust: haider_rpc::ProviderTrustWire::Full,
        },
        ProviderProfileV1 {
            provider_id: no_auth_provider.to_owned(),
            display_name: no_auth_provider.to_owned(),
            api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
            base_url: Some(no_auth_origin.to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            enabled: true,
            auth_requirement: ProviderAuthRequirementWire::None,
            configured_models: vec!["seed-none".to_owned()],
            default_model: Some("seed-none".to_owned()),
            promotion_model: None,
            catalog_selection_key: None,
            provenance: ProviderProvenance::Custom,
            trust: haider_rpc::ProviderTrustWire::Full,
        },
        ProviderProfileV1 {
            provider_id: GEMINI_PROVIDER_NAME.to_owned(),
            display_name: GEMINI_PROVIDER_NAME.to_owned(),
            api_family: ProviderApiFamilyWire::GeminiGenerateContent,
            base_url: Some(haider_provider::GEMINI_API_BASE_URL.to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            enabled: true,
            auth_requirement: ProviderAuthRequirementWire::ApiKey,
            configured_models: Vec::new(),
            default_model: None,
            promotion_model: None,
            catalog_selection_key: None,
            provenance: ProviderProvenance::BuiltIn,
            trust: haider_rpc::ProviderTrustWire::Full,
        },
    ];
    let provider_store: Box<dyn ProviderRegistryStoreLike> =
        Box::new(TestProviderStore(StdMutex::new(profiles)));
    let providers = ProviderRegistry::new(
        provider_store,
        Vec::new(),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("custom provider registry");

    let alias = CredentialAlias::new("custom-refresh-key");
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: key_provider.to_owned(),
        base_url: Some("http://203.0.113.7/descriptor-decoy".to_owned()),
        auth_method: AuthMethod::ApiKey,
        identity: "custom refresh key".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let gemini_alias = CredentialAlias::new("gemini-refresh-key");
    let gemini_descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: gemini_alias.clone(),
        provider: GEMINI_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "Gemini refresh key".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let mut accounts = memory_accounts();
    accounts.add(descriptor).expect("custom descriptor");
    accounts.add(gemini_descriptor).expect("Gemini descriptor");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, b"CUSTOM_REFRESH_API_KEY_SENTINEL_5b")
        .expect("seed custom API key");
    vault
        .put(&gemini_alias, b"GEMINI_REFRESH_API_KEY_SENTINEL_8c")
        .expect("seed Gemini API key");
    let management =
        ManagementSnapshot::new(0, accounts.list().to_vec(), providers.summaries(&|_| false));
    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "custom-key-model".to_owned(),
                    display_name: "custom-key-model".to_owned(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: None,
            })),
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "gemini-2.5-flash".to_owned(),
                    display_name: "Gemini 2.5 Flash".to_owned(),
                    context_window: Some(1_048_576),
                    max_output_tokens: Some(65_536),
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: Some(r#"W/"gemini-catalog""#.to_owned()),
            })),
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "custom-public-model".to_owned(),
                    display_name: "custom-public-model".to_owned(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: None,
            })),
        ])),
    });
    let discoverer_trait: Arc<dyn ProviderModelDiscoverer> = discoverer.clone();
    let broker_vault = vault.clone() as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let (mut actor, _broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: vault as Arc<dyn Vault>,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management),
            device_discovery: DeviceDiscoverySnapshot::new(false),
            profile_id: "custom-refresh".to_owned(),
            default_model: "unused".to_owned(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: RefreshFenceRegistry::default(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            CredentialBroker::new(
                broker_vault,
                crate::oauth::isolated_oauth_catalog_for_test(),
                broker_snapshot,
                commands,
            )
        },
        discoverer_trait,
        Arc::new(UnreachableGcloud),
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
    )
    .expect("custom refresh actor");

    let (key_sink, mut key_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: key_provider.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("custom-key-refresh"),
                sink: key_sink,
            }),
        })
        .await
        .expect("key refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("key discovery started");
    discoverer.release.notify_one();
    let key_frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, key_frames.recv())
        .await
        .expect("key refresh deadline")
        .expect("key refresh response");
    match key_frame {
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { provider, .. },
            ..
        } => assert_eq!(provider.models, vec!["custom-key-model"]),
        other => panic!("unexpected key refresh response: {other:?}"),
    }

    let (gemini_sink, mut gemini_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: GEMINI_PROVIDER_NAME.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("gemini-key-refresh"),
                sink: gemini_sink,
            }),
        })
        .await
        .expect("Gemini refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("Gemini discovery started");
    discoverer.release.notify_one();
    let gemini_frame =
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, gemini_frames.recv())
            .await
            .expect("Gemini refresh deadline")
            .expect("Gemini refresh response");
    match gemini_frame {
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { provider, .. },
            ..
        } => {
            assert_eq!(provider.models, vec!["gemini-2.5-flash"]);
            assert_eq!(provider.model_details[0].context_window, Some(1_048_576));
        }
        other => panic!("unexpected Gemini refresh response: {other:?}"),
    }

    let (none_sink, mut none_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: no_auth_provider.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("custom-none-refresh"),
                sink: none_sink,
            }),
        })
        .await
        .expect("no-auth refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("no-auth discovery started");
    discoverer.release.notify_one();
    let none_frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, none_frames.recv())
        .await
        .expect("no-auth refresh deadline")
        .expect("no-auth refresh response");
    match none_frame {
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { provider, .. },
            ..
        } => assert_eq!(provider.models, vec!["custom-public-model"]),
        other => panic!("unexpected no-auth refresh response: {other:?}"),
    }

    assert_eq!(
        discoverer.seen.lock().expect("seen").as_slice(),
        [
            (
                CatalogSource::OpenAiCompatible {
                    origin: key_origin.to_owned()
                },
                Some("CUSTOM_REFRESH_API_KEY_SENTINEL_5b".to_owned()),
                None,
            ),
            (
                CatalogSource::GeminiApiKey,
                Some("GEMINI_REFRESH_API_KEY_SENTINEL_8c".to_owned()),
                None,
            ),
            (
                CatalogSource::OpenAiCompatible {
                    origin: no_auth_origin.to_owned()
                },
                None,
                None,
            ),
        ],
        "discovery uses only stored profile origins and the declared auth mode"
    );
    actor.shutdown().await;
    store.close().await.expect("close");
}

#[test]
fn old_codex_cache_forces_full_refresh_before_etag_reuse() {
    let legacy = haider_core::CachedModels {
        models_json: r#"[{"slug":"old-row","display_name":"Old Row","context_window":null,"description":null,"default_effort":null,"supported_efforts":[],"visible":true,"priority":null}]"#.into(),
        etag: Some("fixture-etag".into()),
        fetched_at_ms: 1,
    };
    assert_eq!(
        catalog_refresh_etag(OPENAI_OAUTH_PROVIDER_NAME, Some(&legacy)),
        None
    );
    assert_eq!(
        catalog_refresh_etag(ANTHROPIC_OAUTH_PROVIDER_NAME, Some(&legacy)).as_deref(),
        Some("fixture-etag")
    );
    let current = haider_core::CachedModels {
        models_json: legacy.models_json.replace(
            "\"priority\":null",
            "\"priority\":null,\"use_responses_lite\":true",
        ),
        ..legacy
    };
    assert_eq!(
        catalog_refresh_etag(OPENAI_OAUTH_PROVIDER_NAME, Some(&current)).as_deref(),
        Some("fixture-etag")
    );
}

/// Refresh HTTP is handed to an owned task, broker resolution exposes only
/// the OAuth access token, and the actor alone publishes the durable result.
///
/// MUTATION CHECK 1: after `begin_provider_models_refresh` returns in the
/// `RefreshProviderModels` actor arm, await `model_refreshes.join_next()`
/// before receiving another command. Expected runtime failure: the
/// `ResolveCredential` request times out while discovery is blocked.
///
/// MUTATION CHECK 2: replace `management.publish(...)` in the successful
/// refresh completion with `management.publish_accounts(...)`. Expected
/// runtime failure: the final management snapshot still contains the old
/// fixture inventory instead of `frontier-refresh`.
///
/// MUTATION CHECK 3: replace the cached ETag extraction in
/// `begin_provider_models_refresh` with `let etag = None`. Expected runtime
/// failure: the second discovery observation has no `W/"refresh-etag"`
/// conditional validator.
///
/// MUTATION CHECK 4: in the `CatalogError::Unavailable` completion arm,
/// upsert the prior cache with a new timestamp before responding. Expected
/// runtime failure: the exact cached-row equality after the third refresh
/// observes a changed `fetched_at_ms`.
///
/// MUTATION CHECK 5: drop the JoinError cleanup/response in the actor's
/// `model_refreshes.join_next_with_id()` arm. Expected runtime failure: the
/// panicked discovery's correlation receives no retryable provider error
/// (and its retry remains permanently busy).
///
/// MUTATION CHECK 6: restore the immediate `break` in the
/// `AccountCommand::Shutdown` arm. Expected runtime failure: graceful
/// shutdown completes while discovery is still blocked and drops the
/// accepted refresh response.
/// All six verified by revert on 2026-07-30.
#[tokio::test]
async fn provider_model_refresh_does_not_block_actor_and_publishes_cache_provenance() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let alias = CredentialAlias::new("model-refresh-active");
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "model refresh fixture".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let fallback_alias = CredentialAlias::new("model-refresh-fallback");
    let fallback_descriptor = CredentialDescriptor {
        alias: fallback_alias.clone(),
        active: false,
        identity: "model refresh fallback".to_owned(),
        ..descriptor.clone()
    };
    let mut accounts = memory_accounts();
    accounts.add(descriptor.clone()).expect("descriptor");
    accounts
        .add(fallback_descriptor)
        .expect("fallback descriptor");
    let active_cache_key = ProviderModelCacheKey::for_account(
        OPENAI_OAUTH_PROVIDER_NAME,
        accounts.get(&alias).expect("persisted active descriptor"),
    );
    let cache_key = ProviderModelCacheKey::for_account(
        OPENAI_OAUTH_PROVIDER_NAME,
        accounts
            .get(&fallback_alias)
            .expect("persisted fallback descriptor"),
    );
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(
            &alias,
            &refresh_oauth_bundle().encode().expect("encode bundle"),
        )
        .expect("seed OAuth bundle");
    vault
        .put(
            &fallback_alias,
            &refresh_oauth_bundle_with_access(b"MODEL_REFRESH_LIVE_SENTINEL_973")
                .encode()
                .expect("encode fallback bundle"),
        )
        .expect("seed fallback OAuth bundle");
    let providers = test_provider_registry();
    let management =
        ManagementSnapshot::new(0, accounts.list().to_vec(), providers.summaries(&|_| false));
    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Err(CatalogError::Unavailable {
                reason: "provider does not serve a model list to this credential (403)".to_owned(),
            })),
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "frontier-refresh".to_owned(),
                    display_name: "Provider Refresh Fixture".to_owned(),
                    context_window: None,
                    max_output_tokens: None,
                    description: Some("provider-owned refresh provenance".to_owned()),
                    default_effort: Some("medium".to_owned()),
                    supported_efforts: vec!["low".to_owned(), "medium".to_owned()],
                    visible: true,
                    priority: Some(7),
                    use_responses_lite: Some(true),
                    extensions: None,
                }],
                etag: Some(r#"W/"refresh-etag""#.to_owned()),
            })),
            ModelDiscoveryFixture::Return(Err(CatalogError::NotModified)),
            ModelDiscoveryFixture::Return(Err(CatalogError::Unavailable {
                reason: "fixture catalog is unavailable".to_owned(),
            })),
            ModelDiscoveryFixture::Panic,
            ModelDiscoveryFixture::Return(Err(CatalogError::NotModified)),
            ModelDiscoveryFixture::Return(Err(CatalogError::NotModified)),
        ])),
    });
    let discoverer_trait: Arc<dyn ProviderModelDiscoverer> = discoverer.clone();
    let broker_vault = vault.clone() as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let (mut actor, broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: vault as Arc<dyn Vault>,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management.clone()),
            device_discovery: DeviceDiscoverySnapshot::new(false),
            profile_id: "model-refresh".to_owned(),
            default_model: "unused".to_owned(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences: RefreshFenceRegistry::default(),
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            CredentialBroker::new(
                broker_vault,
                refresh_oauth_catalog(),
                broker_snapshot,
                commands,
            )
        },
        discoverer_trait,
        Arc::new(UnreachableGcloud),
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
    )
    .expect("actor with broker");

    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: None,
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models"),
                sink,
            }),
        })
        .await
        .expect("refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("discovery started");

    let (completed, resolved) = tokio::sync::oneshot::channel();
    actor
        .commands()
        .send(AccountCommand::ResolveCredential {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            model: None,
            failure: None,
            quota_account: None,
            require_quota_match: false,
            completed,
        })
        .await
        .expect("resolver handoff");
    let resolved = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, resolved)
        .await
        .expect("actor remained responsive")
        .expect("resolver response")
        .expect("active descriptor");
    assert_eq!(resolved.descriptor.alias, alias);

    discoverer.release.notify_one();
    discoverer.release.notify_one();
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("refresh response deadline")
        .expect("refresh response");
    match frame {
        WireFrame::Response {
            request_id,
            body: ResponseBody::ProviderModelsRefresh { provider, revision },
        } => {
            assert_eq!(request_id.as_str(), "refresh-models");
            assert_eq!(revision, 2);
            assert_eq!(
                provider
                    .catalog_scope
                    .as_ref()
                    .and_then(|scope| scope.account_alias.as_deref()),
                Some(fallback_alias.as_str()),
                "fallback refresh reply keeps its producing account"
            );
            assert!(provider.models.contains(&"frontier-refresh".to_owned()));
            assert!(provider.models.contains(&"gpt-6-astra".to_owned()));
            assert_eq!(provider.default_model.as_deref(), Some("gpt-6-astra"));
        }
        other => panic!("unexpected refresh response: {other:?}"),
    }

    let seen = discoverer.seen.lock().expect("seen lock").clone();
    assert_eq!(
        &seen[..2],
        [
            (
                CatalogSource::OpenAiSubscription,
                Some("MODEL_REFRESH_ACCESS_SENTINEL_73c1".to_owned()),
                None,
            ),
            (
                CatalogSource::OpenAiSubscription,
                Some("MODEL_REFRESH_LIVE_SENTINEL_973".to_owned()),
                None,
            ),
        ],
        "a catalog 403 retries another healthy account without exposing bundle bytes"
    );
    assert!(
        store
            .provider_models(active_cache_key.into())
            .await
            .expect("active cache read")
            .is_none(),
        "fallback discovery must never populate the refused account's cache"
    );
    let cached = store
        .provider_models(cache_key.clone().into())
        .await
        .expect("cache read")
        .expect("cache row");
    let cached_models: Vec<haider_provider::DiscoveredModel> =
        serde_json::from_str(&cached.models_json).expect("cached catalog");
    assert_eq!(cached_models[0].slug, "frontier-refresh");
    assert_eq!(cached.etag.as_deref(), Some(r#"W/"refresh-etag""#));
    let view = management.read().expect("management view");
    assert_eq!(view.revision, 2);
    let summary = view
        .providers
        .iter()
        .find(|summary| summary.provider == OPENAI_OAUTH_PROVIDER_NAME)
        .expect("refreshed provider");
    assert!(summary.models.contains(&"frontier-refresh".to_owned()));
    assert!(summary.models.contains(&"gpt-6-astra".to_owned()));
    assert_eq!(
        summary.inventory.fetched_at_ms(),
        Some(cached.fetched_at_ms)
    );

    tokio::time::sleep(Duration::from_millis(2)).await;
    let (sink, mut not_modified_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: Some(fallback_alias.clone()),
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models-not-modified"),
                sink,
            }),
        })
        .await
        .expect("conditional refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("conditional discovery started");
    discoverer.release.notify_one();
    let frame = tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        not_modified_frames.recv(),
    )
    .await
    .expect("not-modified response deadline")
    .expect("not-modified response");
    assert!(matches!(
        frame,
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { revision: 2, .. },
            ..
        }
    ));
    let touched = store
        .provider_models(cache_key.clone().into())
        .await
        .expect("touched cache read")
        .expect("touched cache row");
    assert_eq!(touched.models_json, cached.models_json);
    assert_eq!(touched.etag, cached.etag);
    assert!(
        touched.fetched_at_ms > cached.fetched_at_ms,
        "304 refresh must touch only the fetch timestamp"
    );
    let touched_view = management.read().expect("touched management view");
    let touched_summary = touched_view
        .providers
        .iter()
        .find(|summary| summary.provider == OPENAI_OAUTH_PROVIDER_NAME)
        .expect("touched provider summary");
    assert_eq!(
        touched_summary.inventory.fetched_at_ms(),
        Some(touched.fetched_at_ms),
        "304 refresh must republish the cache timestamp without a revision bump"
    );
    assert_eq!(store.management_revision().await.expect("revision"), 2);
    let seen = discoverer.seen.lock().expect("seen lock").clone();
    assert_eq!(
        seen.get(2).and_then(|(_, _, etag)| etag.as_deref()),
        Some(r#"W/"refresh-etag""#)
    );

    tokio::time::sleep(Duration::from_millis(2)).await;
    let before_unavailable = touched;
    let (sink, mut unavailable_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: Some(fallback_alias.clone()),
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models-unavailable"),
                sink,
            }),
        })
        .await
        .expect("unavailable refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("unavailable discovery started");
    discoverer.release.notify_one();
    let frame = tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        unavailable_frames.recv(),
    )
    .await
    .expect("unavailable response deadline")
    .expect("unavailable response");
    match frame {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    message,
                    retryable,
                    data: Some(ErrorData::ProviderModelsUnavailable { provider, reason }),
                },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
            assert_eq!(message, "fixture catalog is unavailable");
            assert!(!retryable);
            assert_eq!(provider, OPENAI_OAUTH_PROVIDER_NAME);
            assert_eq!(reason, "fixture catalog is unavailable");
        }
        other => panic!("unexpected unavailable response: {other:?}"),
    }
    assert_eq!(
        store
            .provider_models(cache_key.clone().into())
            .await
            .expect("cache after unavailable")
            .expect("cache remains"),
        before_unavailable
    );
    assert_eq!(store.management_revision().await.expect("revision"), 3);
    let failed_view = management.read().expect("failure snapshot");
    let failed_provider = failed_view
        .providers
        .iter()
        .find(|summary| summary.provider == OPENAI_OAUTH_PROVIDER_NAME)
        .expect("provider");
    assert!(
        matches!(&failed_provider.inventory, haider_rpc::ModelInventoryWire::Stale { reason, .. } if reason == "fixture catalog is unavailable")
    );

    let (sink, mut panic_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: Some(fallback_alias.clone()),
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models-panic"),
                sink,
            }),
        })
        .await
        .expect("panic refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("panic discovery started");
    discoverer.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, panic_frames.recv())
            .await
            .expect("panic response deadline")
            .expect("panic response"),
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    retryable: true,
                    data: None,
                    ..
                },
            ..
        } if code == ERROR_CODE_PROVIDER_ERROR
    ));

    let (sink, mut recovered_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: Some(fallback_alias.clone()),
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models-after-panic"),
                sink,
            }),
        })
        .await
        .expect("post-panic refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("post-panic discovery started");
    discoverer.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, recovered_frames.recv())
            .await
            .expect("post-panic response deadline")
            .expect("post-panic response"),
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { revision: 4, .. },
            ..
        }
    ));

    let (sink, mut draining_frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RefreshProviderModels {
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            account_alias: Some(fallback_alias.clone()),
            completed: ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("refresh-models-during-drain"),
                sink,
            }),
        })
        .await
        .expect("draining refresh handoff");
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("draining discovery started");
    let mut shutdown = tokio::spawn(async move {
        actor.shutdown().await;
        actor
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut shutdown)
            .await
            .is_err(),
        "graceful shutdown must wait for the accepted discovery"
    );
    discoverer.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, draining_frames.recv())
            .await
            .expect("draining response deadline")
            .expect("draining response"),
        WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { revision: 4, .. },
            ..
        }
    ));
    let _actor = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, shutdown)
        .await
        .expect("graceful actor shutdown deadline")
        .expect("graceful actor shutdown");
    assert!(broker.shutdown().await);
    store.close().await.expect("close");
}

/// Release evidence, never the merge gate (§6.2): the PACKAGED default
/// model ID must validate a real key through the production
/// `AnthropicValidator` (the same audited one-token Messages path `/login`
/// uses). Run manually: `HAIDER_ANTHROPIC_API_KEY=... cargo test -p
/// haider-daemon --lib live_smoke -- --ignored`.
#[tokio::test]
#[ignore = "live Anthropic API smoke; requires HAIDER_ANTHROPIC_API_KEY"]
async fn live_smoke_packaged_default_model_validates_a_real_key() {
    let key = std::env::var("HAIDER_ANTHROPIC_API_KEY")
        .unwrap_or_else(|_| panic!("HAIDER_ANTHROPIC_API_KEY must be set for the live smoke"));
    let identity = AnthropicValidator
        .validate(
            "anthropic",
            haider_client::PACKAGED_DEFAULT_MODEL,
            key.trim().as_bytes(),
            None,
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "packaged default model {} failed live validation: {:?} {}",
                haider_client::PACKAGED_DEFAULT_MODEL,
                error.kind,
                error.message
            )
        });
    assert!(!identity.identity.is_empty());
}

async fn send_oauth_import(
    commands: &mpsc::Sender<AccountCommand>,
    sink: Arc<dyn FrameSink>,
    command_id: &str,
    source: &str,
) {
    commands
        .send(AccountCommand::ImportOAuth(Box::new(OAuthImportJob {
            command_id: command_id.to_owned(),
            source: source.to_owned(),
            route: LoginRoute {
                request_id: RequestId::new(format!("{command_id}-request")),
                sink,
            },
        })))
        .await
        .expect("send OAuth import");
}

async fn import_codex_for_heal(actor: &AccountActorHandle) -> CredentialDescriptor {
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "import-codex-before-heal", "codex").await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("initial Codex import deadline")
        .expect("initial Codex import response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountOAuthImport { descriptor, .. },
            ..
        } => descriptor,
        other => panic!("unexpected initial Codex import response: {other:?}"),
    }
}

async fn import_claude_for_heal(actor: &AccountActorHandle) -> CredentialDescriptor {
    let (sink, mut frames) = channel_sink();
    send_oauth_import(
        &actor.commands(),
        sink,
        "import-claude-before-heal",
        "claude-code",
    )
    .await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("initial Claude import deadline")
        .expect("initial Claude import response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountOAuthImport { descriptor, .. },
            ..
        } => descriptor,
        other => panic!("unexpected initial Claude import response: {other:?}"),
    }
}

async fn claude_subscription_import_is_policy_blocked(actor: &AccountActorHandle) -> bool {
    let (sink, mut frames) = channel_sink();
    send_oauth_import(
        &actor.commands(),
        sink,
        "assert-claude-import-policy",
        "claude-code",
    )
    .await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("Claude policy response deadline")
        .expect("Claude policy response")
    {
        WireFrame::Response {
            body: ResponseBody::Error { code, message, .. },
            ..
        } => {
            assert_eq!(code, haider_rpc::ERROR_CODE_PROVIDER_ERROR);
            assert_eq!(
                message,
                "Claude Code subscription credentials remain owned by the official client"
            );
        }
        other => panic!("Claude subscription import must be policy-blocked: {other:?}"),
    }
    true
}

/// Ages the STORED bundle past its expiry WITHOUT marking the account:
/// the natural-expiry precondition (snapshot Current), where the refresh
/// fallback stays legal (W5g-8 safety split: a snapshot-EXPIRED mark may
/// record an UNCERTAIN refresh, and under it the rotating token is never
/// replayed).
fn age_import_bundle(vault: &MemoryVault, descriptor: &CredentialDescriptor) {
    set_import_bundle_expiry(vault, descriptor, 1_600_000_000_000);
}

fn set_import_bundle_expiry(
    vault: &MemoryVault,
    descriptor: &CredentialDescriptor,
    expires_at_unix_ms: u64,
) {
    let stored = vault.resolve(&descriptor.alias).expect("imported bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode imported bundle");
    let mut aged = haider_accounts::OAuthTokenBundleV1::new(
        bundle.provider_id.clone(),
        bundle.issuer.clone(),
        bundle.audience.clone(),
        bundle.resource.clone(),
        bundle.token_type.clone(),
        zeroize::Zeroizing::new(bundle.access_token().to_vec()),
        bundle
            .refresh_token()
            .map(|token| zeroize::Zeroizing::new(token.to_vec())),
        expires_at_unix_ms,
        bundle.refresh_expires_at_unix_ms,
        bundle.granted_scopes.clone(),
        bundle.identity.clone(),
        bundle.generation,
    )
    .expect("aged bundle");
    if let Some(identity) = bundle.account_identity.clone() {
        aged = aged.with_account_identity(identity);
    }
    if let Some(fingerprint) = bundle.import_source_access_fingerprint() {
        aged = aged.with_import_source_access_fingerprint(fingerprint);
    }
    vault
        .put(
            &descriptor.alias,
            &aged.encode().expect("encode aged bundle"),
        )
        .expect("store aged bundle");
}

async fn mark_import_expired(
    actor: &AccountActorHandle,
    vault: &MemoryVault,
    refresh_fences: &RefreshFenceRegistry,
    descriptor: &CredentialDescriptor,
) {
    let stored = vault.resolve(&descriptor.alias).expect("imported bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode imported bundle");
    let (completed, result) = tokio::sync::oneshot::channel();
    actor
        .commands()
        .send(AccountCommand::ExpireOAuthRefresh {
            descriptor: descriptor.clone(),
            expected: OAuthRefreshFence {
                fence_epoch: refresh_fences.current(&descriptor.alias),
                generation: bundle.generation,
                issuer: bundle.issuer,
                audience: bundle.audience,
                resource: bundle.resource,
                subject_hash: bundle.identity.subject_hash,
            },
            completed,
        })
        .await
        .expect("mark imported credential expired");
    assert!(
        result
            .await
            .expect("expiration response")
            .expect("expiration")
    );
}

pub(super) fn openai_import_test_bundle(
    access_token: &[u8],
    refresh_token: &[u8],
    generation: u64,
) -> haider_accounts::OAuthTokenBundleV1 {
    haider_accounts::OAuthTokenBundleV1::new(
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        "https://auth.openai.com".into(),
        "app_EMoamEEZ73f0CkXaXp7hrann".into(),
        None,
        "Bearer".into(),
        Zeroizing::new(access_token.to_vec()),
        Some(Zeroizing::new(refresh_token.to_vec())),
        u64::MAX - 1,
        None,
        ["openid", "profile", "email", "offline_access"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        haider_accounts::OAuthIdentityV1 {
            subject_hash: blake3::hash(b"fake-account-1").to_hex().to_string(),
            display_identity: "fake-account-1".into(),
        },
        generation,
    )
    .expect("OpenAI import test bundle")
}

fn start_file_owned_claude_refresh_actor(
    snapshot: &AccountsSnapshot,
    vault: Arc<dyn Vault>,
) -> mpsc::Sender<AccountCommand> {
    let (sender, mut receiver) = mpsc::channel(8);
    let snapshot = Arc::clone(snapshot);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                AccountCommand::BeginOAuthImportHeal { completed, .. } => {
                    let _ = completed.send(Ok(OAuthImportHealResult::RefreshFallback {
                        source: "claude-code".to_owned(),
                    }));
                }
                AccountCommand::BeginOAuthRefresh {
                    descriptor,
                    completed,
                    ..
                } => {
                    if let Ok(mut descriptors) = snapshot.lock()
                        && let Some(current) = descriptors
                            .iter_mut()
                            .find(|current| current.alias == descriptor.alias)
                    {
                        current.status = CredentialStatus::Expired;
                    }
                    let _ = completed.send(Ok(true));
                }
                AccountCommand::ApplyOAuthRefresh {
                    descriptor,
                    encoded_bundle,
                    completed,
                    ..
                } => {
                    let result = vault
                        .put(&descriptor.alias, &encoded_bundle)
                        .map_err(|_| RefreshApplyError::Persist)
                        .and_then(|()| {
                            snapshot
                                .lock()
                                .map_err(|_| RefreshApplyError::Persist)
                                .and_then(|mut descriptors| {
                                    let current = descriptors
                                        .iter_mut()
                                        .find(|current| current.alias == descriptor.alias)
                                        .ok_or(RefreshApplyError::Stale)?;
                                    current.status = descriptor.status.clone();
                                    Ok(())
                                })
                        });
                    let _ = completed.send(result);
                }
                _ => {}
            }
        }
    });
    sender
}

/// LAW (a) + (b): an expired Claude Code snapshot is replaced from the live
/// owner store, reactivated, and returned without spending the superseded
/// snapshot refresh token at Anthropic's token endpoint.
///
/// MUTATION CHECK: force `handle_oauth_import_heal` to return
/// `RefreshFallback` while `claude_native_owner` is true. Expected runtime
/// failure: the returned access token is the fake grant token and the endpoint
/// call count changes from zero to one.
#[tokio::test(flavor = "current_thread")]
async fn expired_claude_snapshot_reads_through_live_owner_without_refresh_grant() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let native = Arc::new(StubAccountClaudeNative::with_bytes(CLAUDE_IMPORT_FIXTURE));
    let exchange = Arc::new(CountingAnthropicRefreshExchange::new());
    let native_service: Arc<dyn ClaudeNativeCredentialStore> = native.clone();
    let exchange_service: Arc<dyn OAuthRefreshExchange> = exchange.clone();
    let (mut actor, broker, snapshot, _refresh_fences) =
        start_oauth_import_heal_test_actor_with_native(
            &store,
            Arc::clone(&vault),
            anthropic_import_refresh_catalog("http://127.0.0.1:1/token"),
            native_service,
            Some(exchange_service),
        );
    if claude_subscription_import_is_policy_blocked(&actor).await {
        assert!(
            native.events().is_empty(),
            "policy refusal must not read Keychain"
        );
        assert_eq!(exchange.calls(), 0);
        assert!(snapshot.lock().expect("snapshot").is_empty());
        assert!(broker.shutdown().await);
        actor.shutdown().await;
        store.close().await.expect("close");
        return;
    }
    let descriptor = import_claude_for_heal(&actor).await;
    assert_eq!(native.events(), [ClaudeNativeReadEvent::Significant]);
    assert!(descriptor.identity.ends_with("Linked to Claude Code"));
    native.replace(CLAUDE_READ_THROUGH_FIXTURE);
    age_import_bundle(vault.as_ref(), &descriptor);

    let access = broker
        .resolve(&descriptor)
        .await
        .expect("live Claude owner store re-adopts the account");
    assert_eq!(
        exchange.calls(),
        0,
        "the rotated snapshot grant is never sent"
    );
    assert_eq!(access.expose_secret(), b"fake-claude-live-access-token-2");
    assert!(
        native.reads() >= 2,
        "initial import plus expiry read-through"
    );
    let stored = vault
        .resolve(&descriptor.alias)
        .and_then(|stored| haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()))
        .expect("read-through bundle persisted");
    assert_eq!(stored.generation, 2);
    assert_eq!(stored.access_token(), b"fake-claude-live-access-token-2");
    assert_eq!(
        stored.refresh_token(),
        Some(b"fake-claude-live-refresh-token-2".as_slice())
    );
    {
        let current = snapshot.lock().expect("snapshot after read-through");
        assert_eq!(current[0].status, CredentialStatus::Ok);
        assert!(current[0].active);
    }

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// LAW D2/D3: an unreachable owner store does not poison a still-valid
/// snapshot. Once the same cached token truly expires, the row receives the
/// typed locked remedy. An explicit refresh after the store recovers retries
/// the seam, auto-re-adopts, and returns the row to active/Ok without a
/// manual import action.
#[tokio::test(flavor = "current_thread")]
async fn locked_store_waits_for_cached_expiry_then_significant_refresh_self_heals() {
    let fixture_home = test_store_dir();
    let missing_file = fixture_home.path().join("missing-claude-credentials.json");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::locked_store_waits_for_cached_expiry_then_significant_refresh_self_heals",
        &[
            ("HOME", fixture_home.path()),
            ("HAIDER_CLAUDE_CREDS_PATH", &missing_file),
        ],
    ) {
        return;
    }
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let native = Arc::new(StubAccountClaudeNative::with_bytes(CLAUDE_IMPORT_FIXTURE));
    let native_service: Arc<dyn ClaudeNativeCredentialStore> = native.clone();
    let (mut actor, broker, snapshot, _refresh_fences) =
        start_oauth_import_heal_test_actor_with_native(
            &store,
            Arc::clone(&vault),
            anthropic_import_refresh_catalog("http://127.0.0.1:1/token"),
            native_service,
            None,
        );
    if claude_subscription_import_is_policy_blocked(&actor).await {
        assert!(
            native.events().is_empty(),
            "policy refusal must not read Keychain"
        );
        assert!(snapshot.lock().expect("snapshot").is_empty());
        assert!(broker.shutdown().await);
        actor.shutdown().await;
        store.close().await.expect("close");
        return;
    }
    let descriptor = import_claude_for_heal(&actor).await;

    set_import_bundle_expiry(
        vault.as_ref(),
        &descriptor,
        unix_ms_after(Duration::from_secs(5)),
    );
    native.fail(ClaudeNativeCredentialFailure::Locked);
    let cached = broker
        .resolve(&descriptor)
        .await
        .expect("valid cached token survives the locked owner store");
    assert_eq!(cached.expose_secret(), b"fake-claude-access-token-1");
    assert_eq!(
        snapshot.lock().expect("valid snapshot")[0].status,
        CredentialStatus::Ok,
        "store failures are not surfaced while cached access is usable"
    );
    let reads_after_failure = native.reads();

    age_import_bundle(vault.as_ref(), &descriptor);
    let error = broker
        .resolve(&descriptor)
        .await
        .expect_err("expired cache cannot hide a locked owner store");
    assert_eq!(error.code, ErrorCode::CredentialMissing);
    assert_eq!(
        native.reads(),
        reads_after_failure,
        "the expired resolution is served by the boot cooldown"
    );
    let retry = broker
        .resolve(&descriptor)
        .await
        .expect_err("cooldown keeps a repeated expired resolution graceful");
    assert_eq!(retry.code, ErrorCode::CredentialMissing);
    assert_eq!(
        native.reads(),
        reads_after_failure,
        "ordinary retry is served by the boot cooldown"
    );
    assert_eq!(
        snapshot.lock().expect("attention snapshot")[0].status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::KeychainLocked,
        }
    );

    native.replace(CLAUDE_READ_THROUGH_FIXTURE);
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::DeviceCandidates {
            discovery_disabled: false,
            completed: LoginRoute {
                request_id: RequestId::new("refresh-after-unlock"),
                sink,
            },
        })
        .await
        .expect("explicit discovery refresh");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("refresh deadline")
            .expect("refresh response"),
        WireFrame::Response {
            body: ResponseBody::AccountDeviceCandidates { .. },
            ..
        }
    ));
    let current = snapshot.lock().expect("unchanged snapshot")[0].clone();
    assert_eq!(
        current.status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::KeychainLocked,
        },
        "metadata discovery is read-only; explicit import performs recovery"
    );
    assert!(current.active);
    let stored = vault
        .resolve(&descriptor.alias)
        .and_then(|secret| haider_accounts::OAuthTokenBundleV1::decode(secret.expose_secret()))
        .expect("cached snapshot remains persisted");
    assert_eq!(stored.access_token(), b"fake-claude-access-token-1");

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// Device discovery remains read-only even when it can see a healed owner
/// store. Explicit import is the only operation allowed to copy credentials.
#[tokio::test(flavor = "current_thread")]
async fn success_after_denied_discovery_still_requires_explicit_import() {
    let fixture_home = test_store_dir();
    let missing_file = fixture_home.path().join("missing-claude-credentials.json");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::success_after_denied_discovery_still_requires_explicit_import",
        &[
            ("HOME", fixture_home.path()),
            ("HAIDER_CLAUDE_CREDS_PATH", &missing_file),
        ],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let native = Arc::new(StubAccountClaudeNative::with_bytes(CLAUDE_IMPORT_FIXTURE));
    let native_service: Arc<dyn ClaudeNativeCredentialStore> = native.clone();
    let (mut actor, broker, snapshot, _refresh_fences) =
        start_oauth_import_heal_test_actor_with_native(
            &store,
            Arc::clone(&vault),
            anthropic_import_refresh_catalog("http://127.0.0.1:1/token"),
            native_service,
            None,
        );
    if claude_subscription_import_is_policy_blocked(&actor).await {
        assert!(
            native.events().is_empty(),
            "policy refusal must not read Keychain"
        );
        assert!(snapshot.lock().expect("snapshot").is_empty());
        assert!(broker.shutdown().await);
        actor.shutdown().await;
        store.close().await.expect("close");
        return;
    }
    let descriptor = import_claude_for_heal(&actor).await;
    age_import_bundle(vault.as_ref(), &descriptor);
    native.fail(ClaudeNativeCredentialFailure::Denied);

    let error = broker
        .resolve(&descriptor)
        .await
        .expect_err("denied live owner cannot replace an expired snapshot");
    assert_eq!(error.code, ErrorCode::CredentialMissing);
    assert_eq!(
        snapshot.lock().expect("denied snapshot")[0].status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::KeychainDenied,
        }
    );

    let reads_before_recovery = native.reads();
    native.replace(CLAUDE_READ_THROUGH_FIXTURE);
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::DeviceCandidates {
            discovery_disabled: false,
            completed: LoginRoute {
                request_id: RequestId::new("refresh-after-reallow"),
                sink,
            },
        })
        .await
        .expect("explicit discovery refresh");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("refresh deadline")
            .expect("refresh response"),
        WireFrame::Response {
            body: ResponseBody::AccountDeviceCandidates { .. },
            ..
        }
    ));
    assert_eq!(
        native.reads(),
        reads_before_recovery + 1,
        "the successful discovery performs exactly one metadata read"
    );
    let current = snapshot.lock().expect("unchanged snapshot")[0].clone();
    assert_eq!(
        current.status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::KeychainDenied,
        }
    );
    assert!(current.active);

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// LAW D5: even if the live owner returns the same token bytes, a successful
/// read-through rewrites Haider's FileVault snapshot with the owner's fresh
/// expiry. The degraded path therefore always holds the newest complete copy.
#[tokio::test(flavor = "current_thread")]
async fn successful_unchanged_owner_read_persists_fresh_snapshot() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let native = Arc::new(StubAccountClaudeNative::with_bytes(CLAUDE_IMPORT_FIXTURE));
    let native_service: Arc<dyn ClaudeNativeCredentialStore> = native.clone();
    let (mut actor, broker, snapshot, _refresh_fences) =
        start_oauth_import_heal_test_actor_with_native(
            &store,
            Arc::clone(&vault),
            anthropic_import_refresh_catalog("http://127.0.0.1:1/token"),
            native_service,
            None,
        );
    if claude_subscription_import_is_policy_blocked(&actor).await {
        assert!(
            native.events().is_empty(),
            "policy refusal must not read Keychain"
        );
        assert!(snapshot.lock().expect("snapshot").is_empty());
        assert!(broker.shutdown().await);
        actor.shutdown().await;
        store.close().await.expect("close");
        return;
    }
    let descriptor = import_claude_for_heal(&actor).await;
    set_import_bundle_expiry(
        vault.as_ref(),
        &descriptor,
        unix_ms_after(Duration::from_secs(5)),
    );

    let access = broker
        .resolve(&descriptor)
        .await
        .expect("unchanged live owner remains usable");
    assert_eq!(access.expose_secret(), b"fake-claude-access-token-1");
    let stored = vault
        .resolve(&descriptor.alias)
        .and_then(|secret| haider_accounts::OAuthTokenBundleV1::decode(secret.expose_secret()))
        .expect("fresh owner snapshot persisted");
    assert_eq!(stored.expires_at_unix_ms, 4_102_444_800_123);
    assert_eq!(
        stored.generation, 1,
        "unchanged bytes do not mint a revision"
    );
    assert_eq!(
        snapshot.lock().expect("snapshot")[0].status,
        CredentialStatus::Ok
    );

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// LAW (d): without a live native owner store, a file-only Claude credential
/// remains independently refreshable and persists the rotated grant.
///
/// MUTATION CHECK: forbid every Claude refresh fallback, even when the native
/// seam returns `None`. Expected runtime failure: resolution returns the
/// re-import remedy and the endpoint call count remains zero instead of one.
#[tokio::test(flavor = "current_thread")]
async fn file_only_claude_import_uses_independent_refresh_grant_fallback() {
    let vault = Arc::new(MemoryVault::new());
    let native = Arc::new(StubAccountClaudeNative::unavailable());
    let exchange = Arc::new(CountingAnthropicRefreshExchange::new());
    assert!(matches!(
        load_claude_native_import_material(2, native.as_ref(), ClaudeNativeReadEvent::Significant,),
        Err(ClaudeNativeImportError::Access(
            ClaudeNativeCredentialFailure::Missing
        ))
    ));
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(ANTHROPIC_OAUTH_PROVIDER_NAME),
        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "Claude Max subscription · independently imported".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        "https://claude.ai".to_owned(),
        crate::oauth::CLAUDE_DEFAULT_CLIENT_ID.to_owned(),
        None,
        "Bearer".to_owned(),
        Zeroizing::new(b"fake-file-only-claude-access".to_vec()),
        Some(Zeroizing::new(b"fake-claude-refresh-token-1".to_vec())),
        1_600_000_000_000,
        None,
        vec!["user:inference".to_owned()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "fake-file-only-claude-subject".to_owned(),
            display_identity: descriptor.identity.clone(),
        },
        1,
    )
    .expect("file-only Claude bundle");
    vault
        .put(
            &descriptor.alias,
            &bundle.encode().expect("encode file-only bundle"),
        )
        .expect("seed file-only bundle");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let commands =
        start_file_owned_claude_refresh_actor(&snapshot, Arc::clone(&vault) as Arc<dyn Vault>);
    let exchange_service: Arc<dyn OAuthRefreshExchange> = exchange.clone();
    let broker = CredentialBroker::new(
        Arc::clone(&vault) as Arc<dyn Vault>,
        anthropic_import_refresh_catalog("http://127.0.0.1:1/token"),
        Arc::clone(&snapshot),
        commands,
    )
    .and_then(|broker| broker.with_refresh_exchange(exchange_service))
    .expect("file-owned Claude broker");

    let error = broker
        .resolve(&descriptor)
        .await
        .expect_err("Claude Code remains the sole refresh owner");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(exchange.calls(), 0);
    assert!(exchange.refresh_token_fingerprints().is_empty());

    assert!(broker.shutdown().await);
}

/// MUTATION CHECK: restore the marked-expired short-circuit in
/// `CredentialBroker::resolve`. Expected runtime failure: resolution returns
/// `expired_or_replaced`, so the fresher source is neither receipt-committed
/// nor returned.
#[tokio::test(flavor = "current_thread")]
async fn marked_expired_import_commits_a_fresher_source_and_resolves_it() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write stale Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::marked_expired_import_commits_a_fresher_source_and_resolves_it",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let source_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, broker, snapshot, refresh_fences) = start_oauth_import_heal_test_actor(
        &store,
        Arc::clone(&vault),
        import_refresh_catalog("http://127.0.0.1:1/token"),
    );
    let descriptor = import_codex_for_heal(&actor).await;
    mark_import_expired(&actor, vault.as_ref(), &refresh_fences, &descriptor).await;
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_2).expect("write fresh Codex fixture");
    reset_oauth_import_read_count();

    let access = broker
        .resolve(&descriptor)
        .await
        .expect("fresher source self-heals");
    assert_eq!(access.expose_secret(), b"fake-access-token-2");
    assert_eq!(oauth_import_read_count(), 1);
    let stored = vault.resolve(&descriptor.alias).expect("healed bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode healed bundle");
    assert_eq!(bundle.generation, 2);
    assert_eq!(bundle.access_token(), b"fake-access-token-2");
    let receipts = store.account_add_receipts().await.expect("import receipts");
    assert_eq!(receipts.len(), 2);
    assert!(receipts.iter().any(|receipt| {
        receipt.command_id.starts_with("oauth-heal-") && receipt.state == "committed"
    }));
    assert!(snapshot.lock().expect("snapshot")[0].status == CredentialStatus::Ok);
    let healed = snapshot.lock().expect("snapshot")[0].clone();
    assert!(
        healed.incarnation > descriptor.incarnation,
        "an identity-poor import healed from different source bytes needs a new incarnation"
    );
    assert_ne!(
        ProviderModelCacheKey::for_account(&descriptor.provider, &healed),
        ProviderModelCacheKey::for_account(&descriptor.provider, &descriptor),
        "the healed account must not read the previous account catalog"
    );

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: drop the own-refresh fallback after a same-token source
/// read, fail to carry the import-source fingerprint through rotation, or
/// treat the unchanged auth.json predecessor as fresher on the next due
/// boundary, or erase import provenance when an actor observes that a winner
/// already advanced the vault. Expected RUNTIME failure: resolution
/// fails/returns generation one's access, a stale contender receives
/// `NotImported`, the second endpoint call is absent, or its refresh-token
/// fingerprint is generation one instead of the durable rotated token.
#[tokio::test(flavor = "current_thread")]
async fn expired_imported_bundle_refreshes_instead_of_terminal_exit70() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write stale Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::expired_imported_bundle_refreshes_instead_of_terminal_exit70",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let server = ImportRefreshServer::start(ImportRefreshMode::Success).await;
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, broker, snapshot, refresh_fences) =
        start_oauth_import_heal_test_actor(&store, Arc::clone(&vault), server.catalog());
    let descriptor = import_codex_for_heal(&actor).await;
    let observed_generation_one = vault
        .resolve(&descriptor.alias)
        .expect("generation-one import");
    let observed_generation_one =
        haider_accounts::OAuthTokenBundleV1::decode(observed_generation_one.expose_secret())
            .expect("observed generation-one import");
    age_import_bundle(vault.as_ref(), &descriptor);
    reset_oauth_import_read_count();

    let resolved = broker.resolve(&descriptor).await;
    if let Err(error) = resolved {
        assert_eq!(error.code, ErrorCode::Unauthorized);
        assert_eq!(oauth_import_read_count(), 1);
        assert_eq!(server.calls(), 0, "Haider must not rotate a Codex token");
        let stored = vault
            .resolve(&descriptor.alias)
            .and_then(|stored| haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()))
            .expect("unchanged imported snapshot");
        assert_eq!(stored.generation, 1);
        assert_eq!(
            stored.refresh_token(),
            Some(b"fake-refresh-token-1".as_slice())
        );
        assert!(broker.shutdown().await);
        actor.shutdown().await;
        store.close().await.expect("close");
        return;
    }
    let access = resolved.expect("legacy imported refresh path");
    assert_eq!(access.expose_secret(), b"fake-refreshed-access-token");
    assert_eq!(oauth_import_read_count(), 1);
    assert_eq!(server.calls(), 1);
    let stored = vault.resolve(&descriptor.alias).expect("refreshed bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode refreshed bundle");
    assert_eq!(bundle.generation, 2);
    assert_eq!(
        bundle.import_source_access_fingerprint(),
        Some(*blake3::hash(b"fake-access-token-1").as_bytes())
    );
    assert_eq!(
        bundle.refresh_token(),
        Some(b"fake-rotated-refresh-token".as_slice())
    );
    assert!(snapshot.lock().expect("snapshot")[0].status == CredentialStatus::Ok);

    // Model the actor-mailbox race directly: a contender read generation one
    // before the winner refreshed, but the actor handles its provenance probe
    // only after generation two is durable. The receipt still proves this is
    // a Codex import, so the broker must be routed to serialized adoption.
    let (completed, result) = tokio::sync::oneshot::channel();
    actor
        .commands()
        .send(AccountCommand::BeginOAuthImportHeal {
            descriptor: descriptor.clone(),
            expected: OAuthRefreshFence {
                fence_epoch: refresh_fences.current(&descriptor.alias),
                generation: observed_generation_one.generation,
                issuer: observed_generation_one.issuer,
                audience: observed_generation_one.audience,
                resource: observed_generation_one.resource,
                subject_hash: observed_generation_one.identity.subject_hash,
            },
            completed,
        })
        .await
        .expect("send stale contender provenance probe");
    assert!(matches!(
        result.await.expect("stale contender completion").expect("probe"),
        OAuthImportHealResult::RefreshFallback { source } if source == "codex"
    ));

    // auth.json intentionally remains generation one. The next lifecycle
    // refresh must recognize it as the already-imported predecessor and use
    // durable R2, never commit/replay A1/R1 over generation two.
    age_import_bundle(vault.as_ref(), &descriptor);
    let access = broker
        .resolve(&descriptor)
        .await
        .expect("stale predecessor cannot roll back rotation");
    assert_eq!(access.expose_secret(), b"fake-refreshed-access-token");
    assert_eq!(oauth_import_read_count(), 2);
    assert_eq!(server.calls(), 2);
    assert_eq!(
        server.refresh_token_fingerprints(),
        [
            *blake3::hash(b"fake-refresh-token-1").as_bytes(),
            *blake3::hash(b"fake-rotated-refresh-token").as_bytes(),
        ]
    );
    let stored = vault
        .resolve(&descriptor.alias)
        .and_then(|stored| haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()))
        .expect("second durable imported refresh");
    assert_eq!(stored.generation, 3);
    assert_eq!(
        stored.import_source_access_fingerprint(),
        Some(*blake3::hash(b"fake-access-token-1").as_bytes())
    );
    assert_eq!(
        stored.refresh_token(),
        Some(b"fake-rotated-refresh-token".as_slice())
    );

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: restore the generic refresh failure after both healing
/// paths lose. Expected runtime failure: the exact named recovery taxonomy
/// below becomes `OAuth refresh permanently failed`/`provider_error`.
#[tokio::test(flavor = "current_thread")]
async fn failed_import_healing_names_the_import_recovery_command() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write stale Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::failed_import_healing_names_the_import_recovery_command",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let server = ImportRefreshServer::start(ImportRefreshMode::InvalidGrant).await;
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, broker, _snapshot, refresh_fences) =
        start_oauth_import_heal_test_actor(&store, Arc::clone(&vault), server.catalog());
    let descriptor = import_codex_for_heal(&actor).await;
    mark_import_expired(&actor, vault.as_ref(), &refresh_fences, &descriptor).await;
    reset_oauth_import_read_count();

    let error = broker
        .resolve(&descriptor)
        .await
        .expect_err("both import healing paths lose");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(
        error.message,
        "credential expired — re-run `haider account import codex --confirm` or sign in again"
    );
    assert_eq!(oauth_import_read_count(), 1);
    // The MARK may record an UNCERTAIN refresh (forced shutdown
    // mid-exchange): the rotating token is never replayed under it, so
    // the endpoint is never touched (W5g-8 safety split).
    assert_eq!(server.calls(), 0);

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: remove the refresh-key flight around source-first healing.
/// Expected runtime failure: both concurrent resolves re-read the source and
/// call the gated token endpoint, taking both counters above one.
#[tokio::test(flavor = "current_thread")]
async fn concurrent_import_healing_reads_source_and_refreshes_once() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write stale Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::concurrent_import_healing_reads_source_and_refreshes_once",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let server = ImportRefreshServer::start(ImportRefreshMode::Success).await;
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, broker, _snapshot, refresh_fences) =
        start_oauth_import_heal_test_actor(&store, Arc::clone(&vault), server.catalog());
    let descriptor = import_codex_for_heal(&actor).await;
    let _ = &refresh_fences;
    age_import_bundle(vault.as_ref(), &descriptor);
    reset_oauth_import_read_count();

    let first = tokio::spawn({
        let broker = broker.clone();
        let descriptor = descriptor.clone();
        async move { broker.resolve(&descriptor).await }
    });
    let second = tokio::spawn({
        let broker = broker.clone();
        let descriptor = descriptor.clone();
        async move { broker.resolve(&descriptor).await }
    });
    for task in [first, second] {
        let error = task
            .await
            .expect("resolve joins")
            .expect_err("source-owned token cannot be rotated by Haider");
        assert_eq!(error.code, ErrorCode::Unauthorized);
    }
    assert_eq!(oauth_import_read_count(), 1);
    assert_eq!(server.calls(), 0);

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: let any historical import receipt prove source ownership.
/// Expected runtime failure: the old Codex receipt replaces the later
/// loopback-PKCE incarnation at `openai-oauth` instead of selecting
/// `openai-oauth-2`.
#[tokio::test]
async fn oauth_import_source_ownership_tracks_the_latest_alias_incarnation() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME);
    let descriptor = oauth_descriptor_for(
        OPENAI_OAUTH_PROVIDER_NAME,
        &alias,
        &openai_import_test_bundle(b"fake-access-token-1", b"fake-refresh-token-1", 1),
        true,
    );
    accounts.add(descriptor.clone()).expect("seed descriptor");

    let imported = OAuthImportIdentity {
        source: "codex".to_owned(),
        alias: alias.as_str().to_owned(),
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        candidate: None,
    };
    let imported_json = imported.canonical_json().expect("import coordinates");
    let imported_digest = blake3::hash(imported_json.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .account_add_claim_receipt("old-import".to_owned(), imported_digest, imported_json,)
            .await
            .expect("claim old import"),
        AccountAddClaim::Fresh
    );
    assert_eq!(
        store
            .finalize_account_add_receipt(
                "old-import".to_owned(),
                AccountAddReceiptResponse {
                    descriptor: descriptor.clone(),
                },
            )
            .await
            .expect("finalize old import"),
        1
    );

    let loopback = OAuthAddIdentity {
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        display_alias: alias.as_str().to_owned(),
        physical_alias: alias.as_str().to_owned(),
        auth_method: "oauth".to_owned(),
        recovery_target: None,
    };
    let loopback_json = loopback.canonical_json().expect("loopback coordinates");
    let loopback_digest = blake3::hash(loopback_json.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .account_add_claim_receipt("later-loopback".to_owned(), loopback_digest, loopback_json,)
            .await
            .expect("claim loopback add"),
        AccountAddClaim::Fresh
    );
    assert_eq!(
        store
            .finalize_account_add_receipt(
                "later-loopback".to_owned(),
                AccountAddReceiptResponse { descriptor },
            )
            .await
            .expect("finalize loopback add"),
        2
    );

    let selected = select_oauth_import_alias(
        &store,
        &accounts,
        "new-import",
        "codex",
        OPENAI_OAUTH_PROVIDER_NAME,
        OPENAI_OAUTH_PROVIDER_NAME,
    )
    .await
    .expect("select alias");
    assert_eq!(selected.as_str(), "openai-oauth-2");

    store.close().await.expect("close");
}

/// LAW A3: probe aliases are never considered source-owned import targets.
/// An explicit import may create the ordinary default row, but it can never
/// replace a `probeN-api` credential or inherit its receipt provenance.
#[tokio::test]
async fn explicit_import_alias_selection_never_reuses_probe_accounts() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let mut accounts = memory_accounts();
    let probe_alias = CredentialAlias::new("probe7-api");
    let probe = oauth_descriptor_for(
        OPENAI_OAUTH_PROVIDER_NAME,
        &probe_alias,
        &openai_import_test_bundle(b"probe-access", b"probe-refresh", 1),
        true,
    );
    accounts.add(probe.clone()).expect("seed probe account");
    let identity = OAuthImportIdentity {
        source: "codex".to_owned(),
        alias: probe_alias.as_str().to_owned(),
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        candidate: None,
    };
    let request_json = identity.canonical_json().expect("probe coordinates");
    let digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .account_add_claim_receipt("probe-import".to_owned(), digest, request_json)
            .await
            .expect("claim probe receipt"),
        AccountAddClaim::Fresh
    );
    store
        .finalize_account_add_receipt(
            "probe-import".to_owned(),
            AccountAddReceiptResponse { descriptor: probe },
        )
        .await
        .expect("commit probe receipt");

    let selected = select_oauth_import_alias(
        &store,
        &accounts,
        "automatic-import",
        "codex",
        OPENAI_OAUTH_PROVIDER_NAME,
        OPENAI_OAUTH_PROVIDER_NAME,
    )
    .await
    .expect("select non-probe alias");
    assert_eq!(selected.as_str(), OPENAI_OAUTH_PROVIDER_NAME);
    assert!(!is_probe_account_alias(selected.as_str()));

    store.close().await.expect("close");
}

/// LAW (c): a live Claude owner credential remains discoverable beside an
/// existing same-provider account, and the device action re-adopts the
/// expired default alias in place as active/Ok.
///
/// MUTATION CHECK: filter discovery by existing provider, or remove the
/// expired-default reuse branch in `select_oauth_import_alias`. Expected
/// runtime failure: the candidate disappears or commits as
/// `anthropic-oauth-2` instead of healing `anthropic-oauth`.
#[tokio::test(flavor = "current_thread")]
async fn claude_device_candidate_resurfaces_and_re_adopts_existing_expired_account() {
    let fixture_home = test_store_dir();
    let missing_file = fixture_home.path().join("missing-claude-credentials.json");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::claude_device_candidate_resurfaces_and_re_adopts_existing_expired_account",
        &[
            ("HOME", fixture_home.path()),
            ("HAIDER_CLAUDE_CREDS_PATH", &missing_file),
        ],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let mut accounts = memory_accounts();
    let expired = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(ANTHROPIC_OAUTH_PROVIDER_NAME),
        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "expired Claude subscription".to_owned(),
        status: CredentialStatus::Expired,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    accounts.add(expired.clone()).expect("seed expired account");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![expired]));
    let mut providers = test_provider_registry();
    let management = ManagementSnapshot::new(
        0,
        accounts.list().to_vec(),
        providers.summaries(&provider_credential_ready_for_summary(&accounts)),
    );
    let native = Arc::new(StubAccountClaudeNative::with_bytes(
        CLAUDE_READ_THROUGH_FIXTURE,
    ));
    let candidate =
        crate::device_discovery::discover_device_candidates_with_native(false, native.as_ref())
            .into_iter()
            .find(|candidate| candidate.wire.provider == ANTHROPIC_OAUTH_PROVIDER_NAME);
    if candidate.is_none() {
        assert!(
            native.events().is_empty(),
            "strict discovery must not touch the native credential store"
        );
        assert_eq!(accounts.list().len(), 1);
        assert!(vault.list().expect("vault list").is_empty());
        store.close().await.expect("close");
        return;
    }
    let candidate = candidate.expect("legacy explicit native opt-in candidate");
    assert_eq!(candidate.wire.source_label, "Linked to Claude Code");

    let (sink, mut frames) = channel_sink();
    let mut catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(false);
    let native_service: Arc<dyn ClaudeNativeCredentialStore> = native;
    handle_device_import(
        &store,
        &mut accounts,
        Arc::clone(&vault) as Arc<dyn Vault>,
        &snapshot,
        Some(&management),
        &mut providers,
        &mut catalog_discoveries,
        &HashSet::new(),
        &RefreshFenceRegistry::default(),
        &HashSet::new(),
        Arc::new(UnreachableGcloud),
        native_service,
        DeviceImportJob {
            command_id: "re-adopt-claude-device".to_owned(),
            candidate: candidate.wire.candidate,
            discovery_disabled: false,
            route: LoginRoute {
                request_id: RequestId::new("re-adopt-claude-device-request"),
                sink,
            },
        },
    )
    .await;
    assert!(catalog_discoveries.is_empty());
    let descriptor = match frames.try_recv().expect("re-adopt response") {
        WireFrame::Response {
            body: ResponseBody::AccountImportDevice { descriptor, .. },
            ..
        } => descriptor,
        other => panic!("unexpected re-adopt response: {other:?}"),
    };
    assert_eq!(descriptor.alias.as_str(), ANTHROPIC_OAUTH_PROVIDER_NAME);
    assert_eq!(descriptor.status, CredentialStatus::Ok);
    assert!(descriptor.active);
    assert!(descriptor.identity.ends_with("Linked to Claude Code"));
    assert_eq!(accounts.list().len(), 1);
    assert_eq!(snapshot.lock().expect("snapshot")[0], descriptor);

    store.close().await.expect("close");
}

/// MUTATION CHECK: remove the expired-default repair branch in
/// `select_oauth_import_alias`. Expected runtime failure: the discovered
/// Claude credential is assigned `anthropic-oauth-2` instead of superseding
/// the unusable `anthropic-oauth` slot.
#[tokio::test]
async fn oauth_import_repairs_an_expired_default_alias_in_place() {
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new(ANTHROPIC_OAUTH_PROVIDER_NAME);
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias,
        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "expired Claude subscription".to_owned(),
        status: CredentialStatus::Expired,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    accounts
        .add(descriptor)
        .expect("seed expired Claude account");

    let selected = select_oauth_import_alias(
        &store,
        &accounts,
        "repair-expired-claude",
        "claude-code",
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        ANTHROPIC_OAUTH_PROVIDER_NAME,
    )
    .await
    .expect("select expired default alias");
    assert_eq!(selected.as_str(), ANTHROPIC_OAUTH_PROVIDER_NAME);

    store.close().await.expect("close");
}

/// MUTATION CHECK: stamp the Codex import with a non-sanctioned issuer or
/// serialize a token into its receipt. Expected runtime failure: the bundle
/// metadata or secret-free receipt assertions below fail after the command
/// has crossed the real actor/vault/revision seam.
#[tokio::test(flavor = "current_thread")]
async fn codex_import_commits_refreshable_bundle_and_secret_free_receipt() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::codex_import_commits_refreshable_bundle_and_secret_free_receipt",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let source_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );
    let source_before = std::fs::read(&source_path).expect("read source before import");

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "import-codex-1", "codex").await;
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("Codex import response deadline")
        .expect("Codex import response");
    let descriptor = match frame {
        WireFrame::Response {
            body:
                ResponseBody::AccountOAuthImport {
                    descriptor,
                    revision,
                },
            ..
        } => {
            assert_eq!(revision, 1);
            descriptor
        }
        other => panic!("unexpected Codex import response: {other:?}"),
    };
    assert_eq!(descriptor.alias.as_str(), OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(descriptor.provider, OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(descriptor.identity, "fake-account-1 · Codex");
    assert!(descriptor.created_at_ms.is_some());
    assert!(descriptor.active);
    {
        let current = snapshot.lock().expect("snapshot");
        assert_eq!(current.len(), 1);
        assert_eq!(current[0], descriptor);
    }
    assert_eq!(management.read().expect("management").revision, 1);

    let stored = vault
        .resolve(&CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME))
        .expect("stored Codex bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode Codex bundle");
    assert_eq!(bundle.provider_id, OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(bundle.issuer, "https://auth.openai.com");
    assert_eq!(bundle.audience, "app_EMoamEEZ73f0CkXaXp7hrann");
    assert!(bundle.token_type.eq_ignore_ascii_case("bearer"));
    assert_eq!(bundle.access_token(), b"fake-access-token-1");
    assert_eq!(
        bundle.refresh_token(),
        Some(b"fake-refresh-token-1".as_slice())
    );
    assert_eq!(bundle.generation, 1);
    assert_eq!(
        bundle.import_source_access_fingerprint(),
        Some(*blake3::hash(b"fake-access-token-1").as_bytes())
    );
    assert!(
        bundle.refresh_on_first_use(),
        "fallback refresh marker was not retained in the vault bundle"
    );
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock after epoch")
        .as_millis();
    let now_ms = u64::try_from(now_ms).expect("test clock fits u64 milliseconds");
    assert!(
        bundle.expires_at_unix_ms >= now_ms.saturating_add(13 * 60 * 1000)
            && bundle.expires_at_unix_ms <= now_ms.saturating_add(16 * 60 * 1000),
        "non-JWT fake token did not receive the short refresh-on-first-use fallback"
    );
    assert!(
        ["openid", "profile", "email", "offline_access"]
            .into_iter()
            .all(|scope| bundle.granted_scopes.iter().any(|granted| granted == scope))
    );

    let receipts = store.account_add_receipts().await.expect("import receipts");
    let receipt = receipts
        .iter()
        .find(|row| row.command_id == "import-codex-1")
        .expect("Codex receipt");
    assert_eq!(
        receipt.request_json,
        r#"{"source":"codex","alias":"openai-oauth","provider":"openai-oauth"}"#
    );
    let durable = format!(
        "{}{}",
        receipt.request_json,
        receipt.response_json.as_deref().unwrap_or_default()
    );
    for secret in [
        "fake-access-token-1",
        "fake-refresh-token-1",
        "fake-id-token-1",
    ] {
        assert!(!durable.contains(secret), "receipt leaked {secret}");
    }
    assert_eq!(
        std::fs::read(&source_path).expect("read source after import"),
        source_before,
        "import must copy without modifying the Codex credential store"
    );

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: ignore Claude Code's `expiresAt` and stamp a fallback.
/// Expected runtime failure: the decoded bundle expiry differs from the
/// exact millisecond value in the daemon-read fixture.
#[tokio::test(flavor = "current_thread")]
async fn claude_code_import_honors_expiry_and_anthropic_registration() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("claude-credentials.json");
    std::fs::write(&source_path, CLAUDE_IMPORT_FIXTURE).expect("write Claude fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::claude_code_import_honors_expiry_and_anthropic_registration",
        &[("HAIDER_CLAUDE_CREDS_PATH", &source_path)],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "import-claude-1", "claude-code").await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("Claude import response deadline")
        .expect("Claude import response")
    {
        WireFrame::Response {
            body: ResponseBody::Error { code, message, .. },
            ..
        } => {
            assert_eq!(code, haider_rpc::ERROR_CODE_PROVIDER_ERROR);
            assert_eq!(
                message,
                "Claude Code subscription credentials remain owned by the official client"
            );
        }
        other => panic!("Claude subscription import must be refused: {other:?}"),
    }
    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert_eq!(management.read().expect("management").revision, 0);
    assert!(vault.list().expect("vault list").is_empty());

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK (W5g-7): make `validation_required` return `false` for
/// `user:inference` too (validation demands nothing). Expected runtime
/// failure: the inference-less grant below imports instead of being
/// refused — a credential the turn path can never use.
#[tokio::test(flavor = "current_thread")]
async fn claude_code_import_without_inference_scope_is_refused() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("claude-credentials.json");
    std::fs::write(
        &source_path,
        br#"{
  "claudeAiOauth": {
    "accessToken": "fake-claude-access-token-9",
    "refreshToken": "fake-claude-refresh-token-9",
    "expiresAt": 4102444800123,
    "scopes": ["user:profile"],
    "subscriptionType": "max"
  }
}"#,
    )
    .expect("write scopeless Claude fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::claude_code_import_without_inference_scope_is_refused",
        &[("HAIDER_CLAUDE_CREDS_PATH", &source_path)],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "import-claude-9", "claude-code").await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("refusal deadline")
        .expect("refusal response")
    {
        WireFrame::Response {
            body: ResponseBody::Error { code, .. },
            ..
        } => assert_eq!(code, haider_rpc::ERROR_CODE_PROVIDER_ERROR),
        other => panic!("an inference-less grant must be refused: {other:?}"),
    }
    assert_eq!(snapshot.lock().expect("snapshot").len(), 0, "nothing lands");

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: downgrade a missing/malformed import into a partial
/// commit. Expected runtime failure: either the descriptor snapshot, vault
/// list, or management revision changes despite the path-naming error.
#[tokio::test(flavor = "current_thread")]
async fn malformed_and_missing_imports_name_paths_and_commit_nothing() {
    let fixture_dir = test_store_dir();
    let malformed_path = fixture_dir.path().join("malformed-codex.json");
    std::fs::write(&malformed_path, br#"{"tokens":"not-an-object"}"#)
        .expect("write malformed fixture");
    let missing_path = fixture_dir.path().join("missing-claude.json");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::malformed_and_missing_imports_name_paths_and_commit_nothing",
        &[
            ("HAIDER_CODEX_AUTH_PATH", &malformed_path),
            ("HAIDER_CLAUDE_CREDS_PATH", &missing_path),
        ],
    ) {
        return;
    }
    let malformed_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(
        &actor.commands(),
        Arc::clone(&sink),
        "import-malformed",
        "codex",
    )
    .await;
    let malformed_message =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("malformed response deadline")
            .expect("malformed response")
        {
            WireFrame::Response {
                body: ResponseBody::Error { message, .. },
                ..
            } => message,
            other => panic!("malformed import unexpectedly succeeded: {other:?}"),
        };
    assert!(malformed_message.contains(&malformed_path.display().to_string()));

    send_oauth_import(&actor.commands(), sink, "import-missing", "claude-code").await;
    let missing_message =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("missing response deadline")
            .expect("missing response")
        {
            WireFrame::Response {
                body: ResponseBody::Error { message, .. },
                ..
            } => message,
            other => panic!("missing import unexpectedly succeeded: {other:?}"),
        };
    assert_eq!(
        missing_message,
        "Claude Code subscription credentials remain owned by the official client"
    );
    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert!(vault.list().expect("vault list").is_empty());
    assert_eq!(management.read().expect("management").revision, 0);

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: skip the import's pending-login reservation check.
/// Expected runtime failure: the command commits `openai-oauth` over the
/// durable in-flight login instead of returning retryable `busy`.
#[tokio::test(flavor = "current_thread")]
async fn oauth_import_obeys_the_reserved_alias_fence() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::oauth_import_obeys_the_reserved_alias_fence",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let login_identity = LoginIdentity {
        provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        resolved_model: "gpt-test".to_owned(),
        display_alias: Some(OPENAI_OAUTH_PROVIDER_NAME.to_owned()),
        physical_alias: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        replace_existing: false,
    };
    let login_json = login_identity.canonical_json().expect("login coordinates");
    let login_digest = blake3::hash(login_json.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .login_claim_receipt(
                "pending-login-reservation".to_owned(),
                login_digest,
                login_json,
            )
            .await
            .expect("claim pending login"),
        LoginClaim::Fresh
    );
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "import-reserved", "codex").await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("reserved response deadline")
        .expect("reserved response")
    {
        WireFrame::Response {
            body: ResponseBody::Error {
                code, retryable, ..
            },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_BUSY);
            assert!(retryable);
        }
        other => panic!("reserved import unexpectedly succeeded: {other:?}"),
    }
    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert!(vault.list().expect("vault list").is_empty());
    assert_eq!(management.read().expect("management").revision, 0);

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK: remove `refresh_fences.invalidate(&alias)` from re-import.
/// Expected runtime failure: the epoch-zero late refresh below overwrites the
/// generation-two imported bundle instead of returning `Stale`; changing the
/// replacement to active also fails the active-slot assertions.
#[tokio::test(flavor = "current_thread")]
async fn reimport_replaces_bundle_fences_refresh_and_preserves_other_active_account() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture 1");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::reimport_replaces_bundle_fences_refresh_and_preserves_other_active_account",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let source_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let refresh_fences = RefreshFenceRegistry::default();
    let (mut actor, snapshot, _management) =
        start_oauth_import_test_actor(&store, Arc::clone(&vault), HashSet::new(), refresh_fences);
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&commands, Arc::clone(&sink), "import-codex-first", "codex").await;
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("first import deadline")
            .expect("first import response"),
        WireFrame::Response {
            body: ResponseBody::AccountOAuthImport { revision: 1, .. },
            ..
        }
    ));

    commands
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "add-manual-oauth".into(),
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            display_alias: "manual-oauth".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                OPENAI_OAUTH_PROVIDER_NAME,
                "manual-oauth",
                openai_import_test_bundle(
                    b"fake-manual-access-token",
                    b"fake-manual-refresh-token",
                    1,
                ),
            )),
            route: LoginRoute {
                request_id: RequestId::new("add-manual-oauth-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("add manual OAuth account");
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("manual add deadline")
            .expect("manual add response"),
        WireFrame::Response {
            body: ResponseBody::AccountAdd { .. },
            ..
        }
    ));
    commands
        .send(AccountCommand::SetActive(Box::new(SetActiveJob {
            command_id: "activate-manual-oauth".into(),
            alias: "manual-oauth".into(),
            route: LoginRoute {
                request_id: RequestId::new("activate-manual-oauth-request"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("activate manual OAuth");
    let active_revision =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("set active deadline")
            .expect("set active response")
        {
            WireFrame::Response {
                body: ResponseBody::AccountSetActive { revision, .. },
                ..
            } => revision,
            other => panic!("unexpected set-active response: {other:?}"),
        };
    assert!(active_revision >= 3);

    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_2).expect("write Codex fixture 2");
    send_oauth_import(&commands, Arc::clone(&sink), "import-codex-second", "codex").await;
    let imported_descriptor =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("second import deadline")
            .expect("second import response")
        {
            WireFrame::Response {
                body:
                    ResponseBody::AccountOAuthImport {
                        descriptor,
                        revision,
                    },
                ..
            } => {
                assert!(revision > active_revision);
                descriptor
            }
            other => panic!("unexpected second import response: {other:?}"),
        };
    assert_eq!(
        imported_descriptor.alias.as_str(),
        OPENAI_OAUTH_PROVIDER_NAME
    );
    assert!(!imported_descriptor.active, "re-import stole active slot");
    {
        let descriptors = snapshot.lock().expect("snapshot");
        assert!(descriptors.iter().any(|descriptor| {
            descriptor.alias.as_str() == "manual-oauth" && descriptor.active
        }));
        assert!(descriptors.iter().any(|descriptor| {
            descriptor.alias.as_str() == OPENAI_OAUTH_PROVIDER_NAME && !descriptor.active
        }));
    }
    let alias = CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME);
    let stored = vault.resolve(&alias).expect("re-imported bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode re-imported bundle");
    assert_eq!(bundle.access_token(), b"fake-access-token-2");
    assert_eq!(
        bundle.refresh_token(),
        Some(b"fake-refresh-token-2".as_slice())
    );
    assert_eq!(bundle.generation, 2);

    let late = haider_accounts::OAuthTokenBundleV1::new(
        bundle.provider_id.clone(),
        bundle.issuer.clone(),
        bundle.audience.clone(),
        bundle.resource.clone(),
        "Bearer".into(),
        Zeroizing::new(b"fake-late-access-token".to_vec()),
        Some(Zeroizing::new(b"fake-late-refresh-token".to_vec())),
        u64::MAX - 1,
        None,
        bundle.granted_scopes.clone(),
        bundle.identity.clone(),
        3,
    )
    .expect("late refresh bundle");
    let (completed, applied) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::ApplyOAuthRefresh {
            descriptor: imported_descriptor,
            expected: OAuthRefreshFence {
                fence_epoch: 0,
                generation: bundle.generation,
                issuer: bundle.issuer.clone(),
                audience: bundle.audience.clone(),
                resource: bundle.resource.clone(),
                subject_hash: bundle.identity.subject_hash.clone(),
            },
            encoded_bundle: late.encode().expect("encode late refresh"),
            completed,
        })
        .await
        .expect("send late refresh");
    assert!(matches!(
        applied.await.expect("late refresh response"),
        Err(RefreshApplyError::Stale)
    ));
    let stored = vault.resolve(&alias).expect("bundle after stale refresh");
    let stored = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode bundle after stale refresh");
    assert_eq!(stored.access_token(), b"fake-access-token-2");
    assert_eq!(stored.generation, 2);

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// MUTATION CHECK (W5f-4): remove the
/// `Ok(Err(error)) if error.code == ErrorCode::CredentialMissing => None`
/// arm from `handle_oauth_import`'s prior-secret read (let the migration
/// case fall through to the fatal `respond_management_error`). Expected
/// runtime failure: the re-import below — over a descriptor whose vault
/// secret was retired (the Keychain→file-vault upgrade) — errors instead
/// of restoring the account. Confirmed live 2026-07-30: this is the exact
/// path an upgrading user hits.
/// Verified by revert on 2026-07-30.
#[tokio::test(flavor = "current_thread")]
async fn reimport_over_a_retired_secret_restores_the_account() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&source_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::reimport_over_a_retired_secret_restores_the_account",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    // First import: descriptor + vault secret committed.
    send_oauth_import(&commands, Arc::clone(&sink), "import-pre-upgrade", "codex").await;
    assert!(matches!(
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("first import deadline")
            .expect("first import response"),
        WireFrame::Response {
            body: ResponseBody::AccountOAuthImport { revision: 1, .. },
            ..
        }
    ));

    // The upgrade: the descriptor survives, but its secret is GONE (the old
    // Keychain item the user could not identify, deleted).
    let alias = CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME);
    vault.delete(&alias).expect("retire the prior secret");
    assert!(
        vault.resolve(&alias).is_err(),
        "the prior secret must be gone to model the migration"
    );

    // Re-import must RESTORE, not error.
    send_oauth_import(&commands, Arc::clone(&sink), "import-post-upgrade", "codex").await;
    match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("re-import deadline")
        .expect("re-import response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountOAuthImport { descriptor, .. },
            ..
        } => {
            assert_eq!(descriptor.alias.as_str(), OPENAI_OAUTH_PROVIDER_NAME);
            assert!(descriptor.active, "the restored account stays active");
        }
        other => panic!("re-import over a retired secret must succeed, got {other:?}"),
    }
    // The secret is back in the vault, and the account list still holds one.
    assert!(
        vault.resolve(&alias).is_ok(),
        "the re-import restored the vault secret"
    );
    assert_eq!(snapshot.lock().expect("snapshot").len(), 1);

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// Provider removal runs the catalog sweep: rows no reader uses (an orphan
/// `account-v2:` key left by a removed custom-provider account, the
/// unreleased `account:<len>:` form, a legacy bare key for an account-scoped
/// catalog) are deleted, while the public Haider Code catalog under its bare
/// key survives.
/// MUTATION CHECK: drop `prune_catalog_cache` from `handle_provider_remove`
/// (the orphan rows survive), or classify by the profile's inference auth
/// (the public `haider-code` row is deleted).
#[tokio::test]
async fn provider_removal_prunes_unread_catalog_rows_and_keeps_public_catalogs() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let unread = [
        "account-v2:1111111111111111111111111111111111111111111111111111111111111111",
        "account:12:openai-oauth:legacy",
        OPENAI_OAUTH_PROVIDER_NAME,
    ];
    for key in unread
        .into_iter()
        .chain([haider_provider::HAIDER_CODE_PROVIDER_NAME, "custom-lab"])
    {
        store
            .put_provider_models(key.to_owned(), "[]".to_owned(), None, 1)
            .await
            .expect("seed catalog row");
    }
    let mut profiles = initial_provider_profiles(
        &std::collections::BTreeSet::from([
            OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            haider_provider::HAIDER_CODE_PROVIDER_NAME.to_owned(),
        ]),
        "unused",
    );
    profiles.push(removable_provider_profile("custom-lab"));
    let provider_store: Box<dyn ProviderRegistryStoreLike> =
        Box::new(JsonProviderRegistryStore::new(dir.path()));
    let providers = ProviderRegistry::new(
        provider_store,
        profiles,
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("provider registry");
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts: memory_accounts(),
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "provider-remove-prune".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "remove-custom-prune".to_owned(),
                provider: "custom-lab".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("remove-custom-prune"),
                    sink,
                },
            },
        )))
        .await
        .expect("send remove");
    assert!(matches!(
        frames.recv().await.expect("remove response"),
        WireFrame::Response {
            body: ResponseBody::ProviderRemove { .. },
            ..
        }
    ));
    for key in unread.into_iter().chain(["custom-lab"]) {
        assert!(
            store
                .provider_models(key.to_owned())
                .await
                .expect("cache read")
                .is_none(),
            "provider removal prunes unread row {key}"
        );
    }
    assert!(
        store
            .provider_models(haider_provider::HAIDER_CODE_PROVIDER_NAME.to_owned())
            .await
            .expect("cache read")
            .is_some(),
        "the public Haider Code catalog is never pruned"
    );
    actor.shutdown().await;
    store.close().await.expect("close");
}

fn removable_provider_profile(provider: &str) -> ProviderProfileV1 {
    ProviderProfileV1 {
        provider_id: provider.to_owned(),
        display_name: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        base_url: Some("https://custom.example.invalid".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        enabled: true,
        auth_requirement: ProviderAuthRequirementWire::ApiKey,
        configured_models: vec!["custom-model".to_owned()],
        default_model: Some("custom-model".to_owned()),
        promotion_model: None,
        catalog_selection_key: None,
        provenance: ProviderProvenance::Custom,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

/// A committed custom-provider removal publishes the next registry revision,
/// replays before all fresh validation, deletes the model cache, and remains
/// authoritative over a stale provider JSON projection on restart.
///
/// MUTATION CHECK: skip `ProviderRegistry::remove_profile`'s durable save or
/// the committed-remove arm in `reconcile_provider_receipts`. Expected RUNTIME
/// failure: `custom-lab` remains in the live list or is resurrected after the
/// stale projection is loaded during the simulated restart.
///
/// MUTATION CHECK: move provider-remove replay after revision/registry guards,
/// accept a changed body for the same command id, or drop the revision CAS.
/// Expected RUNTIME failure: the replay returns a conflict/not-found, the
/// changed body succeeds, or the fresh stale command does not conflict.
#[tokio::test]
async fn provider_remove_commits_replays_fences_and_beats_restart_resurrection() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let older_configure = ProviderConfigureInput {
        provider: "custom-lab".to_owned(),
        api_family: None,
        origin: None,
        auth_requirement: None,
        enabled: true,
        models: vec!["custom-model".to_owned()],
        default_model: Some("custom-model".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        trust: None,
    };
    let older_identity = ProviderConfigureIdentity {
        input: older_configure.clone(),
        expected_revision: 0,
    };
    let (older_json, older_digest) =
        command_json(&older_identity).expect("older configure identity");
    assert!(matches!(
        store
            .management_claim_receipt::<ProviderReceipt>(
                "older-pending-configure".to_owned(),
                PROVIDER_CONFIGURE_METHOD.to_owned(),
                older_digest,
                older_json,
                Some(serde_json::to_string(&older_configure).expect("older recovery JSON")),
                Some(0),
            )
            .await
            .expect("claim older configure"),
        ManagementClaim::Fresh
    ));
    let model = haider_provider::DiscoveredModel {
        slug: "custom-model".to_owned(),
        display_name: "Custom Model".to_owned(),
        context_window: Some(64_000),
        max_output_tokens: Some(16_384),
        description: None,
        default_effort: None,
        supported_efforts: Vec::new(),
        visible: true,
        priority: None,
        use_responses_lite: None,
        extensions: None,
    };
    store
        .put_provider_models(
            "custom-lab".to_owned(),
            serde_json::to_string(&vec![model.clone()]).expect("model cache JSON"),
            Some("custom-etag".to_owned()),
            55,
        )
        .await
        .expect("seed model cache");
    let builtin_profiles = initial_provider_profiles(
        &std::collections::BTreeSet::from([OPENAI_PROVIDER_NAME.to_owned()]),
        "unused",
    );
    let custom = removable_provider_profile("custom-lab");
    let mut initial = builtin_profiles.clone();
    initial.push(custom.clone());
    let source = Arc::new(CachedProviderModelSource::default());
    source.replace(
        "custom-lab".to_owned(),
        ProviderInventory::Configured {
            models: vec![model],
        },
    );
    let provider_store: Box<dyn ProviderRegistryStoreLike> =
        Box::new(JsonProviderRegistryStore::new(dir.path()));
    let providers = ProviderRegistry::new(provider_store, initial, source)
        .expect("provider registry with custom profile");
    let accounts = memory_accounts();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "provider-remove".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    commands
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "remove-custom".to_owned(),
                provider: "custom-lab".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("remove-custom"),
                    sink: Arc::clone(&sink),
                },
            },
        )))
        .await
        .expect("send remove");
    assert!(matches!(
        frames.recv().await.expect("remove response"),
        WireFrame::Response {
            body: ResponseBody::ProviderRemove { provider, revision: 1 },
            ..
        } if provider == "custom-lab"
    ));
    assert!(
        store
            .pending_account_lifecycle_changes()
            .await
            .expect("lifecycle records")
            .is_empty(),
        "successful provider removal must finish despite its superseded configure receipt"
    );
    let view = management.read().expect("management view");
    assert_eq!(view.revision, 1);
    assert!(
        view.providers
            .iter()
            .all(|provider| provider.provider != "custom-lab")
    );
    drop(view);
    assert!(
        store
            .provider_models("custom-lab".to_owned())
            .await
            .expect("cache read")
            .is_none()
    );

    commands
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "remove-custom".to_owned(),
                provider: "different-provider".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("changed-remove"),
                    sink: Arc::clone(&sink),
                },
            },
        )))
        .await
        .expect("send changed-body replay");
    assert!(matches!(
        frames.recv().await.expect("changed-body response"),
        WireFrame::Response {
            body: ResponseBody::Error { code, .. },
            ..
        } if code == ERROR_CODE_INVALID_ARGUMENT
    ));
    assert_eq!(
        store
            .advance_management_revision()
            .await
            .expect("later revision"),
        2
    );
    commands
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "remove-custom".to_owned(),
                provider: "custom-lab".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("replay-remove"),
                    sink: Arc::clone(&sink),
                },
            },
        )))
        .await
        .expect("send committed replay");
    assert!(matches!(
        frames.recv().await.expect("replay response"),
        WireFrame::Response {
            body: ResponseBody::ProviderRemove { provider, revision: 1 },
            ..
        } if provider == "custom-lab"
    ));
    commands
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "stale-fresh-remove".to_owned(),
                provider: "another-provider".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("stale-fresh-remove"),
                    sink,
                },
            },
        )))
        .await
        .expect("send stale fresh command");
    assert!(matches!(
        frames.recv().await.expect("revision conflict response"),
        WireFrame::Response {
            body: ResponseBody::Error {
                code,
                data: Some(ErrorData::RevisionConflict {
                    expected_revision: 0,
                    current_revision: 2,
                }),
                ..
            },
            ..
        } if code == ERROR_CODE_REVISION_CONFLICT
    ));
    actor.shutdown().await;

    let stale_store = JsonProviderRegistryStore::new(dir.path());
    let mut stale_profiles = builtin_profiles.clone();
    stale_profiles.push(custom);
    stale_store
        .save(&stale_profiles)
        .expect("plant stale provider projection");
    let restarted_store: Box<dyn ProviderRegistryStoreLike> = Box::new(stale_store);
    let mut restarted = ProviderRegistry::new(
        restarted_store,
        builtin_profiles,
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("restart loads stale projection");
    assert!(restarted.get("custom-lab").is_some());
    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut restarted)
        .await
        .expect("removal receipt reconciles restart");
    assert!(restarted.get("custom-lab").is_none());
    store.close().await.expect("close store");
}

/// Builtin/factory profiles are release-owned, and custom providers remain
/// intact while any credential descriptor names them. Refusal data carries
/// every blocking alias in deterministic order.
///
/// MUTATION CHECK: drop either provenance guard or blocking-account guard in
/// `handle_provider_remove`. Expected RUNTIME failure: one request succeeds,
/// advances the revision, and removes a profile the assertions retain.
#[tokio::test]
async fn provider_remove_refuses_release_owned_and_account_referenced_profiles() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut initial = initial_provider_profiles(
        &std::collections::BTreeSet::from([
            OPENAI_PROVIDER_NAME.to_owned(),
            "factory-provider".to_owned(),
        ]),
        "unused",
    );
    initial.push(removable_provider_profile("custom-in-use"));
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let providers = ProviderRegistry::new(
        provider_store,
        initial,
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("provider registry");
    let mut accounts = memory_accounts();
    for (alias, active) in [("zeta-key", true), ("alpha-key", false)] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,
                alias: CredentialAlias::new(alias),
                provider: "custom-in-use".to_owned(),
                base_url: None,
                auth_method: AuthMethod::ApiKey,
                identity: "fixture".to_owned(),
                status: CredentialStatus::Ok,
                active,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("blocking descriptor");
    }
    let management =
        ManagementSnapshot::new(0, accounts.list().to_vec(), providers.summaries(&|_| false));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::new(StdMutex::new(Vec::new())),
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "provider-remove-refusals".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();

    for (command_id, provider) in [
        ("remove-builtin", OPENAI_PROVIDER_NAME),
        ("remove-factory", "factory-provider"),
    ] {
        commands
            .send(AccountCommand::RemoveProvider(Box::new(
                ProviderRemoveJob {
                    command_id: command_id.to_owned(),
                    provider: provider.to_owned(),
                    expected_revision: 0,
                    route: LoginRoute {
                        request_id: RequestId::new(command_id),
                        sink: Arc::clone(&sink),
                    },
                },
            )))
            .await
            .expect("send release-owned refusal");
        assert!(matches!(
            frames.recv().await.expect("release-owned response"),
            WireFrame::Response {
                body: ResponseBody::Error {
                    code,
                    data: Some(ErrorData::ProviderRemoveRefused {
                        reason: ProviderRemoveRefusalReasonWire::ReleaseOwned,
                        blocking_aliases,
                        ..
                    }),
                    ..
                },
                ..
            } if code == ERROR_CODE_PROVIDER_REMOVE_REFUSED && blocking_aliases.is_empty()
        ));
    }
    commands
        .send(AccountCommand::RemoveProvider(Box::new(
            ProviderRemoveJob {
                command_id: "remove-blocked-custom".to_owned(),
                provider: "custom-in-use".to_owned(),
                expected_revision: 0,
                route: LoginRoute {
                    request_id: RequestId::new("remove-blocked-custom"),
                    sink,
                },
            },
        )))
        .await
        .expect("send blocking-account refusal");
    assert!(matches!(
        frames.recv().await.expect("blocking response"),
        WireFrame::Response {
            body: ResponseBody::Error {
                code,
                data: Some(ErrorData::ProviderRemoveRefused {
                    provider,
                    reason: ProviderRemoveRefusalReasonWire::BlockingAccounts,
                    blocking_aliases,
                }),
                ..
            },
            ..
        } if code == ERROR_CODE_PROVIDER_REMOVE_REFUSED
            && provider == "custom-in-use"
            && blocking_aliases == ["alpha-key", "zeta-key"]
    ));
    let view = management.read().expect("management view");
    assert_eq!(view.revision, 0);
    assert!(
        view.providers
            .iter()
            .any(|provider| provider.provider == "custom-in-use")
    );
    drop(view);
    assert!(
        store
            .provider_management_receipts()
            .await
            .expect("receipts")
            .is_empty()
    );
    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// MUTATION CHECK (Q custom-login routing): remove the builtin-name guard,
/// special-case Azure as fixed, narrow the accepted families back to OpenAI
/// only, or ignore the API family. Expected runtime failure: a release-owned
/// Anthropic/Bedrock/Vertex login targets `/v1/models`, an Azure or custom
/// Anthropic row disappears, or the builtin Responses row becomes a custom
/// credential target.
#[test]
fn custom_login_targets_only_custom_compatible_profiles() {
    let management = ManagementSnapshot::new(
        1,
        Vec::new(),
        vec![
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: "custom-llama".to_owned(),
                api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
                endpoint: Some("http://127.0.0.1:18123/v1".to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: vec!["llama3.1:8b".to_owned()],
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: Vec::new(),
                availability: haider_rpc::ProviderAvailabilityWire::Available,
                availability_reason: None,
                default_model: Some("llama3.1:8b".to_owned()),
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: "openai".to_owned(),
                api_family: ProviderApiFamilyWire::OpenAiResponses,
                endpoint: Some("https://api.openai.com/v1/responses".to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: Vec::new(),
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: Vec::new(),
                availability: haider_rpc::ProviderAvailabilityWire::Available,
                availability_reason: None,
                default_model: None,
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: "custom-claude".to_owned(),
                api_family: ProviderApiFamilyWire::AnthropicMessages,
                endpoint: Some("https://claude-gateway.example.invalid/v1".to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: vec!["claude-private".to_owned()],
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: vec![AuthMethod::ApiKey],
                availability: haider_rpc::ProviderAvailabilityWire::Available,
                availability_reason: None,
                default_model: Some("claude-private".to_owned()),
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: "azure".to_owned(),
                api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
                endpoint: Some("https://contoso.openai.azure.com/openai/v1".to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: vec!["my-gpt-deployment".to_owned()],
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: vec![AuthMethod::ApiKey],
                availability: haider_rpc::ProviderAvailabilityWire::Available,
                availability_reason: None,
                default_model: Some("my-gpt-deployment".to_owned()),
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: ANTHROPIC_PROVIDER_NAME.to_owned(),
                api_family: ProviderApiFamilyWire::AnthropicMessages,
                endpoint: Some("https://api.anthropic.com/v1".to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: vec!["claude-fable-5".to_owned()],
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: vec![AuthMethod::ApiKey],
                availability: haider_rpc::ProviderAvailabilityWire::Available,
                availability_reason: None,
                default_model: Some("claude-fable-5".to_owned()),
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
            enterprise_summary(
                BEDROCK_PROVIDER_NAME,
                Some("https://bedrock-mantle.us-east-1.api.aws/anthropic"),
            ),
            enterprise_summary(
                VERTEX_PROVIDER_NAME,
                Some(
                    "https://aiplatform.googleapis.com/v1/projects/acme-ai/locations/global/publishers/anthropic/models",
                ),
            ),
            ProviderSummaryWire {
                catalog_scope: None,
                configured_models: Vec::new(),
                static_models: Vec::new(),
                provider: DEEPSEEK_PROVIDER_NAME.to_owned(),
                api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
                endpoint: Some(DEEPSEEK_BASE_URL.to_owned()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                models: Vec::new(),
                model_details: Vec::new(),
                catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
                inventory: haider_rpc::ModelInventoryWire::Static,
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
                auth_methods: vec![AuthMethod::ApiKey],
                availability: haider_rpc::ProviderAvailabilityWire::Unavailable,
                availability_reason: Some("provider has no credential".to_owned()),
                default_model: None,
                enabled: true,
                trust: haider_rpc::ProviderTrustWire::Full,
            },
        ],
    );
    // These three fixtures state an explicit deployment list. Pin that
    // provenance so a fetched default cannot become a new login's hint.
    let mut rows = management.read().expect("profiles").providers;
    let prototype = test_provider_registry()
        .summary(OPENAI_PROVIDER_NAME, &|_| true)
        .expect("prototype")
        .model_details[0]
        .clone();
    for profile in &mut rows {
        if matches!(
            profile.provider.as_str(),
            "custom-llama" | "custom-claude" | "azure"
        ) {
            let mut detail = prototype.clone();
            detail.name = profile.default_model.clone().expect("configured model");
            detail.source = Some(haider_rpc::ModelDetailSourceWire::Configured);
            profile.model_details = vec![detail];
        }
    }
    management.publish(0, Vec::new(), rows, HashMap::new(), HashMap::new());
    let target = custom_login_target(Some(&management), "custom-llama")
        .expect("chat-completions profile is a login target");
    assert_eq!(target.0, "http://127.0.0.1:18123/v1");
    assert_eq!(target.1.as_deref(), Some("llama3.1:8b"));
    assert_eq!(target.2, ProviderApiFamilyWire::OpenAiChatCompletions);
    let anthropic_target = custom_login_target(Some(&management), "custom-claude")
        .expect("custom Anthropic profile is a login target");
    assert_eq!(
        anthropic_target,
        (
            "https://claude-gateway.example.invalid/v1".to_owned(),
            Some("claude-private".to_owned()),
            ProviderApiFamilyWire::AnthropicMessages,
        )
    );
    assert_eq!(
        custom_login_target(Some(&management), "azure"),
        Some((
            "https://contoso.openai.azure.com/openai/v1".to_owned(),
            Some("my-gpt-deployment".to_owned()),
            ProviderApiFamilyWire::OpenAiChatCompletions,
        )),
        "Azure is a named custom compatible profile, not a fixed builtin"
    );
    assert!(
        custom_login_target(Some(&management), "openai").is_none(),
        "a vendor-family profile NEVER validates against a stored origin"
    );
    assert!(
        custom_login_target(Some(&management), ANTHROPIC_PROVIDER_NAME).is_none(),
        "the Anthropic builtin keeps the fixed credential validator"
    );
    assert!(
        custom_login_target(Some(&management), BEDROCK_PROVIDER_NAME).is_none(),
        "the Bedrock builtin keeps its profile-endpoint credential validator"
    );
    assert!(
        custom_login_target(Some(&management), VERTEX_PROVIDER_NAME).is_none(),
        "the Vertex builtin keeps its profile-endpoint credential validator"
    );
    assert!(
        custom_login_target(Some(&management), DEEPSEEK_PROVIDER_NAME).is_none(),
        "the named DeepSeek builtin never routes through custom validation"
    );
    assert!(
        custom_login_target(Some(&management), HAIDER_CODE_PROVIDER_NAME).is_none(),
        "the named Haider Code builtin never routes through custom validation"
    );
    assert!(custom_login_target(None, "custom-llama").is_none());
    let mut rows = management.read().expect("profiles").providers;
    let custom = rows
        .iter_mut()
        .find(|row| row.provider == "custom-llama")
        .expect("custom");
    custom.model_details[0].source = Some(haider_rpc::ModelDetailSourceWire::Remote);
    management.publish(1, Vec::new(), rows, HashMap::new(), HashMap::new());
    assert_eq!(
        custom_login_target(Some(&management), "custom-llama")
            .expect("target")
            .1,
        None,
        "the previous account's fetched default is not explicit validation configuration"
    );
}

// ───────────────────── D1 device candidate import laws ──────────────────────

const KIMI_IMPORT_FIXTURE: &[u8] = br#"{
  "access_token": "fake-kimi-access-token-1",
  "refresh_token": "fake-kimi-refresh-token-1",
  "expires_at": 4102444800.0,
  "expires_in": 3600,
  "scope": "all",
  "token_type": "Bearer"
}"#;

const KIMI_DEVICE_ID_IMPORT_FIXTURE: &[u8] = b"6f2a9c31-77d4-4b8e-9a10-3c5de88f01ab";

const GEMINI_DISCOVERY_FIXTURE: &[u8] = br#"{
  "access_token": "fake-gemini-access-token-1",
  "refresh_token": "fake-gemini-refresh-token-1",
  "expiry_date": 4102444800123
}"#;

/// Repeated explicit discovery detects Codex without ever copying it. Actor
/// startup itself performs no native credential-store work.
/// Only account.import_device may create roster/vault/receipt truth.
#[tokio::test(flavor = "current_thread")]
async fn explicit_discovery_detects_codex_but_never_auto_imports() {
    let fixture_dir = test_store_dir();
    let codex_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&codex_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture");
    let empty_home = fixture_dir.path().join("empty-home");
    std::fs::create_dir_all(&empty_home).expect("mkdir empty home");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::explicit_discovery_detects_codex_but_never_auto_imports",
        &[
            ("HAIDER_CODEX_AUTH_PATH", &codex_path),
            ("HOME", &empty_home),
        ],
    ) {
        return;
    }

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let refresh_fences = RefreshFenceRegistry::default();
    let broker_vault = Arc::clone(&vault) as Arc<dyn Vault>;
    let broker_snapshot = Arc::clone(&snapshot);
    let broker_fences = refresh_fences.clone();
    let native = Arc::new(StubAccountClaudeNative::unavailable());
    let (mut actor, broker) = start_account_actor_with_services(
        AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: Arc::clone(&vault) as Arc<dyn Vault>,
            validator: Arc::new(ProviderCredentialValidator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management.clone()),
            device_discovery: DeviceDiscoverySnapshot::new(false),
            profile_id: "adoption-detection-test".to_owned(),
            default_model: "unused".to_owned(),
            providers,
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            reserved_aliases: HashSet::new(),
            refresh_fences,
            source_registry: empty_source_registry(),
            source_snapshot: empty_source_snapshot(),
        },
        |commands| {
            CredentialBroker::new_with_fences(
                broker_vault,
                import_refresh_catalog("http://127.0.0.1:1/token"),
                broker_snapshot,
                commands,
                broker_fences,
            )
        },
        Arc::new(ProductionProviderModelDiscoverer),
        Arc::new(UnreachableGcloud),
        native.clone(),
    )
    .expect("discovery actor");

    tokio::task::yield_now().await;
    let initial = management.read().expect("startup roster");
    assert!(initial.descriptors.is_empty());
    assert_eq!(initial.revision, 0);
    for ordinal in 1..=2 {
        let (sink, mut frames) = channel_sink();
        actor
            .commands()
            .send(AccountCommand::DeviceCandidates {
                discovery_disabled: false,
                completed: LoginRoute {
                    request_id: RequestId::new(format!("auto-refresh-{ordinal}")),
                    sink,
                },
            })
            .await
            .expect("refresh cadence command");
        let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("refresh response deadline")
            .expect("refresh response");
        let WireFrame::Response {
            body:
                ResponseBody::AccountDeviceCandidates {
                    adoption_available, ..
                },
            ..
        } = frame
        else {
            panic!("expected device candidates response");
        };
        assert_eq!(adoption_available.len(), 1);
        assert_eq!(adoption_available[0].source, "codex");
    }
    let after = management.read().expect("unchanged roster");
    assert_eq!(after.revision, 0);
    assert_eq!(after.descriptors, initial.descriptors);
    assert!(
        store
            .account_add_receipts()
            .await
            .expect("receipts")
            .is_empty()
    );
    assert_eq!(
        native.events(),
        [],
        "strict discovery never touches the native credential store"
    );

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

async fn send_import_device(
    commands: &mpsc::Sender<AccountCommand>,
    sink: Arc<dyn FrameSink>,
    command_id: &str,
    candidate: &str,
) {
    commands
        .send(AccountCommand::ImportDevice(Box::new(DeviceImportJob {
            command_id: command_id.to_owned(),
            candidate: candidate.to_owned(),
            discovery_disabled: false,
            route: LoginRoute {
                request_id: RequestId::new(format!("{command_id}-request")),
                sink,
            },
        })))
        .await
        .expect("send device import");
}

async fn expect_import_device_error(
    frames: &mut mpsc::UnboundedReceiver<WireFrame>,
    expected_message: &str,
) {
    let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
        .await
        .expect("device import error deadline")
        .expect("device import error response");
    match frame {
        WireFrame::Response {
            body:
                ResponseBody::Error {
                    code,
                    message,
                    retryable,
                    ..
                },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_INVALID_ARGUMENT);
            assert_eq!(message, expected_message);
            assert!(!retryable);
        }
        other => panic!("unexpected device import response: {other:?}"),
    }
}

/// LAW: import_device_is_receipted_and_lands_a_working_account. Codex and
/// kimi-code fixture stores travel the real machinery end to end — discovery
/// mints the opaque candidate, `account.import_device` re-discovers and
/// routes through the per-source import parsers — and each import answers
/// with its own response method, lands a resolvable vault bundle (plus the
/// kimi first-party device identity), and writes a durable receipt that
/// names the candidate and carries no token bytes.
#[tokio::test(flavor = "current_thread")]
async fn import_device_is_receipted_and_lands_a_working_account() {
    let fixture_dir = test_store_dir();
    let codex_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(&codex_path, CODEX_IMPORT_FIXTURE_1).expect("write Codex fixture");
    let kimi_path = fixture_dir.path().join("kimi-code.json");
    std::fs::write(&kimi_path, KIMI_IMPORT_FIXTURE).expect("write Kimi fixture");
    let kimi_device_path = fixture_dir.path().join("kimi-device-id");
    std::fs::write(&kimi_device_path, KIMI_DEVICE_ID_IMPORT_FIXTURE).expect("write Kimi device id");
    let empty_home = fixture_dir.path().join("empty-home");
    std::fs::create_dir_all(&empty_home).expect("mkdir empty home");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::import_device_is_receipted_and_lands_a_working_account",
        &[
            ("HAIDER_CODEX_AUTH_PATH", &codex_path),
            ("HAIDER_KIMI_CREDS_PATH", &kimi_path),
            ("HAIDER_KIMI_DEVICE_ID_PATH", &kimi_device_path),
            ("HOME", &empty_home),
        ],
    ) {
        return;
    }

    let candidates = crate::device_discovery::discover_device_candidates(false);
    let candidate_for = |provider: &str| {
        candidates
            .iter()
            .find(|candidate| candidate.wire.provider == provider)
            .unwrap_or_else(|| panic!("missing {provider} candidate in {candidates:?}"))
    };
    let codex_candidate = candidate_for(OPENAI_OAUTH_PROVIDER_NAME);
    assert!(codex_candidate.wire.import_supported);
    let codex_candidate = codex_candidate.wire.candidate.clone();
    let kimi_candidate = candidate_for(KIMI_OAUTH_PROVIDER_NAME);
    assert!(kimi_candidate.wire.import_supported);
    let kimi_candidate = kimi_candidate.wire.candidate.clone();

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();

    send_import_device(
        &actor.commands(),
        Arc::clone(&sink),
        "import-device-codex-1",
        &codex_candidate,
    )
    .await;
    let codex_descriptor =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("Codex device import deadline")
            .expect("Codex device import response")
        {
            WireFrame::Response {
                body:
                    ResponseBody::AccountImportDevice {
                        descriptor,
                        revision: 1,
                    },
                ..
            } => descriptor,
            other => panic!("unexpected Codex device import response: {other:?}"),
        };
    assert_eq!(codex_descriptor.alias.as_str(), OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(codex_descriptor.provider, OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(codex_descriptor.identity, "fake-account-1 · Codex");
    assert!(codex_descriptor.active);
    let stored = vault
        .resolve(&CredentialAlias::new(OPENAI_OAUTH_PROVIDER_NAME))
        .expect("stored Codex bundle");
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode Codex bundle");
    assert_eq!(bundle.provider_id, OPENAI_OAUTH_PROVIDER_NAME);
    assert_eq!(bundle.access_token(), b"fake-access-token-1");
    assert_eq!(
        bundle.refresh_token(),
        Some(b"fake-refresh-token-1".as_slice())
    );
    assert_eq!(bundle.generation, 1);

    send_import_device(
        &actor.commands(),
        Arc::clone(&sink),
        "import-device-kimi-1",
        &kimi_candidate,
    )
    .await;
    let (kimi_descriptor, kimi_revision) =
        match tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
            .await
            .expect("Kimi device import deadline")
            .expect("Kimi device import response")
        {
            WireFrame::Response {
                body:
                    ResponseBody::AccountImportDevice {
                        descriptor,
                        revision,
                    },
                ..
            } => (descriptor, revision),
            other => panic!("unexpected Kimi device import response: {other:?}"),
        };
    assert!(kimi_revision >= 2);
    assert_eq!(kimi_descriptor.alias.as_str(), KIMI_OAUTH_PROVIDER_NAME);
    assert_eq!(kimi_descriptor.provider, KIMI_OAUTH_PROVIDER_NAME);
    assert_eq!(
        kimi_descriptor.identity,
        "Kimi Code subscription · Kimi Code"
    );
    assert!(kimi_descriptor.active);
    let stored = vault
        .resolve(&CredentialAlias::new(KIMI_OAUTH_PROVIDER_NAME))
        .expect("stored Kimi bundle");
    let kimi_bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
        .expect("decode Kimi bundle");
    assert_eq!(kimi_bundle.provider_id, KIMI_OAUTH_PROVIDER_NAME);
    assert_eq!(kimi_bundle.access_token(), b"fake-kimi-access-token-1");
    assert!(
        kimi_bundle.refresh_token().is_none(),
        "the Kimi Code CLI owns rotation; the import stores no refresh token"
    );
    assert_eq!(kimi_bundle.expires_at_unix_ms, 4_102_444_800_000);
    assert_eq!(kimi_bundle.granted_scopes, ["all"]);
    let device_identity = vault
        .resolve(&CredentialAlias::new(KIMI_DEVICE_ALIAS))
        .expect("stored Kimi device identity");
    assert_eq!(
        device_identity.expose_secret(),
        KIMI_DEVICE_ID_IMPORT_FIXTURE
    );

    assert_eq!(snapshot.lock().expect("snapshot").len(), 2);
    assert!(management.read().expect("management").revision >= kimi_revision);

    let receipts = store.account_add_receipts().await.expect("import receipts");
    let receipt_for = |command_id: &str| {
        receipts
            .iter()
            .find(|row| row.command_id == command_id)
            .unwrap_or_else(|| panic!("missing durable receipt for {command_id}"))
    };
    let codex_receipt = receipt_for("import-device-codex-1");
    assert_eq!(
        codex_receipt.request_json,
        format!(
            r#"{{"source":"codex","alias":"openai-oauth","provider":"openai-oauth","candidate":"{codex_candidate}"}}"#
        )
    );
    let kimi_receipt = receipt_for("import-device-kimi-1");
    assert_eq!(
        kimi_receipt.request_json,
        format!(
            r#"{{"source":"kimi-code","alias":"kimi-oauth","provider":"kimi-oauth","candidate":"{kimi_candidate}"}}"#
        )
    );
    for receipt in [codex_receipt, kimi_receipt] {
        let durable = format!(
            "{}{}",
            receipt.request_json,
            receipt.response_json.as_deref().unwrap_or_default()
        );
        for secret in [
            "fake-access-token-1",
            "fake-refresh-token-1",
            "fake-id-token-1",
            "fake-kimi-access-token-1",
            "fake-kimi-refresh-token-1",
            "6f2a9c31-77d4-4b8e-9a10-3c5de88f01ab",
        ] {
            assert!(!durable.contains(secret), "receipt leaked {secret}");
        }
    }

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// LAW: unsupported_candidate_is_honest_not_guessed. A discoverable store
/// without a sanctioned import parser (gemini), or missing its required
/// first-party companion material (kimi-code without a device identity), is
/// reported with `import_supported:false` and an honest reason — and
/// `account.import_device` refuses with that same reason instead of guessing
/// a parser. Nothing is committed, receipted, or stored.
#[tokio::test(flavor = "current_thread")]
async fn unsupported_candidate_is_honest_not_guessed() {
    let fixture_dir = test_store_dir();
    let gemini_path = fixture_dir.path().join("gemini-oauth-creds.json");
    std::fs::write(&gemini_path, GEMINI_DISCOVERY_FIXTURE).expect("write Gemini fixture");
    let kimi_path = fixture_dir.path().join("kimi-code.json");
    std::fs::write(&kimi_path, KIMI_IMPORT_FIXTURE).expect("write Kimi fixture");
    let kimi_device_path = fixture_dir.path().join("missing-kimi-device-id");
    let empty_home = fixture_dir.path().join("empty-home");
    std::fs::create_dir_all(&empty_home).expect("mkdir empty home");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::unsupported_candidate_is_honest_not_guessed",
        &[
            ("HAIDER_GEMINI_CREDS_PATH", &gemini_path),
            ("HAIDER_KIMI_CREDS_PATH", &kimi_path),
            ("HAIDER_KIMI_DEVICE_ID_PATH", &kimi_device_path),
            ("HOME", &empty_home),
        ],
    ) {
        return;
    }

    let candidates = crate::device_discovery::discover_device_candidates(false);
    let candidate_for = |provider: &str| {
        candidates
            .iter()
            .find(|candidate| candidate.wire.provider == provider)
            .unwrap_or_else(|| panic!("missing {provider} candidate in {candidates:?}"))
    };
    let gemini = candidate_for("gemini");
    assert!(!gemini.wire.import_supported);
    assert!(gemini.import_source.is_none());
    let gemini_reason = gemini
        .wire
        .unsupported_reason
        .clone()
        .expect("gemini honest reason");
    assert!(
        gemini_reason.contains("cannot be imported"),
        "honest reason: {gemini_reason}"
    );
    let kimi = candidate_for(KIMI_OAUTH_PROVIDER_NAME);
    assert!(!kimi.wire.import_supported);
    assert!(kimi.import_source.is_none());
    let kimi_reason = kimi
        .wire
        .unsupported_reason
        .clone()
        .expect("kimi honest reason");
    assert!(
        kimi_reason.contains("device identity"),
        "honest reason: {kimi_reason}"
    );

    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();

    send_import_device(
        &actor.commands(),
        Arc::clone(&sink),
        "import-device-gemini-1",
        &gemini.wire.candidate,
    )
    .await;
    expect_import_device_error(&mut frames, &gemini_reason).await;

    send_import_device(
        &actor.commands(),
        Arc::clone(&sink),
        "import-device-kimi-unsupported-1",
        &kimi.wire.candidate,
    )
    .await;
    expect_import_device_error(&mut frames, &kimi_reason).await;

    // A well-formed but unknown candidate id is honestly unavailable, never
    // resolved to a guessed path or parser.
    let unknown = format!("dc1_{}", "f".repeat(64));
    send_import_device(
        &actor.commands(),
        Arc::clone(&sink),
        "import-device-unknown-1",
        &unknown,
    )
    .await;
    expect_import_device_error(&mut frames, "device credential candidate is unavailable").await;

    assert!(snapshot.lock().expect("snapshot").is_empty());
    assert_eq!(management.read().expect("management").revision, 0);
    assert!(
        store
            .account_add_receipts()
            .await
            .expect("import receipts")
            .is_empty(),
        "a refused candidate must never leave a durable receipt"
    );
    assert!(
        vault
            .resolve(&CredentialAlias::new(KIMI_OAUTH_PROVIDER_NAME))
            .is_err(),
        "a refused candidate must never land a vault bundle"
    );

    actor.shutdown().await;
    store.close().await.expect("close");
}

/// LAW (LE4, construction-gate half): the per-turn tuning derived from
/// session metadata carries effort/fast verbatim, and the CONSTRUCTION fast
/// gate filters a stale flag on any pair outside the static table — a model
/// switch after `/fast on` must yield standard requests, never the
/// documented 4.7 hard error or 4.6 silent-standard billing.
#[test]
fn provider_tuning_derives_from_metadata_and_fast_gate_filters_stale_pairs() {
    use crate::accounts::{ProviderTuning, anthropic_fast_for};

    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp".into(),
        provider: "anthropic-oauth".into(),
        account_alias: None,
        model_catalog_key: None,
        model: "claude-opus-5".into(),
        max_tokens: 4096,
        max_tokens_source: None,
        system_prompt_version: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        title: None,
        effort: Some("xhigh".into()),
        fast: true,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let tuning = ProviderTuning::from_metadata(&metadata);
    assert_eq!(tuning.effort.as_deref(), Some("xhigh"));
    assert!(tuning.fast);

    assert!(anthropic_fast_for(
        "anthropic-oauth",
        &tuning,
        "claude-opus-5"
    ));
    assert!(anthropic_fast_for("anthropic", &tuning, "claude-opus-4-8"));
    for stale in ["claude-opus-4-7", "claude-opus-4-6", "claude-sonnet-5"] {
        assert!(
            !anthropic_fast_for("anthropic", &tuning, stale),
            "a stale fast flag on {stale} must not reach the wire"
        );
    }
    // G4b (LE-x construction half): bedrock/vertex refuse fast REGARDLESS
    // of model — the normalized gate would otherwise admit the enterprise
    // spellings of opus-5 — while the SAME pairs stay admitted on the
    // first-party providers (both directions).
    for enterprise in ["bedrock", "vertex"] {
        for model in [
            "anthropic.claude-opus-5",
            "claude-opus-5",
            "claude-opus-4-8@20260115",
        ] {
            assert!(
                !anthropic_fast_for(enterprise, &tuning, model),
                "fast must refuse on {enterprise} for {model}"
            );
        }
    }
    assert!(anthropic_fast_for(
        "anthropic",
        &tuning,
        "anthropic.claude-opus-5"
    ));
    let off = ProviderTuning {
        effort: None,
        fast: false,
        web_tools: false,
    };
    assert!(!anthropic_fast_for("anthropic", &off, "claude-opus-5"));
}

/// LAW (review of record, construction-gate effort half): a stale effort
/// after a model switch NEVER rides onto a wire the pair documents as
/// invalid. Anthropic clamps down the documented ladder (Claude Code's
/// fallback rule: `xhigh` on a 4.6 row -> `high`); a ladder-known pair with
/// an out-of-vocabulary value drops to provider default; only ladder-unknown
/// models pass the selection through verbatim. OpenAI pairs source the gate
/// from the pair's CATALOG ladder: declared-and-excluded drops to `None`,
/// declared-empty passes verbatim (vocabularies differ across families — no
/// invented cross-family fallback).
#[test]
fn stale_effort_clamps_for_anthropic_and_drops_for_declared_openai_ladders() {
    use crate::accounts::{ProviderTuning, anthropic_effort_for, openai_effort_for};

    let tuning = ProviderTuning {
        effort: Some("xhigh".to_owned()),
        fast: false,
        web_tools: false,
    };
    assert_eq!(
        anthropic_effort_for(&tuning, "claude-fable-5").as_deref(),
        Some("xhigh"),
        "a supported level passes untouched"
    );
    assert_eq!(
        anthropic_effort_for(&tuning, "claude-opus-4-6").as_deref(),
        Some("high"),
        "xhigh clamps DOWN to high on the max-not-xhigh ladder"
    );
    assert_eq!(
        anthropic_effort_for(&tuning, "claude-mystery-9").as_deref(),
        Some("xhigh"),
        "an unknown model passes the selection through verbatim"
    );
    let garbage = ProviderTuning {
        effort: Some("turbo".to_owned()),
        fast: false,
        web_tools: false,
    };
    assert_eq!(
        anthropic_effort_for(&garbage, "claude-opus-5"),
        None,
        "an out-of-vocabulary value on a known ladder drops to provider default"
    );

    let summary = ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: "openai-oauth".to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiResponses,
        endpoint: None,
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["gpt-5.5".to_owned()],
        model_details: vec![
            ModelDetailWire {
                source: None,
                name: "gpt-5.5".to_owned(),
                display_name: None,
                context_window: Some(400_000),
                max_output_tokens: Some(128_000),
                max_output_tokens_source: None,
                supported_efforts: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
                default_effort: Some("medium".to_owned()),
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
            ModelDetailWire {
                source: None,
                name: "gpt-5.6-sol".to_owned(),
                display_name: None,
                context_window: Some(400_000),
                max_output_tokens: Some(128_000),
                max_output_tokens_source: None,
                supported_efforts: Vec::new(),
                default_effort: None,
                supported_speeds: Vec::new(),
                supports_thinking_type: None,
                supports_vision: None,
            },
        ],
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::OAuth],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("gpt-5.5".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    };
    assert_eq!(
        openai_effort_for(&tuning, Some(&summary), "gpt-5.5"),
        None,
        "a declared ladder that excludes the stale level drops it"
    );
    let supported = ProviderTuning {
        effort: Some("medium".to_owned()),
        fast: false,
        web_tools: false,
    };
    assert_eq!(
        openai_effort_for(&supported, Some(&summary), "gpt-5.5").as_deref(),
        Some("medium"),
        "a declared ladder that includes the level passes it"
    );
    assert_eq!(
        openai_effort_for(&tuning, Some(&summary), "gpt-5.6-sol").as_deref(),
        Some("xhigh"),
        "a declared-EMPTY ladder passes the selection through verbatim"
    );
    assert_eq!(
        openai_effort_for(&tuning, None, "gpt-5.5").as_deref(),
        Some("xhigh"),
        "no profile at all passes the selection through verbatim"
    );
}

// ───────────────────────────── G4b enterprise laws ──────────────────────────

fn enterprise_summary(provider: &str, endpoint: Option<&str>) -> ProviderSummaryWire {
    let (models, default_model): (Vec<String>, &str) = if provider == "bedrock" {
        (
            haider_provider::BEDROCK_SEED_MODELS
                .iter()
                .map(|slug| (*slug).to_owned())
                .collect(),
            "anthropic.claude-fable-5",
        )
    } else {
        (
            haider_provider::VERTEX_SEED_MODELS
                .iter()
                .map(|slug| (*slug).to_owned())
                .collect(),
            "claude-fable-5",
        )
    };
    ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::AnthropicMessages,
        endpoint: endpoint.map(str::to_owned),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: models.clone(),
        model_details: Vec::new(),
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::ApiKey],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some(default_model.to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

pub(super) fn enterprise_metadata(
    provider: &str,
    model: &str,
) -> haider_protocol::session::SessionMetadataV1 {
    haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/enterprise-dispatch".to_owned(),
        provider: provider.to_owned(),
        account_alias: None,
        model_catalog_key: None,
        model: model.to_owned(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    }
}

/// LAW (G4b factory arms + decision 5 surfaces): a stored key resolves the
/// bedrock pair through the mantle-pinned Anthropic adapter (ApiKey surface
/// — the EXACT x-api-key reuse) and the vertex pair through the vertex
/// adapter (the new CloudBearer surface); a vertex profile with NO endpoint
/// refuses construction with a typed reason instead of guessing a URL.
///
/// MUTATION CHECK: delete the `(BEDROCK_PROVIDER_NAME, ApiKey)` (or vertex)
/// arm from `build_account_provider`. Expected RUNTIME failure: resolution
/// reports "no account-backed adapter" instead of the surfaces below.
#[tokio::test]
async fn g4b_factory_builds_bedrock_and_vertex_adapters_with_their_surfaces() {
    let dispatch = |provider: &str, endpoint: Option<&str>, model: &str| {
        let summary = enterprise_summary(provider, endpoint);
        let alias = CredentialAlias::new(format!("{provider}-key"));
        let vault = Arc::new(MemoryVault::default());
        vault
            .put(&alias, b"ENTERPRISE_BEARER_SENTINEL_1f2e")
            .unwrap_or_else(|error| panic!("seed key: {error:?}"));
        let descriptor = CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: provider.to_owned(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: format!("{provider} bearer"),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        };
        let snapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
        let management = ManagementSnapshot::new(0, vec![descriptor], vec![summary]);
        let factory = AccountsProviderFactory::new_with_management(
            snapshot,
            management,
            VaultProvision::Available(vault as Arc<dyn Vault>),
            Arc::new(ProductionAccountBuilder::default()),
        );
        let metadata = enterprise_metadata(provider, model);
        async move { factory.resolve_for_turn(&metadata).await }
    };

    let bedrock = dispatch(
        "bedrock",
        Some("https://bedrock-mantle.us-east-1.api.aws/anthropic"),
        "anthropic.claude-fable-5",
    )
    .await
    .expect("bedrock dispatch");
    assert_eq!(bedrock.provider_name, "bedrock");
    assert_eq!(
        bedrock.provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::ApiKey,
        "the mantle bearer is the exact x-api-key surface (decision 5)"
    );

    let vertex = dispatch(
        "vertex",
        Some(
            "https://aiplatform.googleapis.com/v1/projects/acme-ai/locations/global/publishers/anthropic/models",
        ),
        "claude-fable-5",
    )
    .await
    .expect("vertex dispatch");
    assert_eq!(
        vertex.provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::CloudBearer,
        "the vertex adapter reports the new CloudBearer surface (decision 5)"
    );

    let endpoint_less = match dispatch("vertex", None, "claude-fable-5").await {
        Err(error) => error,
        Ok(_) => panic!("an endpoint-less vertex profile must refuse construction"),
    };
    assert!(
        endpoint_less.message.contains("project endpoint"),
        "the refusal names the missing endpoint: {}",
        endpoint_less.message
    );
}

/// A scripted gcloud source for the LV2 laws.
#[derive(Default)]
struct ScriptedGcloud {
    responses: StdMutex<std::collections::VecDeque<Result<Vec<u8>, String>>>,
    calls: std::sync::atomic::AtomicUsize,
    account_id: StdMutex<Option<String>>,
}

impl ScriptedGcloud {
    fn push_token(&self, token: &[u8]) {
        if let Ok(mut responses) = self.responses.lock() {
            responses.push_back(Ok(token.to_vec()));
        }
    }

    fn push_failure(&self, reason: &str) {
        if let Ok(mut responses) = self.responses.lock() {
            responses.push_back(Err(reason.to_owned()));
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set_account_id(&self, account_id: &str) {
        *self.account_id.lock().expect("account id") = Some(account_id.into());
    }
}

impl crate::gcloud::GcloudAccessTokenSource for ScriptedGcloud {
    fn active_account_id(&self) -> Result<Option<String>, HaiderError> {
        Ok(self.account_id.lock().expect("account id").clone())
    }

    fn print_access_token(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, HaiderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self
            .responses
            .lock()
            .ok()
            .and_then(|mut responses| responses.pop_front())
        {
            Some(Ok(token)) => Ok(zeroize::Zeroizing::new(token)),
            Some(Err(reason)) => Err(crate::gcloud::gcloud_error(reason)),
            None => Err(crate::gcloud::gcloud_error("script exhausted")),
        }
    }
}

/// LAW (LV2 — the gcloud refresh source): an auth failure on THE vertex
/// gcloud descriptor re-mints the token through the mocked shell-out and
/// PERSISTS it in the vault before the retry; a failing shell-out surfaces
/// the typed gcloud error (vault untouched); and every other ApiKey
/// descriptor keeps the classic non-refreshable auth failure with the
/// source never invoked (both directions).
///
/// MUTATION CHECK: drop the `vault.put` from `refresh_gcloud` (return the
/// fresh token without persisting). Expected RUNTIME failure: the
/// vault-persistence equality below.
#[tokio::test]
async fn lv2_gcloud_refresh_source_refreshes_vault_and_surfaces_failure() {
    let vault = Arc::new(MemoryVault::default());
    let alias = CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS);
    vault
        .put(&alias, b"STALE_GCLOUD_TOKEN_00aa")
        .expect("seed stale token");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let (status_commands, status_receiver) = mpsc::channel(4);
    let gcloud = Arc::new(ScriptedGcloud::default());
    gcloud.set_account_id("synthetic-account@example.invalid");
    gcloud.push_token(b"FRESH_GCLOUD_TOKEN_11bb");
    gcloud.push_failure("gcloud exited with exit status: 1: Reauthentication required");
    let broker = CredentialBroker::new(
        vault.clone() as Arc<dyn Vault>,
        crate::oauth::isolated_oauth_catalog_for_test(),
        Arc::clone(&snapshot),
        status_commands.clone(),
    )
    .expect("credential broker")
    .with_gcloud_source(gcloud.clone() as Arc<dyn crate::gcloud::GcloudAccessTokenSource>)
    .expect("install scripted source before sharing");

    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: "vertex".to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "gcloud access token (auto-refresh)".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let mut descriptor = descriptor;
    let mut identity = api_key_identity("vertex", b"STALE_GCLOUD_TOKEN_00aa");
    identity.account_id = Some("synthetic-account@example.invalid".into());
    descriptor.account_identity = Some(identity);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    accounts.add(descriptor).expect("seed descriptor");
    let descriptor = accounts.get(&alias).expect("stored descriptor").clone();
    let (stop, forced) = watch::channel(false);
    let config = AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone(),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: snapshot.clone(),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(true),
        profile_id: "gcloud-refresh".into(),
        default_model: "unused".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    };
    let task = tokio::spawn(run_account_actor(
        config,
        status_commands,
        status_receiver,
        forced,
        None,
        Arc::new(ProductionProviderModelDiscoverer),
        gcloud.clone(),
        Arc::new(StubAccountClaudeNative::unavailable()),
    ));
    let refreshed = broker
        .refresh_after_auth_failure(&descriptor, None)
        .await
        .expect("gcloud refresh");
    assert_eq!(refreshed.expose_secret(), b"FRESH_GCLOUD_TOKEN_11bb");
    assert_eq!(
        vault
            .resolve(&alias)
            .expect("refreshed vault entry")
            .expose_secret(),
        b"FRESH_GCLOUD_TOKEN_11bb",
        "the refresh PERSISTS in the vault, not just the returned handle"
    );
    assert_eq!(gcloud.calls(), 1);

    // A failing shell-out surfaces honestly and leaves the vault alone.
    let failure = broker
        .refresh_after_auth_failure(&descriptor, None)
        .await
        .expect_err("scripted failure surfaces");
    assert!(
        failure.message.contains("gcloud"),
        "the error names gcloud: {}",
        failure.message
    );
    assert_eq!(
        vault.resolve(&alias).expect("vault entry").expose_secret(),
        b"FRESH_GCLOUD_TOKEN_11bb"
    );

    gcloud.set_account_id("synthetic-other-account@example.invalid");
    gcloud.push_token(b"OTHER_GCLOUD_ACCOUNT_TOKEN_22cc");
    assert!(
        broker
            .refresh_after_auth_failure(&descriptor, None)
            .await
            .is_err(),
        "a changed source must not retry the old account"
    );
    let updated = snapshot
        .lock()
        .expect("current snapshot")
        .iter()
        .find(|row| row.alias == alias)
        .expect("updated descriptor")
        .clone();
    assert_ne!(updated.incarnation, descriptor.incarnation);
    assert_eq!(
        updated
            .account_identity
            .as_ref()
            .and_then(|identity| identity.account_id.as_deref()),
        Some("synthetic-other-account@example.invalid")
    );
    // Every OTHER ApiKey descriptor keeps the classic refusal — and never
    // touches the shell-out source.
    let plain = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new("vertex-key"),
        provider: "vertex".to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "pasted access token".to_owned(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let refused = broker
        .refresh_after_auth_failure(&plain, None)
        .await
        .expect_err("plain keys stay non-refreshable");
    assert!(refused.message.contains("authentication failed"));
    assert_eq!(gcloud.calls(), 3, "the plain-key refusal never shells out");
    stop.send_replace(true);
    task.await.expect("join account actor");
    store.close().await.expect("close store");
}

/// LAW (LA-x, env-bridge half): with `AWS_BEARER_TOKEN_BEDROCK` set and no
/// bedrock descriptor, startup imports the value through the accounts env
/// bridge — deterministic `bedrock-env` alias, active ApiKey descriptor,
/// token in the vault — and an EXISTING bedrock descriptor suppresses the
/// import entirely (an explicit login is never fought). Child-process
/// isolated: the variable is process-global.
///
/// MUTATION CHECK: drop the `import_bedrock_env_bearer` call from
/// `AccountsRuntime::initialize` (the unit here drives the same fn the
/// initialize path calls; the descriptor/vault assertions fail if the
/// import stops importing).
#[tokio::test]
async fn la_env_bridge_imports_aws_bearer_token_bedrock() {
    let token_value = std::path::Path::new("BEDROCK_ENV_SENTINEL_9c3d");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::la_env_bridge_imports_aws_bearer_token_bedrock",
        &[(crate::accounts::BEDROCK_ENV_BEARER_VAR, token_value)],
    ) {
        return;
    }
    let vault: Arc<dyn Vault> = Arc::new(MemoryVault::default());
    let provision = VaultProvision::Available(Arc::clone(&vault));
    let mut accounts = memory_accounts();
    import_bedrock_env_bearer(&mut accounts, &provision);
    let descriptor = accounts
        .list()
        .iter()
        .find(|descriptor| descriptor.provider == "bedrock")
        .cloned()
        .expect("env bridge imported a bedrock descriptor");
    assert_eq!(descriptor.alias.as_str(), "bedrock-env");
    assert_eq!(descriptor.auth_method, AuthMethod::ApiKey);
    assert!(descriptor.active);
    assert_eq!(
        vault
            .resolve(&descriptor.alias)
            .expect("vaulted env token")
            .expose_secret(),
        b"BEDROCK_ENV_SENTINEL_9c3d"
    );

    // Idempotence + suppression: a second boot with the descriptor present
    // imports NOTHING (the existing account is never fought).
    import_bedrock_env_bearer(&mut accounts, &provision);
    assert_eq!(
        accounts
            .list()
            .iter()
            .filter(|descriptor| descriptor.provider == "bedrock")
            .count(),
        1
    );
    // The deterministic alias may already belong to a different provider.
    // Startup must preserve that account and its synthetic vault material.
    let collision_vault: Arc<dyn Vault> = Arc::new(MemoryVault::default());
    collision_vault
        .put(&descriptor.alias, b"synthetic existing key")
        .expect("seed existing account");
    let mut collision = memory_accounts();
    let mut other = descriptor.clone();
    other.provider = "anthropic".into();
    collision.add(other).expect("occupied alias");
    import_bedrock_env_bearer(
        &mut collision,
        &VaultProvision::Available(collision_vault.clone()),
    );
    assert_eq!(collision.list().len(), 1);
    assert_eq!(collision.list()[0].provider, "anthropic");
    assert_eq!(
        collision_vault
            .resolve(&descriptor.alias)
            .expect("existing credential")
            .expose_secret(),
        b"synthetic existing key"
    );
}

/// LAW (G4b login target): `account.login_api` for an enterprise builtin
/// validates through the injected validator AT the profile's stored
/// endpoint WITH the profile's declared default-model spelling — never the
/// global vendor default — and commits the descriptor under the provider.
///
/// MUTATION CHECK: drop the `enterprise_login_target` endpoint from the
/// validator call or route an Anthropic-family builtin through custom catalog
/// validation. Expected RUNTIME failure: the recorded endpoint is `None`, or
/// no committed response/recorded validator call arrives.
#[tokio::test]
async fn enterprise_login_validates_at_the_profile_endpoint_with_its_default_model() {
    #[derive(Default)]
    struct RecordingValidator {
        seen: StdMutex<Vec<(String, String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl CredentialValidator for RecordingValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == "bedrock"
        }

        async fn validate(
            &self,
            provider: &str,
            model: &str,
            _secret: &[u8],
            endpoint: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push((
                    provider.to_owned(),
                    model.to_owned(),
                    endpoint.map(str::to_owned),
                ));
            }
            Ok(ValidatedIdentity {
                identity: "bedrock bearer".into(),
            })
        }
    }

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let vault = MemoryVault::default();
    let validator = RecordingValidator::default();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    let management = ManagementSnapshot::new(
        0,
        Vec::new(),
        vec![enterprise_summary(
            "bedrock",
            Some("https://bedrock-mantle.us-east-1.api.aws/anthropic"),
        )],
    );
    let mut pending: HashMap<String, PendingSecret> = HashMap::new();
    let (sink, mut frames) = channel_sink();
    handle_login(
        &RefreshFenceRegistry::default(),
        &store,
        &mut accounts,
        &vault,
        &validator,
        &snapshot,
        Some(&management),
        &mut login_registry(),
        "profile-bedrock",
        "claude-global-default",
        &mut pending,
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        &HashSet::new(),
        LoginJob {
            command_id: "bedrock-login".to_owned(),
            provider: "bedrock".to_owned(),
            display_alias: Some("bedrock-main".to_owned()),
            validation_model: None,
            replace_existing: false,
            secret: Some(Zeroizing::new(b"BEDROCK_LOGIN_SENTINEL".to_vec())),
            route: LoginRoute {
                request_id: RequestId::new("bedrock-login-request"),
                sink: Arc::clone(&sink),
            },
        },
    )
    .await;
    let frame = frames.try_recv().expect("login response");
    match frame {
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { descriptor },
            ..
        } => {
            assert_eq!(descriptor.provider, "bedrock");
            assert_eq!(descriptor.alias.as_str(), "bedrock-main");
        }
        other => panic!("expected a committed login, got {other:?}"),
    }
    let seen = validator.seen.lock().expect("recorded validations").clone();
    assert_eq!(
        seen,
        vec![(
            "bedrock".to_owned(),
            "anthropic.claude-fable-5".to_owned(),
            Some("https://bedrock-mantle.us-east-1.api.aws/anthropic".to_owned()),
        )],
        "validation runs at the profile endpoint with the profile default model"
    );
    store.close().await.expect("close store");
}

/// LAW (G4b factory route): azure-origin custom profiles route through the
/// `api-key` adapter, non-azure customs keep the TrustedLan custom route,
/// and builtin ids keep the strict Bearer route — the ONE mapping behind
/// `custom_compatible_adapter`, both directions.
#[test]
fn azure_origin_custom_profiles_route_through_the_api_key_header_adapter() {
    use crate::accounts::{CompatibleAdapterRoute, compatible_adapter_route};
    assert_eq!(
        compatible_adapter_route("azure", "https://contoso.openai.azure.com/openai/v1"),
        CompatibleAdapterRoute::Azure
    );
    assert_eq!(
        compatible_adapter_route(
            "my-azure-lane",
            "https://acme.services.ai.azure.com/openai/v1"
        ),
        CompatibleAdapterRoute::Azure
    );
    assert_eq!(
        compatible_adapter_route("vllm-lab", "http://127.0.0.1:8000/v1"),
        CompatibleAdapterRoute::Custom
    );
    assert_eq!(
        compatible_adapter_route("openai-compatible", "https://gateway.example.com/v1"),
        CompatibleAdapterRoute::Builtin
    );
    assert_eq!(
        compatible_adapter_route(
            "vllm-lab",
            "https://contoso.openai.azure.com.evil.example/v1"
        ),
        CompatibleAdapterRoute::Custom,
        "a lookalike host never inherits the azure header mode"
    );
}

/// LAW (LV2, import half — the D-wave pattern): the gcloud ADC discovery
/// candidate imports by RUNNING the (mocked) shell-out — never by copying a
/// credential file — vaults the token under the fixed `vertex-gcloud`
/// alias, commits an active vertex descriptor, and publishes the FULL
/// provider view so a configured vertex profile lights Available in the
/// same stroke; a re-import refreshes the token in place (no duplicate).
/// Child-process isolated: discovery reads the config-dir env override.
///
/// MUTATION CHECK: route the gcloud source through `handle_oauth_import`
/// (drop the dedicated arm). Expected RUNTIME failure: the import errors on
/// the bundle machinery instead of committing the descriptor below.
#[tokio::test]
async fn lv2_gcloud_device_import_vaults_the_token_and_lights_vertex() {
    let fixture_dir = test_store_dir();
    std::fs::write(
        fixture_dir
            .path()
            .join("application_default_credentials.json"),
        b"{\"type\":\"authorized_user\"}",
    )
    .expect("write ADC marker");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::lv2_gcloud_device_import_vaults_the_token_and_lights_vertex",
        &[("HAIDER_GCLOUD_CONFIG_DIR", fixture_dir.path())],
    ) {
        return;
    }

    let candidate = crate::device_discovery::discover_device_candidates(false)
        .into_iter()
        .find(|candidate| candidate.wire.provider == "vertex")
        .expect("gcloud ADC candidate discovered");
    assert!(candidate.wire.import_supported);
    assert_eq!(candidate.wire.source_label, "Google Cloud (gcloud ADC)");

    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let vault: Arc<dyn Vault> = Arc::new(MemoryVault::default());
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
    // A vertex profile whose card already supplied the endpoint: the
    // import is exactly what flips it Available. The registry seeds the
    // builtin vertex profile exactly like daemon initialize does.
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let mut providers = ProviderRegistry::new(
        provider_store,
        crate::provider_registry::initial_provider_profiles(
            &std::collections::BTreeSet::from(["vertex".to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("seeded vertex registry");
    let vertex_models: Vec<String> = haider_provider::VERTEX_SEED_MODELS
        .iter()
        .map(|slug| (*slug).to_owned())
        .collect();
    providers
        .configure(crate::provider_registry::ProviderConfigureInput {
            provider: "vertex".to_owned(),
            api_family: Some(ProviderApiFamilyWire::AnthropicMessages),
            origin: Some(
                "https://aiplatform.googleapis.com/v1/projects/acme-ai/locations/global/publishers/anthropic/models"
                    .to_owned(),
            ),
            auth_requirement: Some(ProviderAuthRequirementWire::ApiKey),
            enabled: true,
            models: vertex_models,
            default_model: Some("claude-fable-5".to_owned()),
            response_open_timeout_ms: None,
            chunk_idle_timeout_ms: None,
            semantic_progress_timeout_ms: None,
            trust: None,
        })
        .expect("configure vertex endpoint");
    let management = ManagementSnapshot::new(
        0,
        Vec::new(),
        providers.summaries(&provider_credential_ready_for_summary(&accounts)),
    );
    let before = management
        .read()
        .expect("pre-import view")
        .providers
        .into_iter()
        .find(|summary| summary.provider == "vertex")
        .expect("vertex summary");
    assert_eq!(
        before.availability,
        haider_rpc::ProviderAvailabilityWire::Unavailable,
        "no credential yet"
    );

    let gcloud = Arc::new(ScriptedGcloud::default());
    gcloud.push_token(b"GCLOUD_IMPORT_TOKEN_31ab");
    gcloud.push_token(b"GCLOUD_REIMPORT_TOKEN_42cd");
    gcloud.push_token(b"GCLOUD_OTHER_ACCOUNT_TOKEN_53de");
    gcloud.set_account_id("synthetic-account@example.invalid");
    let (sink, mut frames) = channel_sink();
    let mut catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(false);
    let job = |command_id: &str, request_id: &str| DeviceImportJob {
        command_id: command_id.to_owned(),
        candidate: candidate.wire.candidate.clone(),
        discovery_disabled: false,
        route: LoginRoute {
            request_id: RequestId::new(request_id),
            sink: Arc::clone(&sink),
        },
    };
    handle_device_import(
        &store,
        &mut accounts,
        Arc::clone(&vault),
        &snapshot,
        Some(&management),
        &mut providers,
        &mut catalog_discoveries,
        &HashSet::new(),
        &RefreshFenceRegistry::default(),
        &HashSet::new(),
        gcloud.clone() as Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
        job("gcloud-import-1", "req-1"),
    )
    .await;
    assert!(catalog_discoveries.is_empty());
    let alias = CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS);
    let first_cache_key = ProviderModelCacheKey::for_account(
        "vertex",
        accounts.get(&alias).expect("first vertex account"),
    );
    let offline_cache_key = ProviderModelCacheKey::public("vertex");
    store
        .put_provider_models(offline_cache_key.clone().into(), "[]".into(), None, 1)
        .await
        .expect("seed vertex cache");
    match frames.try_recv().expect("import response") {
        WireFrame::Response {
            body: ResponseBody::AccountImportDevice { descriptor, .. },
            ..
        } => {
            assert_eq!(descriptor.provider, "vertex");
            assert_eq!(descriptor.alias, alias);
            assert!(descriptor.active);
            assert_eq!(descriptor.auth_method, AuthMethod::ApiKey);
        }
        other => panic!("expected a committed device import, got {other:?}"),
    }
    assert_eq!(
        vault
            .resolve(&alias)
            .expect("vaulted gcloud token")
            .expose_secret(),
        b"GCLOUD_IMPORT_TOKEN_31ab"
    );
    let after = management
        .read()
        .expect("post-import view")
        .providers
        .into_iter()
        .find(|summary| summary.provider == "vertex")
        .expect("vertex summary");
    assert_eq!(
        after.availability,
        haider_rpc::ProviderAvailabilityWire::Available,
        "the imported credential lights the configured vertex profile"
    );

    // Re-import = refresh: same alias, fresh token, still exactly one
    // vertex descriptor.
    handle_device_import(
        &store,
        &mut accounts,
        Arc::clone(&vault),
        &snapshot,
        Some(&management),
        &mut providers,
        &mut catalog_discoveries,
        &HashSet::new(),
        &RefreshFenceRegistry::default(),
        &HashSet::new(),
        gcloud.clone() as Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
        job("gcloud-import-2", "req-2"),
    )
    .await;
    assert!(catalog_discoveries.is_empty());
    match frames.try_recv().expect("re-import response") {
        WireFrame::Response {
            body: ResponseBody::AccountImportDevice { descriptor, .. },
            ..
        } => assert_eq!(descriptor.alias, alias),
        other => panic!("expected a committed re-import, got {other:?}"),
    }
    assert_eq!(
        vault
            .resolve(&alias)
            .expect("refreshed token")
            .expose_secret(),
        b"GCLOUD_REIMPORT_TOKEN_42cd"
    );
    assert_eq!(
        accounts
            .list()
            .iter()
            .filter(|descriptor| descriptor.provider == "vertex")
            .count(),
        1
    );
    assert_eq!(
        ProviderModelCacheKey::for_account(
            "vertex",
            accounts.get(&alias).expect("reimported vertex")
        ),
        first_cache_key,
        "a rotating access token from the same gcloud account keeps the catalog"
    );
    assert!(
        store
            .provider_models(offline_cache_key.clone().into())
            .await
            .expect("offline catalog cache read")
            .is_some()
    );
    gcloud.set_account_id("other-account@example.invalid");
    handle_device_import(
        &store,
        &mut accounts,
        Arc::clone(&vault),
        &snapshot,
        Some(&management),
        &mut providers,
        &mut catalog_discoveries,
        &HashSet::new(),
        &RefreshFenceRegistry::default(),
        &HashSet::new(),
        gcloud.clone() as Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
        Arc::new(PlatformClaudeNativeCredentialStore::default()),
        job("gcloud-import-3", "req-3"),
    )
    .await;
    assert!(matches!(
        frames.try_recv(),
        Ok(WireFrame::Response {
            body: ResponseBody::AccountImportDevice { .. },
            ..
        })
    ));
    assert_ne!(
        ProviderModelCacheKey::for_account(
            "vertex",
            accounts.get(&alias).expect("other vertex account")
        ),
        first_cache_key,
        "changing the gcloud account must re-key its catalog"
    );
    assert!(
        store
            .provider_models(first_cache_key.into())
            .await
            .expect("replaced cache read")
            .is_none()
    );
    assert!(
        store
            .provider_models(offline_cache_key.into())
            .await
            .expect("offline cache read")
            .is_some(),
        "Vertex's offline catalog stays public across account changes"
    );
    store.close().await.expect("close store");
}

/// Records the [`ProviderTuning`] each construction was given, so the W-B
/// web-capability degrade is an OBSERVED build input rather than an
/// inference about a downstream request body.
pub(super) struct TuningRecordingBuilder {
    tunings: StdMutex<Vec<(String, ProviderTuning)>>,
}

impl TuningRecordingBuilder {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            tunings: StdMutex::new(Vec::new()),
        })
    }

    fn recorded(&self) -> Vec<(String, ProviderTuning)> {
        self.tunings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl AccountProviderBuilder for TuningRecordingBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        haider_provider::BUILTIN_PROVIDER_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn build(
        &self,
        _provider: &str,
        _credential: haider_accounts::SecretHandle,
        _model: &str,
        _alias: &CredentialAlias,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        Ok(Arc::new(haider_provider::FakeProvider::new(Vec::new())) as Arc<dyn Provider>)
    }

    fn build_tuned(
        &self,
        _profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        _credential: haider_accounts::SecretHandle,
        _model: &str,
        tuning: &ProviderTuning,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        self.tunings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((descriptor.provider.clone(), tuning.clone()));
        Ok(Arc::new(haider_provider::FakeProvider::new(Vec::new())) as Arc<dyn Provider>)
    }
}

/// LAW (W-B decision 1, "local fallback on refusal" — native half): an
/// ordinary turn is built with `web_tools` ON, so the pair declares its
/// provider-native web tools. Once the session latches the Anthropic
/// server-tool degrade, the NEXT Anthropic turn is built with `web_tools`
/// CLEARED — and the latch is pair-scoped: a session that switches to
/// OpenAI still gets that pair's own native web capability.
///
/// MUTATION CHECK: drop the `tuning.web_tools = false` assignment in
/// `AccountsProviderFactory::resolve_for_turn_with_web`. Expected runtime
/// failure: the third assertion below still sees `web_tools: true`.
#[tokio::test]
async fn anthropic_web_degrade_clears_the_native_declaration_for_anthropic_pairs_only() {
    let vault = Arc::new(MemoryVault::default());
    let anthropic_alias = CredentialAlias::new("anthropic-web-degrade");
    let openai_alias = CredentialAlias::new("openai-web-degrade");
    for alias in [&anthropic_alias, &openai_alias] {
        vault
            .put(alias, b"web-degrade-fixture-secret")
            .unwrap_or_else(|error| panic!("{error:?}"));
    }
    let snapshot = Arc::new(StdMutex::new(vec![
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: anthropic_alias,
            provider: ANTHROPIC_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "anthropic fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
        CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: openai_alias,
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "openai fixture".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        },
    ]));
    let builder = TuningRecordingBuilder::new();
    let factory = AccountsProviderFactory::new(
        snapshot,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::clone(&builder) as Arc<dyn AccountProviderBuilder>,
    );
    let metadata = |provider: &str| haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/haider-web-degrade".into(),
        provider: provider.into(),
        account_alias: None,
        model_catalog_key: None,
        model: "web-test".into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let clean = crate::worker::WebCapabilityDegrade::default();
    let latched = crate::worker::WebCapabilityDegrade {
        anthropic_web_tools: true,
        openai_alpha_search: false,
        disable_hosted_web_tools: false,
    };
    let loom_fenced = crate::worker::WebCapabilityDegrade {
        disable_hosted_web_tools: true,
        ..crate::worker::WebCapabilityDegrade::default()
    };

    factory
        .resolve_for_turn_with_web(&metadata(ANTHROPIC_PROVIDER_NAME), clean)
        .await
        .expect("undegraded anthropic turn");
    factory
        .resolve_for_turn(&metadata(ANTHROPIC_PROVIDER_NAME))
        .await
        .expect("plain resolution keeps the native declaration");
    factory
        .resolve_for_turn_with_web(&metadata(ANTHROPIC_PROVIDER_NAME), latched)
        .await
        .expect("degraded anthropic turn");
    factory
        .resolve_for_turn_with_web(&metadata(OPENAI_PROVIDER_NAME), latched)
        .await
        .expect("the SAME latch on a different pair");
    factory
        .resolve_for_turn_with_web(&metadata(OPENAI_PROVIDER_NAME), loom_fenced)
        .await
        .expect("Loom fence disables hosted search on every pair");

    let recorded = builder.recorded();
    assert_eq!(recorded.len(), 5);
    assert!(
        recorded[0].1.web_tools,
        "an undegraded anthropic turn declares its server web tools"
    );
    assert!(
        recorded[1].1.web_tools,
        "the plain resolution path is unchanged"
    );
    assert!(
        !recorded[2].1.web_tools,
        "a latched session stops declaring the server web tools"
    );
    assert!(
        recorded[3].1.web_tools,
        "the latch is anthropic-scoped: another pair keeps its own native search"
    );
    assert!(
        !recorded[4].1.web_tools,
        "the Loom fence disables provider-hosted web outside the local dispatcher"
    );
}

/// v0.0.938 `account.list_watch` is backed by a change SIGNAL on the
/// management snapshot: every published revision notifies watchers, who then
/// re-read `account.list`. Carrying no descriptors is the point — the signal
/// can never disagree with the snapshot it announces, and removals need no
/// special reconciliation the way a delta stream does.
///
/// MUTATION CHECK (executed): drop the `send_replace` from `publish_accounts`
/// (or from `publish`) and the corresponding half below stops observing a
/// change — a watcher would sit silent through a real mutation, which is
/// exactly the polling-forever bug this replaces.
#[tokio::test]
async fn management_publications_notify_watchers_with_the_new_revision() {
    let snapshot = ManagementSnapshot::new(7, Vec::new(), Vec::new());
    let mut watcher = snapshot.subscribe();

    // Subscribing sees the CURRENT revision, so a watcher that races a
    // mutation observes it rather than missing it.
    assert_eq!(*watcher.borrow_and_update(), 7);

    // An accounts-only publication notifies with the new revision.
    snapshot.publish_accounts(8, Vec::new());
    watcher
        .changed()
        .await
        .expect("accounts publication notifies");
    assert_eq!(*watcher.borrow_and_update(), 8);

    // A full publication (descriptors + providers) notifies too.
    snapshot.publish(9, Vec::new(), Vec::new(), HashMap::new(), HashMap::new());
    watcher.changed().await.expect("full publication notifies");
    assert_eq!(*watcher.borrow_and_update(), 9);

    // A burst collapses to the NEWEST revision rather than queueing stale
    // frames: the watcher reads latest-wins after one wake.
    snapshot.publish_accounts(10, Vec::new());
    snapshot.publish_accounts(11, Vec::new());
    watcher.changed().await.expect("burst notifies");
    assert_eq!(
        *watcher.borrow_and_update(),
        11,
        "a burst collapses to the newest revision"
    );

    // The snapshot read agrees with the announced revision.
    assert_eq!(snapshot.read().expect("view").revision, 11);
}

struct ManagementWatchFrameSink {
    refuse_signal: bool,
    frames: StdMutex<Vec<haider_rpc::WireFrame>>,
    closed: std::sync::atomic::AtomicBool,
    signal_attempted: tokio::sync::Notify,
}

impl crate::session_hub::FrameSink for ManagementWatchFrameSink {
    fn try_send(
        &self,
        frame: haider_rpc::WireFrame,
    ) -> Result<(), crate::session_hub::FrameSendError> {
        if matches!(frame, haider_rpc::WireFrame::AccountsChanged { .. }) {
            self.signal_attempted.notify_one();
            if self.refuse_signal {
                return Err(crate::session_hub::FrameSendError);
            }
        }
        self.frames.lock().expect("frames").push(frame);
        Ok(())
    }

    fn close_after_required_delivery_failure(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// MUTATION: omit the transport close after refusing a management signal.
/// The client then keeps an accepted watch that can no longer notify it.
/// A delivered signal is a negative control: its connection stays open.
#[tokio::test]
async fn management_watch_closes_after_required_signal_refusal() {
    for refuse_signal in [false, true] {
        let root = tempfile::tempdir().expect("temp store");
        let store = SqliteStoreHandle::open(root.path())
            .await
            .expect("store opens");
        let hub = crate::session_hub::SessionHub::new(
            store.clone(),
            crate::session_hub::SessionHubConfig::default(),
        )
        .expect("hub opens");
        let management = crate::accounts::ManagementSnapshot::new(0, Vec::new(), Vec::new());
        hub.install_accounts(crate::accounts::AccountsFacade {
            login: None,
            oauth: None,
            snapshot: Arc::new(StdMutex::new(Vec::new())),
            management: management.clone(),
            vault_supported: false,
            discovery_disabled: true,
            device_discovery: crate::accounts::DeviceDiscoverySnapshot::new(false),
            sources: Arc::new(StdMutex::new(Vec::new())),
            vault: None,
        })
        .expect("accounts install");
        let sink = Arc::new(ManagementWatchFrameSink {
            refuse_signal,
            frames: StdMutex::new(Vec::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
            signal_attempted: tokio::sync::Notify::new(),
        });
        let connection = hub
            .open_connection(
                std::collections::BTreeSet::from([haider_rpc::Capability::View]),
                sink.clone(),
                crate::accounts::ConnectionTransport::LocalSameUid,
            )
            .expect("watch connection opens");
        connection
            .request(
                haider_rpc::RequestId::new("management-watch"),
                haider_rpc::RequestBody::AccountListWatch {},
            )
            .await
            .expect("watch registers");
        assert!(sink.frames.lock().expect("frames").iter().any(|frame| {
            matches!(
                frame,
                haider_rpc::WireFrame::Response {
                    body: haider_rpc::ResponseBody::AccountListWatch { accepted: true },
                    ..
                }
            )
        }));
        assert!(!sink.closed.load(std::sync::atomic::Ordering::Acquire));
        management.publish_accounts(1, Vec::new());
        tokio::time::timeout(Duration::from_secs(5), sink.signal_attempted.notified())
            .await
            .expect("publication attempts delivery");
        assert_eq!(
            sink.closed.load(std::sync::atomic::Ordering::Acquire),
            refuse_signal
        );
        assert_eq!(
            sink.frames.lock().expect("frames").iter().any(|frame| {
                matches!(
                    frame,
                    haider_rpc::WireFrame::AccountsChanged { revision: 1 }
                )
            }),
            !refuse_signal
        );
        connection.close().await.expect("watch connection closes");
        hub.shutdown().await.expect("hub stops");
        store.close().await.expect("store closes");
    }
}

/// PER-TURN CREDENTIAL RESOLUTION (R6/R8, pinned v0.0.938): every logical
/// turn resolves its provider's CURRENTLY-ACTIVE credential from live account
/// state. Making a different account active takes effect on the very next
/// turn — no daemon restart, no session restart, for OAuth and API keys
/// alike. The invariant was documented on `ProviderFactory` and relied on by
/// clients, but nothing pinned the ACCOUNT half of it (model selection is
/// pinned separately), so a cached resolution could have regressed silently.
///
/// MUTATION CHECK (executed): resolve once and reuse that result for later
/// turns (any caching of the resolved account in the factory) and the second
/// assertion fails — the turn would keep spending the old credential after
/// the operator switched.
#[tokio::test]
async fn each_turn_resolves_the_currently_active_account() {
    let provider = "switch-fixture";
    let first = CredentialAlias::new("switch-first");
    let second = CredentialAlias::new("switch-second");
    let descriptor = |alias: &CredentialAlias, active: bool| CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: provider.to_owned(),
        base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
        auth_method: AuthMethod::ApiKey,
        identity: format!("{alias} fixture"),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };

    let vault = Arc::new(MemoryVault::default());
    vault.put(&first, b"first-secret").expect("seed first");
    vault.put(&second, b"second-secret").expect("seed second");

    // Both accounts exist on the same provider; the FIRST is active.
    let snapshot = Arc::new(StdMutex::new(vec![
        descriptor(&first, true),
        descriptor(&second, false),
    ]));
    // The provider must be a registered profile for an adapter to exist; the
    // account choice is what this pin is about, not the adapter.
    let summary = ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: provider.to_owned(),
        api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
        endpoint: Some("http://127.0.0.1:11434/v1".to_owned()),
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: vec!["llama-fixture".to_owned()],
        model_details: vec![ModelDetailWire {
            source: None,
            name: "llama-fixture".to_owned(),
            display_name: None,
            context_window: Some(131_072),
            max_output_tokens: Some(16_384),
            max_output_tokens_source: None,
            supported_efforts: Vec::new(),
            default_effort: None,
            supported_speeds: Vec::new(),
            supports_thinking_type: None,
            supports_vision: None,
        }],
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Unknown,
        auth_methods: vec![AuthMethod::ApiKey],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: Some("llama-fixture".to_owned()),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    };
    let management =
        ManagementSnapshot::new(0, snapshot.lock().expect("snapshot").clone(), vec![summary]);
    let factory = AccountsProviderFactory::new_with_management(
        Arc::clone(&snapshot),
        management,
        VaultProvision::Available(vault as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/switch-fixture".to_owned(),
        provider: provider.to_owned(),
        account_alias: None,
        model_catalog_key: None,
        model: "llama-fixture".to_owned(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };

    let turn_one = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("first turn resolves");
    assert_eq!(
        turn_one.account_alias.as_deref(),
        Some(first.as_str()),
        "the first turn uses the active account"
    );

    // The operator switches the active account (what account.set_active
    // publishes). Nothing else changes — no restart, same session.
    {
        let mut accounts = snapshot.lock().expect("snapshot");
        for entry in accounts.iter_mut() {
            entry.active = entry.alias == second;
        }
    }

    let turn_two = factory
        .resolve_for_turn(&metadata)
        .await
        .expect("second turn resolves");
    assert_eq!(
        turn_two.account_alias.as_deref(),
        Some(second.as_str()),
        "the NEXT turn already uses the newly active account — no restart"
    );
}

fn linked_source_jwt(payload: &serde_json::Value) -> String {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let body = engine.encode(payload.to_string().as_bytes());
    let signature = engine.encode(b"fixture-signature");
    format!("{header}.{body}.{signature}")
}

pub(super) fn write_linked_codex_source(root: &std::path::Path, account_id: &str, email: &str) {
    std::fs::create_dir_all(root).expect("create Codex root");
    let access = linked_source_jwt(&serde_json::json!({
        "exp": 4_102_444_800u64,
        "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
    }));
    let id = linked_source_jwt(&serde_json::json!({
        "email": email,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id,
            "chatgpt_plan_type": "pro"
        }
    }));
    let document = serde_json::json!({
        "account_id": account_id,
        "last_refresh": "2026-09-03T12:34:56Z",
        "tokens": {
            "access_token": access,
            "id_token": id,
            "refresh_token": "REFRESH_THIS_MUST_NEVER_ENTER_A_LINKED_BUNDLE"
        }
    });
    std::fs::write(
        root.join("auth.json"),
        serde_json::to_vec(&document).expect("encode Codex source"),
    )
    .expect("write Codex source");
}

#[test]
fn source_reconciliation_links_every_codex_root_without_owning_refresh_rotation() {
    let profile = test_store_dir();
    let first_root = profile.path().join("codex-one");
    let second_root = profile.path().join("codex-two");
    let third_root = profile.path().join("codex-three-same-identity");
    let claude_one = profile.path().join("claude-one");
    let claude_two = profile.path().join("claude-two");
    let keyring_root = profile.path().join("codex-keyring");
    let auto_root = profile.path().join("codex-auto");
    let ephemeral_root = profile.path().join("codex-ephemeral");
    write_linked_codex_source(&first_root, "acct-source-one", "one@example.test");
    write_linked_codex_source(&second_root, "acct-source-two", "two@example.test");
    write_linked_codex_source(&third_root, "acct-source-one", "one@example.test");
    for root in [&claude_one, &claude_two] {
        std::fs::create_dir_all(root).expect("create Claude root");
        std::fs::write(root.join(".credentials.json"), CLAUDE_IMPORT_FIXTURE)
            .expect("write Claude source");
    }
    for (root, mode) in [
        (&keyring_root, "keyring"),
        (&auto_root, "auto"),
        (&ephemeral_root, "ephemeral"),
    ] {
        std::fs::create_dir_all(root).expect("create non-file root");
        std::fs::write(
            root.join("config.toml"),
            format!("cli_auth_credentials_store = \"{mode}\"\n"),
        )
        .expect("write store mode");
    }

    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    for (root, label) in [
        (&first_root, "Codex one"),
        (&second_root, "Codex two"),
        (&third_root, "Codex same identity"),
        (&keyring_root, "Codex keyring"),
        (&auto_root, "Codex auto"),
        (&ephemeral_root, "Codex ephemeral"),
    ] {
        registry
            .enroll(CredentialSourceKind::CodexHome, root, Some(label))
            .expect("enroll Codex source");
    }
    for (root, label) in [(&claude_one, "Claude one"), (&claude_two, "Claude two")] {
        registry
            .enroll(CredentialSourceKind::ClaudeFile, root, Some(label))
            .expect("enroll Claude source");
    }
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reconcile sources");

    assert_eq!(registry.records().len(), 8);
    assert_eq!(accounts.list().len(), 5);
    assert_eq!(
        accounts
            .list()
            .iter()
            .filter(|descriptor| descriptor.active)
            .count(),
        2,
        "each provider retains exactly one active account"
    );
    let active = accounts
        .active_for_provider(OPENAI_OAUTH_PROVIDER_NAME)
        .expect("active linked account")
        .alias
        .clone();
    let first_generation = accounts.list().to_vec();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("repeat reconcile");
    assert_eq!(
        accounts.list(),
        first_generation,
        "an unchanged scan must not synthesize a newer descriptor generation"
    );
    assert_eq!(
        accounts
            .active_for_provider(OPENAI_OAUTH_PROVIDER_NAME)
            .expect("stable active linked account")
            .alias,
        active,
        "periodic scans must not oscillate the selected account"
    );

    let first_record = registry
        .records()
        .iter()
        .find(|record| record.root == std::fs::canonicalize(&first_root).expect("canonical root"))
        .cloned()
        .expect("first source record");
    let before_rollback = accounts
        .get(&CredentialAlias::new(
            first_record.account_alias.as_deref().expect("source alias"),
        ))
        .cloned()
        .expect("linked descriptor");
    let auth_path = first_root.join("auth.json");
    let mut restored: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&auth_path).expect("read source for rollback fixture"),
    )
    .expect("decode rollback fixture");
    restored["last_refresh"] = serde_json::Value::String("2025-01-01T00:00:00Z".into());
    std::fs::write(
        &auth_path,
        serde_json::to_vec(&restored).expect("encode rollback fixture"),
    )
    .expect("write rollback fixture");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reject older generation");
    assert_eq!(
        accounts
            .get(&before_rollback.alias)
            .expect("descriptor after older source"),
        &before_rollback,
        "an older source generation must never roll the account backward"
    );
    assert_eq!(
        registry
            .records()
            .iter()
            .find(|record| record.id == first_record.id)
            .and_then(|record| record.last_refreshed_at_ms),
        first_record.last_refreshed_at_ms
    );

    for record in registry.records().iter().filter(|record| {
        record.kind == CredentialSourceKind::CodexHome
            && record.store_mode == haider_accounts::CredentialStoreMode::File
    }) {
        let material =
            crate::device_discovery::read_linked_source(record).expect("read linked Codex source");
        let encoded = material.encoded_bundle.expect("access-only bundle");
        let bundle = haider_accounts::OAuthTokenBundleV1::decode(&encoded)
            .expect("decode access-only bundle");
        assert!(
            bundle.refresh_token().is_none(),
            "linked sources never copy the origin refresh token"
        );
        assert_eq!(
            record.last_refreshed_at_ms,
            Some(1_788_438_896_000),
            "source-declared last_refresh wins over filesystem mtime"
        );
    }
    assert_eq!(
        registry
            .records()
            .iter()
            .filter(|record| record.kind == CredentialSourceKind::ClaudeFile)
            .filter(|record| record.health == CredentialSourceHealth::RequiresOriginClient)
            .count(),
        2,
        "each Claude file root remains a distinct read-only account"
    );
    let keyring_root = std::fs::canonicalize(&keyring_root).expect("canonical keyring root");
    let keyring = registry
        .records()
        .iter()
        .find(|record| record.root == keyring_root)
        .expect("keyring source");
    assert_eq!(
        keyring.store_mode,
        haider_accounts::CredentialStoreMode::Keyring
    );
    assert_eq!(keyring.health, CredentialSourceHealth::RequiresOriginClient);
    assert!(keyring.account_alias.is_none());
    for mode in [
        haider_accounts::CredentialStoreMode::Auto,
        haider_accounts::CredentialStoreMode::Ephemeral,
    ] {
        let record = registry
            .records()
            .iter()
            .find(|record| record.store_mode == mode)
            .expect("non-file source");
        assert_eq!(record.health, CredentialSourceHealth::RequiresOriginClient);
        assert!(record.account_alias.is_none());
    }

    let first_alias = registry
        .records()
        .iter()
        .find(|record| record.root == std::fs::canonicalize(&first_root).expect("canonical root"))
        .and_then(|record| record.account_alias.as_deref())
        .map(CredentialAlias::new)
        .expect("first linked alias");
    std::fs::remove_file(first_root.join("auth.json")).expect("remove source credential");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("source-gone reconcile");
    assert_eq!(
        accounts.get(&first_alias).expect("retained account").status,
        CredentialStatus::NeedsAttention {
            reason: CredentialAttentionReason::SourceGone,
        },
        "a vanished credential remains visible as source-gone"
    );
}

#[tokio::test]
async fn credential_source_watcher_observes_atomic_origin_rotation() {
    let period = source_reconcile_period("watch-profile");
    assert_eq!(period, source_reconcile_period("watch-profile"));
    assert!(period >= SOURCE_RECONCILE_BASE);
    assert!(
        period <= SOURCE_RECONCILE_BASE + Duration::from_millis(SOURCE_RECONCILE_JITTER_MAX_MS)
    );

    let profile = test_store_dir();
    let root = profile.path().join("watched-codex");
    write_linked_codex_source(&root, "acct-watch", "watch@example.test");
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::CodexHome, &root, Some("watched"))
        .expect("enroll source");
    let registry = Arc::new(StdMutex::new(registry));
    let (changed_tx, mut changed_rx) = watch::channel(0_u64);
    let mut watcher = CredentialSourceWatcher::new(&registry, changed_tx);
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        watcher.wait_for_initial_scan(),
    )
    .await
    .expect("watcher captures initial source fingerprint");

    write_linked_codex_source(&root, "acct-watch", "rotated@example.test");
    // Await the recorded source change independently of watcher scheduling.
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, changed_rx.changed())
        .await
        .expect("watch deadline")
        .expect("watch signal");
    assert!(*changed_rx.borrow_and_update() > 0);
}

// ──────────── linked Grok CLI / Kimi Code roots (970, layer B) ─────────────

/// The origin refresh token every fixture carries. Layer B must never copy
/// it: `auth.x.ai` and the Kimi token endpoint both rotate with single-holder
/// reuse detection, so a second spender breaks the origin CLI's next refresh.
const ORIGIN_REFRESH_MARKER: &str = "REFRESH_THIS_MUST_NEVER_ENTER_A_LINKED_BUNDLE";

pub(super) fn write_linked_grok_source(root: &std::path::Path, user_id: &str, email: &str) {
    std::fs::create_dir_all(root).expect("create Grok root");
    let document = serde_json::json!({
        "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
            "key": "grok-access-token-fixture",
            "refresh_token": ORIGIN_REFRESH_MARKER,
            "expires_at": "2099-01-01T00:00:00Z",
            "create_time": "2026-09-01T00:00:00Z",
            "auth_mode": "oidc",
            "user_id": user_id,
            "email": email,
        },
        "xai::api_key": {
            "key": "grok-api-key-fixture",
            "auth_mode": "api_key",
            "user_id": "api-key-user",
        }
    });
    std::fs::write(
        root.join("auth.json"),
        serde_json::to_vec(&document).expect("encode Grok source"),
    )
    .expect("write Grok source");
}

pub(super) fn write_linked_kimi_source(
    root: &std::path::Path,
    access_token: &str,
    file_name: &str,
) {
    let directory = root.join("credentials");
    std::fs::create_dir_all(&directory).expect("create Kimi credentials dir");
    let document = serde_json::json!({
        "access_token": access_token,
        "refresh_token": ORIGIN_REFRESH_MARKER,
        "expires_at": 4_102_444_800u64,
        "expires_in": 3_600u64,
        "scope": "openid offline_access",
        "token_type": "Bearer",
    });
    std::fs::write(
        directory.join(file_name),
        serde_json::to_vec(&document).expect("encode Kimi source"),
    )
    .expect("write Kimi source");
}

fn kimi_rewrite_with_mtime_mints_incarnation(
    first: std::time::SystemTime,
    second: std::time::SystemTime,
) {
    let profile = test_store_dir();
    let root = profile.path().join("kimi-source");
    let file = root.join("credentials/kimi-code.json");
    let write = |access: &str, modified: std::time::SystemTime| {
        write_linked_kimi_source(&root, access, "kimi-code.json");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .expect("open source")
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("set source mtime");
    };
    write("synthetic-A", first);
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::KimiCodeHome, &root, None)
        .expect("enroll source");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("A scan");
    let first = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    write("synthetic-B", second);
    reconcile_credential_sources(&mut registry, &mut accounts).expect("B scan");
    assert!(
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .incarnation
            > first
    );
}

#[test]
fn linked_kimi_equal_mtime_rewrite_mints_incarnation() {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    kimi_rewrite_with_mtime_mints_incarnation(time, time);
}

#[test]
fn linked_kimi_zero_mtime_rewrite_mints_incarnation() {
    kimi_rewrite_with_mtime_mints_incarnation(std::time::UNIX_EPOCH, std::time::UNIX_EPOCH);
}

#[test]
#[cfg(unix)]
fn linked_kimi_unrepresentable_mtime_rewrite_mints_incarnation() {
    let time = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
    kimi_rewrite_with_mtime_mints_incarnation(time, time);
}

#[test]
fn linked_kimi_nanosecond_mtime_collision_mints_incarnation() {
    let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    kimi_rewrite_with_mtime_mints_incarnation(
        base + std::time::Duration::from_nanos(100),
        base + std::time::Duration::from_nanos(200),
    );
}

#[test]
fn vanished_linked_source_reappearing_with_identical_bytes_keeps_a_new_incarnation() {
    let profile = test_store_dir();
    let root = profile.path().join("kimi-source");
    let file = root.join("credentials/kimi-code.json");
    write_linked_kimi_source(&root, "synthetic-A", "kimi-code.json");
    let bytes = std::fs::read(&file).expect("read original credential bytes");
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::KimiCodeHome, &root, None)
        .expect("enroll source");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("initial scan");
    let original = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    std::fs::remove_file(&file).expect("remove source file");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("missing scan");
    let vanished = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    assert!(vanished > original);
    assert!(
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .credential_digest
            .is_none()
    );
    reconcile_credential_sources(&mut registry, &mut accounts).expect("repeat missing scan");
    assert_eq!(
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .incarnation,
        vanished
    );
    std::fs::write(&file, bytes).expect("restore same credential bytes");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("return scan");
    assert!(
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .incarnation
            > vanished,
        "re-adoption after a missing source is another unproven intake"
    );
}

#[test]
fn partial_linked_source_preserves_incarnation_until_a_different_intake() {
    let profile = test_store_dir();
    let root = profile.path().join("kimi-source");
    let file = root.join("credentials/kimi-code.json");
    write_linked_kimi_source(&root, "synthetic-A", "kimi-code.json");
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::KimiCodeHome, &root, None)
        .expect("enroll source");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("initial scan");
    let original = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    std::fs::write(&file, b"{").expect("partial rewrite");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("invalid scan");
    let invalidated = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    assert_eq!(
        invalidated, original,
        "a partial write is not an account replacement"
    );
    reconcile_credential_sources(&mut registry, &mut accounts).expect("repeat invalid scan");
    assert_eq!(
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .incarnation,
        invalidated
    );
    write_linked_kimi_source(&root, "synthetic-B", "kimi-code.json");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("recovered scan");
    let recovered = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present");
    assert!(recovered.incarnation > original);
    assert!(recovered.credential_digest.is_some());
}

#[test]
fn linked_codex_retained_last_refresh_mints_for_different_account() {
    let profile = test_store_dir();
    let root = profile.path().join("codex-source");
    write_linked_codex_source(&root, "workspace-A", "a@example.test");
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::CodexHome, &root, None)
        .expect("enroll source");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("A scan");
    let first = accounts
        .active_for_provider(OPENAI_OAUTH_PROVIDER_NAME)
        .expect("linked account remains present")
        .incarnation;
    write_linked_codex_source(&root, "workspace-B", "b@example.test");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("B scan");
    assert!(
        accounts
            .active_for_provider(OPENAI_OAUTH_PROVIDER_NAME)
            .expect("linked account remains present")
            .incarnation
            > first
    );
}

/// The operator vocabulary for `haider account source add`. Every durable
/// kind name plus its short alias resolves; anything else is refused.
#[test]
fn source_kind_vocabulary_covers_every_enrolled_kind() {
    for (input, expected) in [
        ("codex", CredentialSourceKind::CodexHome),
        ("codex_home", CredentialSourceKind::CodexHome),
        ("claude", CredentialSourceKind::ClaudeFile),
        ("claude_file", CredentialSourceKind::ClaudeFile),
        ("grok", CredentialSourceKind::GrokHome),
        ("grok_home", CredentialSourceKind::GrokHome),
        ("kimi", CredentialSourceKind::KimiCodeHome),
        ("kimi_code_home", CredentialSourceKind::KimiCodeHome),
    ] {
        assert_eq!(parse_source_kind(input), Some(expected), "{input}");
        assert_eq!(source_provider(expected), source_provider(expected));
    }
    for rejected in ["", "keychain", "grok_cli", "kimi-code", "codexhome"] {
        assert_eq!(parse_source_kind(rejected), None, "{rejected}");
    }
    assert_eq!(
        source_provider(CredentialSourceKind::GrokHome),
        GROK_OAUTH_PROVIDER_NAME
    );
    assert_eq!(
        source_provider(CredentialSourceKind::KimiCodeHome),
        KIMI_OAUTH_PROVIDER_NAME
    );
}

/// LAW: three origin roots (Grok, current Kimi Code, legacy Kimi) link as
/// three distinct accounts in ONE reconcile pass, keep their aliases across a
/// rescan, never copy an origin refresh token, and do not perturb an
/// already-linked Codex root. A legacy root with no readable credential
/// stays honestly `requires_origin_client` instead of inventing an account.
#[test]
fn source_reconciliation_links_grok_and_both_kimi_roots_without_owning_refresh_rotation() {
    let profile = test_store_dir();
    let codex_root = profile.path().join("codex-home");
    write_linked_codex_source(&codex_root, "acct-codex", "codex@example.test");

    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::CodexHome, &codex_root, Some("Codex"))
        .expect("enroll Codex root");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("codex-only reconcile");
    let codex_before = accounts.list().to_vec();
    assert_eq!(codex_before.len(), 1);

    let grok_root = profile.path().join("grok-home");
    let kimi_root = profile.path().join("kimi-code-home");
    let kimi_legacy = profile.path().join("kimi-legacy");
    let kimi_keyring_only = profile.path().join("kimi-keyring-only");
    write_linked_grok_source(&grok_root, "user-grok", "pilot@example.test");
    write_linked_kimi_source(&kimi_root, "kimi-access-current", "kimi-code.json");
    write_linked_kimi_source(
        &kimi_legacy,
        "kimi-access-legacy",
        "kimi-code-env-0123456789abcdef.json",
    );
    std::fs::create_dir_all(&kimi_keyring_only).expect("create keyring-only Kimi root");

    registry
        .enroll(CredentialSourceKind::GrokHome, &grok_root, Some("Grok CLI"))
        .expect("enroll Grok root");
    for (root, label) in [
        (&kimi_root, "Kimi Code default"),
        (&kimi_legacy, "Kimi Code legacy default"),
        (&kimi_keyring_only, "Kimi Code keyring only"),
    ] {
        registry
            .enroll(CredentialSourceKind::KimiCodeHome, root, Some(label))
            .expect("enroll Kimi root");
    }
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reconcile every root");

    assert_eq!(registry.records().len(), 5);
    assert_eq!(
        accounts.list().len(),
        4,
        "Codex + Grok + two readable Kimi roots"
    );
    assert_eq!(
        accounts
            .get(&codex_before[0].alias)
            .expect("Codex descriptor survives the new kinds"),
        &codex_before[0],
        "adding Grok/Kimi roots must not perturb an existing linked account"
    );

    fn record_for(
        registry: &CredentialSourceRegistry,
        root: &std::path::Path,
    ) -> CredentialSourceRecord {
        let canonical = std::fs::canonicalize(root).expect("canonical root");
        registry
            .records()
            .iter()
            .find(|record| record.root == canonical)
            .cloned()
            .expect("enrolled record")
    }

    let grok = record_for(&registry, &grok_root);
    assert_eq!(grok.health, CredentialSourceHealth::Ready);
    assert_eq!(grok.store_mode, haider_accounts::CredentialStoreMode::File);
    assert_eq!(grok.refresh_owner.as_str(), "grok_cli");
    assert_eq!(grok.access_expires_at_ms, Some(4_070_908_800_000));
    let grok_alias = grok.account_alias.clone().expect("Grok alias");
    assert!(grok_alias.starts_with("grok-"), "{grok_alias}");
    let grok_descriptor = accounts
        .get(&CredentialAlias::new(&grok_alias))
        .expect("Grok descriptor");
    assert_eq!(grok_descriptor.provider, GROK_OAUTH_PROVIDER_NAME);
    assert_eq!(grok_descriptor.auth_method, AuthMethod::OAuth);
    assert_eq!(grok_descriptor.identity, "pilot@example.test");
    assert_eq!(grok_descriptor.status, CredentialStatus::Ok);

    for root in [&kimi_root, &kimi_legacy] {
        let record = record_for(&registry, root);
        assert_eq!(record.health, CredentialSourceHealth::Ready);
        assert_eq!(record.refresh_owner.as_str(), "kimi_cli");
        assert_eq!(record.access_expires_at_ms, Some(4_102_444_800_000));
        let alias = record.account_alias.clone().expect("Kimi alias");
        assert!(alias.starts_with("kimi-"), "{alias}");
        let descriptor = accounts
            .get(&CredentialAlias::new(&alias))
            .expect("Kimi descriptor");
        assert_eq!(descriptor.provider, KIMI_OAUTH_PROVIDER_NAME);
    }
    let current_identity = record_for(&registry, &kimi_root)
        .account_alias
        .and_then(|alias| accounts.get(&CredentialAlias::new(&alias)).cloned())
        .and_then(|descriptor| descriptor.account_identity)
        .and_then(|identity| identity.account_id)
        .expect("current Kimi coordinate");
    let legacy_identity = record_for(&registry, &kimi_legacy)
        .account_alias
        .and_then(|alias| accounts.get(&CredentialAlias::new(&alias)).cloned())
        .and_then(|descriptor| descriptor.account_identity)
        .and_then(|identity| identity.account_id)
        .expect("legacy Kimi coordinate");
    assert_ne!(
        current_identity, legacy_identity,
        "two Kimi roots are two accounts, never one merged login"
    );

    let keyring_only = record_for(&registry, &kimi_keyring_only);
    assert_eq!(
        keyring_only.health,
        CredentialSourceHealth::RequiresOriginClient,
        "a root whose login Haider cannot enumerate stays honest"
    );
    assert!(
        keyring_only.account_alias.is_none(),
        "an unreadable root must never invent an account"
    );

    // The load-bearing invariant, through the durable records.
    for record in registry
        .records()
        .iter()
        .filter(|record| record.health == CredentialSourceHealth::Ready)
    {
        let material =
            crate::device_discovery::read_linked_source(record).expect("read linked source");
        let encoded = material.encoded_bundle.expect("access-only bundle");
        let bundle = haider_accounts::OAuthTokenBundleV1::decode(&encoded).expect("decode bundle");
        assert!(
            bundle.refresh_token().is_none(),
            "{} must never own refresh rotation",
            record.kind.as_str()
        );
        assert!(
            !encoded
                .windows(ORIGIN_REFRESH_MARKER.len())
                .any(|window| window == ORIGIN_REFRESH_MARKER.as_bytes()),
            "the origin refresh token must not survive into the bundle bytes"
        );
    }

    // A rescan is idempotent: same aliases, same descriptor generation.
    let generation = accounts.list().to_vec();
    let aliases = registry
        .records()
        .iter()
        .map(|record| (record.id.clone(), record.account_alias.clone()))
        .collect::<Vec<_>>();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("rescan");
    assert_eq!(accounts.list(), generation);
    assert_eq!(
        registry
            .records()
            .iter()
            .map(|record| (record.id.clone(), record.account_alias.clone()))
            .collect::<Vec<_>>(),
        aliases,
        "aliases are stable across a rescan"
    );

    // A rotated Kimi token keeps ONE account with the same alias.
    write_linked_kimi_source(&kimi_root, "kimi-access-rotated", "kimi-code.json");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("rotation rescan");
    assert_eq!(
        record_for(&registry, &kimi_root).account_alias,
        aliases
            .iter()
            .find(|(id, _)| *id == record_for(&registry, &kimi_root).id)
            .and_then(|(_, alias)| alias.clone()),
        "a token rotation must not re-alias the account"
    );
}

/// LAW: a LINKED row and a Haider-NATIVE login for the same provider are two
/// separate accounts. Read-through resolution of the linked alias yields an
/// access-only bundle; the native alias keeps its own Haider-owned refresh
/// credential, and neither touches the other's material.
#[test]
fn linked_and_native_grok_accounts_coexist_without_sharing_alias_or_credential() {
    let profile = test_store_dir();
    let grok_root = profile.path().join("grok-home");
    write_linked_grok_source(&grok_root, "user-linked", "linked@example.test");

    let inner = Arc::new(MemoryVault::new()) as Arc<dyn Vault>;
    let native_alias = CredentialAlias::new("grok-oauth");
    let native_bundle = haider_accounts::OAuthTokenBundleV1::new(
        GROK_OAUTH_PROVIDER_NAME.to_owned(),
        "https://auth.x.ai".to_owned(),
        "b1a00492-073a-47ea-816f-4c329264a828".to_owned(),
        None,
        "Bearer".to_owned(),
        zeroize::Zeroizing::new(b"native-access-token".to_vec()),
        Some(zeroize::Zeroizing::new(
            b"native-haider-owned-refresh".to_vec(),
        )),
        4_102_444_800_000,
        None,
        Vec::new(),
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "native-subject".to_owned(),
            display_identity: "SuperGrok/X Premium subscription".to_owned(),
        },
        7,
    )
    .expect("native bundle");
    inner
        .put(
            &native_alias,
            &native_bundle.encode().expect("encode native bundle"),
        )
        .expect("vault the native login");

    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::GrokHome, &grok_root, Some("Grok CLI"))
        .expect("enroll Grok root");
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: native_alias.clone(),
            provider: GROK_OAUTH_PROVIDER_NAME.to_owned(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "SuperGrok/X Premium subscription".to_owned(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("native descriptor");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reconcile beside native");

    let linked_alias = registry.records()[0]
        .account_alias
        .clone()
        .map(CredentialAlias::new)
        .expect("linked alias");
    assert_ne!(linked_alias, native_alias, "aliases never collide");
    assert!(
        accounts
            .get(&native_alias)
            .expect("native descriptor survives")
            .active,
        "the linked row must not steal the active selection"
    );
    assert!(
        !accounts
            .get(&linked_alias)
            .expect("linked descriptor")
            .active
    );

    let vault = SourceLinkedVault::new(Arc::clone(&inner), Arc::new(StdMutex::new(registry)));
    let linked = haider_accounts::OAuthTokenBundleV1::decode(
        vault
            .resolve(&linked_alias)
            .expect("resolve linked alias")
            .expose_secret(),
    )
    .expect("decode linked bundle");
    assert!(
        linked.refresh_token().is_none(),
        "the linked row never carries a refresh credential"
    );
    assert_eq!(linked.provider_id, GROK_OAUTH_PROVIDER_NAME);

    let native = haider_accounts::OAuthTokenBundleV1::decode(
        vault
            .resolve(&native_alias)
            .expect("resolve native alias")
            .expose_secret(),
    )
    .expect("decode native bundle");
    assert_eq!(
        native.refresh_token(),
        Some(b"native-haider-owned-refresh".as_slice()),
        "the Haider-owned login keeps its own refresh credential"
    );
    assert_eq!(native.generation, 7);
}

/// LAW: `requires_origin_client` on a Kimi root routes to the origin-client
/// attention reason (never Claude's policy block), and a revoked Kimi
/// tombstone surfaces as a revoked account instead of a healthy one.
#[test]
fn linked_kimi_health_routes_to_origin_client_and_revoked_statuses() {
    let profile = test_store_dir();
    let unreadable = profile.path().join("kimi-unreadable");
    let revoked = profile.path().join("kimi-revoked");
    std::fs::create_dir_all(&unreadable).expect("create unreadable Kimi root");
    std::fs::create_dir_all(revoked.join("credentials")).expect("create revoked Kimi root");
    std::fs::write(
        revoked.join("credentials").join("kimi-code.json"),
        br#"{"access_token":"","refresh_token":"","expires_at":0,"scope":"openid","token_type":"Bearer"}"#,
    )
    .expect("write Kimi tombstone");

    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    for root in [&unreadable, &revoked] {
        registry
            .enroll(CredentialSourceKind::KimiCodeHome, root, Some("Kimi"))
            .expect("enroll Kimi root");
    }
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reconcile Kimi health");

    let canonical_revoked = std::fs::canonicalize(&revoked).expect("canonical revoked root");
    let revoked_record = registry
        .records()
        .iter()
        .find(|record| record.root == canonical_revoked)
        .expect("revoked record");
    assert_eq!(revoked_record.health, CredentialSourceHealth::Revoked);
    let revoked_alias = revoked_record
        .account_alias
        .clone()
        .map(CredentialAlias::new)
        .expect("revoked alias");
    assert_eq!(
        accounts
            .get(&revoked_alias)
            .expect("revoked account")
            .status,
        CredentialStatus::Revoked
    );

    let canonical_unreadable = std::fs::canonicalize(&unreadable).expect("canonical root");
    let unreadable_record = registry
        .records()
        .iter()
        .find(|record| record.root == canonical_unreadable)
        .expect("unreadable record");
    assert_eq!(
        unreadable_record.health,
        CredentialSourceHealth::RequiresOriginClient
    );
    assert_eq!(
        source_attention(&unreadable_record.health),
        CredentialAttentionReason::OriginClientRequired
    );

    let wires = account_source_wires(&registry, &accounts);
    let revoked_wire = wires
        .iter()
        .find(|wire| wire.source_id == revoked_record.id)
        .expect("revoked wire");
    assert_eq!(revoked_wire.kind, "kimi_code_home");
    assert_eq!(revoked_wire.refresh_owner, "kimi_cli");
    assert_eq!(revoked_wire.health, "revoked");
    assert!(
        revoked_wire
            .masked_identity
            .as_deref()
            .is_some_and(|masked| masked.starts_with('…')),
        "the synthesized coordinate is masked on the way to the UI"
    );
}

/// LAW: the 250 ms metadata watcher follows the document the READER resolves,
/// so a Kimi Code endpoint slot — which does not sit at the kind's default
/// relative path — still wakes reconciliation when the origin CLI rotates it.
#[tokio::test]
async fn credential_source_watcher_follows_a_kimi_endpoint_slot() {
    let profile = test_store_dir();
    let root = profile.path().join("kimi-watched");
    write_linked_kimi_source(
        &root,
        "kimi-access-initial",
        "kimi-code-env-0123456789abcdef.json",
    );
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    let record = registry
        .enroll(CredentialSourceKind::KimiCodeHome, &root, Some("watched"))
        .expect("enroll Kimi root");
    assert_eq!(
        crate::device_discovery::linked_credential_path(&record).ok(),
        Some(
            std::fs::canonicalize(&root)
                .expect("canonical root")
                .join("credentials")
                .join("kimi-code-env-0123456789abcdef.json")
        ),
        "the watcher and the reader resolve one document"
    );
    let registry = Arc::new(StdMutex::new(registry));
    let (changed_tx, mut changed_rx) = watch::channel(0_u64);
    let mut watcher = CredentialSourceWatcher::new(&registry, changed_tx);
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        watcher.wait_for_initial_scan(),
    )
    .await
    .expect("watcher captures initial source fingerprint");

    write_linked_kimi_source(
        &root,
        "kimi-access-rotated",
        "kimi-code-env-0123456789abcdef.json",
    );
    // Await the recorded source change independently of watcher scheduling.
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, changed_rx.changed())
        .await
        .expect("watch deadline")
        .expect("watch signal");
    assert!(*changed_rx.borrow_and_update() > 0);
}

// ---------------------------------------------------------------------------
// v0.0.970: the supervised Google Antigravity account lane
// ---------------------------------------------------------------------------

/// Records every vault touch so a test can prove a lane never made one.
struct VaultTouchCounter {
    inner: MemoryVault,
    resolves: std::sync::atomic::AtomicUsize,
    puts: std::sync::atomic::AtomicUsize,
}

impl VaultTouchCounter {
    fn new() -> Self {
        Self {
            inner: MemoryVault::default(),
            resolves: std::sync::atomic::AtomicUsize::new(0),
            puts: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn resolves(&self) -> usize {
        self.resolves.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn puts(&self) -> usize {
        self.puts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Vault for VaultTouchCounter {
    fn put(&self, alias: &CredentialAlias, secret: &[u8]) -> haider_accounts::AccountsResult<()> {
        self.puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.put(alias, secret)
    }

    fn resolve(
        &self,
        alias: &CredentialAlias,
    ) -> haider_accounts::AccountsResult<haider_accounts::SecretHandle> {
        self.resolves
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.resolve(alias)
    }

    fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
        self.inner.delete(alias)
    }

    fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
        self.inner.list()
    }
}

fn antigravity_descriptor(alias: &str) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(alias),
        provider: GOOGLE_ANTIGRAVITY_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "Google account".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    }
}

fn antigravity_summary(models: &[&str], default_model: Option<&str>) -> ProviderSummaryWire {
    ProviderSummaryWire {
        catalog_scope: None,
        configured_models: Vec::new(),
        static_models: Vec::new(),
        provider: GOOGLE_ANTIGRAVITY_PROVIDER_NAME.into(),
        api_family: ProviderApiFamilyWire::AcpAgent,
        endpoint: None,
        response_open_timeout_ms: None,
        chunk_idle_timeout_ms: None,
        semantic_progress_timeout_ms: None,
        models: models.iter().map(|slug| (*slug).to_owned()).collect(),
        model_details: Vec::new(),
        catalog: haider_rpc::ProviderCatalogKindWire::Unknown,
        inventory: haider_rpc::ModelInventoryWire::Static,
        inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Authoritative,
        auth_methods: vec![AuthMethod::OAuth],
        availability: haider_rpc::ProviderAvailabilityWire::Available,
        availability_reason: None,
        default_model: default_model.map(str::to_owned),
        enabled: true,
        trust: haider_rpc::ProviderTrustWire::Full,
    }
}

fn antigravity_metadata(model: &str) -> haider_protocol::session::SessionMetadataV1 {
    haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/haider-antigravity-workspace".into(),
        provider: GOOGLE_ANTIGRAVITY_PROVIDER_NAME.into(),
        account_alias: None,
        model_catalog_key: None,
        model: model.into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    }
}

/// Builds the fixture install tree the HOST pin resolves, so the supervised
/// lane can be exercised end to end without a real Google binary.
fn install_antigravity_fixture(root: &crate::antigravity_session::AntigravityRuntimeRoot) {
    let pin = crate::antigravity_install::pin_for_host().expect("this host has a release pin");
    let install_root = root.install_root();
    let version_dir = install_root
        .join(crate::antigravity_install::VERSIONS_DIRECTORY)
        .join(crate::antigravity_install::ANTIGRAVITY_VERSION);
    std::fs::create_dir_all(&version_dir).expect("create the fixture version directory");
    for directory in [
        install_root.as_path(),
        install_root
            .join(crate::antigravity_install::VERSIONS_DIRECTORY)
            .as_path(),
        version_dir.as_path(),
    ] {
        haider_platform::set_mode(directory, 0o700).expect("secure the fixture directory");
    }
    for name in [pin.executable_name(), pin.helper_name()] {
        let path = version_dir.join(name);
        std::fs::write(&path, b"antigravity fixture, never executed").expect("write fixture");
        haider_platform::set_mode(&path, 0o700).expect("secure the fixture file");
    }
    let pointer = install_root.join(crate::antigravity_install::ACTIVE_POINTER);
    std::fs::write(&pointer, crate::antigravity_install::ANTIGRAVITY_VERSION)
        .expect("write the active pointer");
    haider_platform::set_mode(&pointer, 0o600).expect("secure the active pointer");
}

/// An ACP-backed account resolves a turn provider WITHOUT ever touching the
/// vault and without any placeholder secret being minted.
///
/// The factory here has NO credential broker on purpose: every OAuth
/// descriptor that reaches `resolve_secret` fails with "OAuth credential
/// requires the auth-aware broker", so a successful resolution is positive
/// proof the agent-owned branch ran BEFORE secret resolution — not merely that
/// the counter happened to stay at zero.
///
/// MUTATION CHECK: move the `agent_owned_credential` branch in
/// `resolve_provider` to AFTER `resolve_secret`. Expected runtime failure:
/// resolution fails with the broker error, and the resolve counter is 1.
#[tokio::test]
async fn an_agent_owned_account_never_resolves_a_vault_secret_or_mints_a_placeholder() {
    let temp = tempfile::tempdir().expect("temp antigravity root");
    let root = crate::antigravity_session::AntigravityRuntimeRoot::new(temp.path());
    install_antigravity_fixture(&root);

    let vault = Arc::new(VaultTouchCounter::new());
    let descriptor = antigravity_descriptor("google-antigravity-noresolve");
    let snapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let management = ManagementSnapshot::new(
        1,
        vec![descriptor.clone()],
        vec![antigravity_summary(
            &["gemini-3.8-flash-high", "gemini-3.7-flash-high"],
            Some("gemini-3.7-flash-high"),
        )],
    );
    let factory = AccountsProviderFactory::new_with_management(
        snapshot,
        management,
        VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::with_antigravity_root(root)),
    );

    let ResolvedAccountProvider {
        account: resolved,
        provider,
        oauth_access_fingerprint: fingerprint,
        active_no_auth: keyless,
        ..
    } = factory
        .resolve_provider(
            &antigravity_metadata("gemini-3.8-flash-high"),
            &ProviderTuning::default(),
        )
        .await
        .expect("the supervised account resolves without a secret");

    assert_eq!(resolved.descriptor.alias, descriptor.alias);
    assert_eq!(
        fingerprint, None,
        "there is no access token to fingerprint for an agent-owned account"
    );
    assert!(!keyless, "this is not the G4a keyless custom-profile lane");
    assert_eq!(
        provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::Opaque
    );
    assert_eq!(
        provider.capabilities().await.provider,
        GOOGLE_ANTIGRAVITY_PROVIDER_NAME
    );
    assert_eq!(
        vault.resolves(),
        0,
        "no vault read may happen for this lane"
    );
    assert_eq!(
        vault.puts(),
        0,
        "no placeholder secret may be created for this lane"
    );
    assert!(
        vault.list().expect("list the vault").is_empty(),
        "nothing was stored at all"
    );
}

/// The same lane with NOTHING installed: a typed, actionable refusal, still
/// without a single vault touch. A turn never triggers a download.
///
/// MUTATION CHECK: make the missing-install path fall through to the
/// credential-bearing factory. Expected runtime failure: the resolve counter
/// becomes 1 and the error stops naming the install remedy.
#[tokio::test]
async fn an_agent_owned_account_without_an_install_refuses_without_touching_the_vault() {
    let temp = tempfile::tempdir().expect("temp antigravity root");
    let root = crate::antigravity_session::AntigravityRuntimeRoot::new(temp.path());

    let vault = Arc::new(VaultTouchCounter::new());
    let descriptor = antigravity_descriptor("google-antigravity-noinstall");
    let snapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let management = ManagementSnapshot::new(
        1,
        vec![descriptor],
        vec![antigravity_summary(
            &["gemini-3.8-flash-high"],
            Some("gemini-3.8-flash-high"),
        )],
    );
    let factory = AccountsProviderFactory::new_with_management(
        snapshot,
        management,
        VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::with_antigravity_root(root)),
    );

    let Err(error) = factory
        .resolve_provider(
            &antigravity_metadata("gemini-3.8-flash-high"),
            &ProviderTuning::default(),
        )
        .await
    else {
        panic!("no install, no turn");
    };
    assert_eq!(error.code, ErrorCode::ProviderError);
    assert!(
        error.message.contains("not installed") && error.message.contains("install it"),
        "the refusal must name the cause and the remedy: {}",
        error.message
    );
    assert_eq!(vault.resolves(), 0);
    assert_eq!(vault.puts(), 0);
}

/// A SECRET-BEARING construction for the supervised agent fails closed.
///
/// Reaching the credential-bearing factory for this provider means a caller
/// resolved a secret for an account that has none, so the arm refuses instead
/// of quietly wrapping a credential Haider does not hold.
///
/// MUTATION CHECK: make the `(GOOGLE_ANTIGRAVITY_PROVIDER_NAME,
/// AuthMethod::OAuth)` arm construct an adapter around the handed credential.
/// Expected runtime failure: the call returns `Ok` and both assertions below
/// fail.
#[test]
fn a_secret_bearing_construction_for_the_supervised_agent_fails_closed() {
    let vault = MemoryVault::default();
    let alias = CredentialAlias::new("google-antigravity-crosswire");
    vault
        .put(&alias, b"NEVER_A_GOOGLE_SECRET_0c41")
        .expect("stage a crosswired secret");
    let Err(error) = build_account_provider(
        GOOGLE_ANTIGRAVITY_PROVIDER_NAME,
        None,
        None,
        AuthMethod::OAuth,
        vault
            .resolve(&alias)
            .expect("resolve the crosswired secret"),
        "gemini-3.8-flash-high",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    ) else {
        panic!("the supervised agent is never built from a resolved secret");
    };
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert!(
        error.message.contains("without a resolved secret"),
        "the refusal states the law: {}",
        error.message
    );
}

/// `--account <alias>` pins exactly one Google alias, refuses an alias that
/// belongs to another provider, and removing one Google alias leaves the other
/// resolvable and bound to its own profile.
///
/// MUTATION CHECK: drop the provider comparison from
/// `resolve_selected_account`. Expected runtime failure: the API-key `gemini`
/// alias is accepted for a `google-antigravity` session.
#[tokio::test]
async fn account_selection_pins_one_google_alias_and_refuses_another_providers_alias() {
    let work = antigravity_descriptor("google-antigravity-work");
    let personal = antigravity_descriptor("google-antigravity-personal");
    let gemini_key = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new("gemini-api-key"),
        provider: GEMINI_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "gemini api key".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let snapshot = Arc::new(StdMutex::new(vec![
        work.clone(),
        personal.clone(),
        gemini_key.clone(),
    ]));
    let factory = AccountsProviderFactory::new(
        Arc::clone(&snapshot),
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );

    for descriptor in [&work, &personal] {
        let selected = factory
            .resolve_selected_account(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, descriptor.alias.as_str())
            .await
            .expect("an explicit Google alias selects deterministically");
        assert_eq!(selected.descriptor.alias, descriptor.alias);
        assert!(selected.rotation.is_none(), "an explicit pin never rotates");
    }

    // Another provider's alias is refused, in BOTH directions.
    let error = factory
        .resolve_selected_account(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, gemini_key.alias.as_str())
        .await
        .expect_err("an API-key gemini alias is not a Google Antigravity account");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    let error = factory
        .resolve_selected_account(GEMINI_PROVIDER_NAME, work.alias.as_str())
        .await
        .expect_err("a Google Antigravity alias is not an API-key gemini account");
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    // Removing one Google alias leaves the other selectable and unmoved.
    snapshot
        .lock()
        .expect("snapshot")
        .retain(|descriptor| descriptor.alias != work.alias);
    assert!(
        factory
            .resolve_selected_account(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, work.alias.as_str())
            .await
            .is_err(),
        "the removed alias is gone"
    );
    let survivor = factory
        .resolve_selected_account(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, personal.alias.as_str())
        .await
        .expect("the surviving Google alias is untouched");
    assert_eq!(survivor.descriptor.alias, personal.alias);

    // Their private profiles were never shared, so one logout cannot reach the
    // other's sessions or auth state.
    let root = crate::antigravity_session::AntigravityRuntimeRoot::from_home(std::path::Path::new(
        "/home/golden",
    ));
    assert_ne!(
        root.profile_dir(&work.alias),
        root.profile_dir(&personal.alias)
    );
}

/// `session.create` may name the supervised agent, and admitting it does not
/// remove any provider that was creatable before.
///
/// MUTATION CHECK: replace the `gemini` roster entry with the Antigravity one
/// instead of appending. Expected runtime failure: the `gemini` membership
/// assertion below fails.
#[test]
fn google_antigravity_is_creatable_alongside_every_previous_provider() {
    let creatable = crate::worker::ProviderFactoryConfig::Accounts.creatable_providers();
    assert!(creatable.contains(GOOGLE_ANTIGRAVITY_PROVIDER_NAME));
    for previous in [
        ANTHROPIC_PROVIDER_NAME,
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        OPENAI_PROVIDER_NAME,
        OPENAI_OAUTH_PROVIDER_NAME,
        OPENAI_COMPATIBLE_PROVIDER_NAME,
        KIMI_OAUTH_PROVIDER_NAME,
        GEMINI_PROVIDER_NAME,
        BEDROCK_PROVIDER_NAME,
        VERTEX_PROVIDER_NAME,
        DEEPSEEK_PROVIDER_NAME,
        XAI_PROVIDER_NAME,
        GROK_OAUTH_PROVIDER_NAME,
        HAIDER_CODE_PROVIDER_NAME,
    ] {
        assert!(
            creatable.contains(previous),
            "{previous} must stay creatable"
        );
    }
    assert_eq!(creatable.len(), 14);
    // The production builder advertises exactly the same roster.
    assert_eq!(ProductionAccountBuilder::default().providers(), creatable);
}

/// REGRESSION: the API-key `gemini` provider is untouched by the supervised
/// lane. Same adapter, same profile routing, same request bytes on the wire.
///
/// MUTATION CHECK: route `(GEMINI_PROVIDER_NAME, AuthMethod::ApiKey)` through
/// the agent-owned arm, or reuse the `gemini` id for the supervised agent.
/// Expected runtime failure: construction returns the refusal instead of the
/// Gemini adapter, and the pinned request JSON never renders.
#[test]
fn the_api_key_gemini_request_shape_is_unchanged_by_the_supervised_agent() {
    let vault = MemoryVault::default();
    let alias = CredentialAlias::new("gemini-shape-regression");
    vault
        .put(&alias, b"GEMINI_SHAPE_REGRESSION_KEY_4f10")
        .expect("stage the Gemini API key");
    let adapter = build_account_provider(
        GEMINI_PROVIDER_NAME,
        None,
        None,
        AuthMethod::ApiKey,
        vault.resolve(&alias).expect("resolve the Gemini API key"),
        "gemini-2.5-flash",
        &alias,
        &ProviderTuning::default(),
        None,
        None,
    )
    .expect("the API-key Gemini lane still constructs its own adapter");
    assert_eq!(
        adapter.credential_surface(),
        haider_provider::ProviderCredentialSurface::ApiKey,
        "the API-key lane keeps a Haider-held credential"
    );
    assert_eq!(
        adapter.usage_lane_dimensions().api_family.as_deref(),
        Some("gemini_generate_content"),
        "the API-key lane keeps its own usage lane, distinct from acp_antigravity"
    );

    // The GenerateContent request bytes are unchanged.
    let provider = haider_provider::GeminiProvider::new(
        vault.resolve(&alias).expect("resolve again"),
        "gemini-2.5-flash",
    )
    .expect("the API-key Gemini adapter is unchanged");
    let request = haider_provider::TurnRequest {
        messages: vec![haider_provider::Message::user_text("hello")],
        model: "gemini-2.5-flash".into(),
        max_tokens: 64,
        system_prompt: Some("you are a test".into()),
        tools: Vec::new(),
        attachments: Vec::new(),
        cache_metadata: None,
        tool_result_image_projection: Default::default(),
    };
    let payload = provider
        .request_payload(&request)
        .expect("the Gemini request shape is unchanged");
    assert_eq!(
        payload,
        serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "system_instruction": {"parts": [{"text": "you are a test"}]},
            "generationConfig": {"maxOutputTokens": 64}
        })
    );
}

/// EVERY secondary construction path — compaction promotion, rotation after a
/// health failure, and the cross-provider fallback chain — funnels through one
/// seam, so the "an agent-owned account never reaches the vault" law holds
/// there too, not only on the first resolution. The same seam still reads the
/// vault for every credential-bearing provider.
///
/// MUTATION CHECK: drop the `agent_owned_credential` branch from
/// `build_attempt_provider`. Expected runtime failure: the supervised
/// construction records a vault resolve (and, with no broker, fails outright).
#[tokio::test]
async fn every_attempt_construction_path_keeps_an_agent_owned_account_off_the_vault() {
    let temp = tempfile::tempdir().expect("temp antigravity root");
    let root = crate::antigravity_session::AntigravityRuntimeRoot::new(temp.path());
    install_antigravity_fixture(&root);

    let vault = Arc::new(VaultTouchCounter::new());
    let gemini_alias = CredentialAlias::new("gemini-attempt-key");
    vault
        .put(&gemini_alias, b"GEMINI_ATTEMPT_KEY_9b23")
        .expect("stage the API key");
    let staged_puts = vault.puts();

    let supervised = antigravity_descriptor("google-antigravity-attempt");
    let gemini = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: gemini_alias,
        provider: GEMINI_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: "gemini api key".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let management = ManagementSnapshot::new(
        1,
        vec![supervised.clone(), gemini.clone()],
        vec![
            antigravity_summary(&["gemini-3.8-flash-high"], Some("gemini-3.8-flash-high")),
            ProviderSummaryWire {
                provider: GEMINI_PROVIDER_NAME.into(),
                api_family: ProviderApiFamilyWire::GeminiGenerateContent,
                auth_methods: vec![AuthMethod::ApiKey],
                models: vec!["gemini-2.5-flash".into()],
                default_model: Some("gemini-2.5-flash".into()),
                inventory: haider_rpc::ModelInventoryWire::Fetched {
                    fetched_at_ms: u64::MAX,
                },
                inventory_authority: haider_rpc::ModelInventoryAuthorityWire::Authoritative,
                catalog: haider_rpc::ProviderCatalogKindWire::Authenticated,
                ..keyless_summary("gemini", haider_provider::GEMINI_API_BASE_URL)
            },
        ],
    );
    let summaries = management.read().expect("fixture inventory").providers;
    management.publish(
        1,
        vec![supervised.clone(), gemini.clone()],
        summaries,
        HashMap::from([(
            GEMINI_PROVIDER_NAME.into(),
            ProviderModelCacheKey::for_account(GEMINI_PROVIDER_NAME, &gemini),
        )]),
        HashMap::new(),
    );
    let factory = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(vec![supervised.clone(), gemini.clone()])),
        management,
        VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::with_antigravity_root(root)),
    );

    let (provider, fingerprint) = factory
        .build_attempt_provider(
            &supervised,
            &antigravity_metadata("gemini-3.8-flash-high"),
            &ProviderTuning::default(),
        )
        .await
        .expect("the supervised lane constructs without a secret");
    assert_eq!(fingerprint, None);
    assert_eq!(
        provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::Opaque
    );
    assert_eq!(vault.resolves(), 0, "no vault read on this lane, ever");
    assert_eq!(
        vault.puts(),
        staged_puts,
        "no placeholder secret on this lane, ever"
    );

    // The very same seam still uses the vault for a credential-bearing lane,
    // so the branch is a scoped exception rather than a hole.
    let mut gemini_metadata = antigravity_metadata("gemini-2.5-flash");
    gemini_metadata.provider = GEMINI_PROVIDER_NAME.into();
    let (gemini_provider, gemini_fingerprint) = factory
        .build_attempt_provider(&gemini, &gemini_metadata, &ProviderTuning::default())
        .await
        .expect("the API-key lane still resolves its secret");
    assert_eq!(gemini_fingerprint, None, "only OAuth bearers fingerprint");
    assert_eq!(
        gemini_provider.credential_surface(),
        haider_provider::ProviderCredentialSurface::ApiKey
    );
    assert_eq!(
        vault.resolves(),
        1,
        "exactly the credential-bearing lane read"
    );
}

struct CustomprovFixtureDiscovery {
    reflected_key: bool,
    fail_with_key: bool,
    invisible_separator: Option<char>,
}

#[async_trait::async_trait]
impl ProviderModelDiscoverer for CustomprovFixtureDiscovery {
    async fn discover(
        &self,
        source: CatalogSource,
        _destination: CatalogDestination,
        access_token: Option<&str>,
        etag: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        assert!(matches!(source, CatalogSource::OpenAiCompatible { .. }));
        assert_eq!(access_token, Some("CUSTOMPROV_STAGED_KEY"));
        assert_eq!(etag, None, "a probe cannot consume the durable cache");
        if self.fail_with_key {
            return Err(CatalogError::Transport {
                reason: "fixture reflected CUSTOMPROV_STAGED_KEY".into(),
            });
        }
        let reflected_id = self.invisible_separator.map_or_else(
            || "CUSTOMPROV_STAGED_KEY".to_owned(),
            |separator| format!("CUSTOMPROV_{separator}STAGED_KEY"),
        );
        let ids = if self.reflected_key {
            vec![reflected_id.as_str()]
        } else {
            vec!["z-server-default", "a-other-model"]
        };
        Ok(DiscoveredCatalog {
            models: customprov_model_rows(&ids),
            etag: Some("probe-only-etag".into()),
        })
    }
}

fn customprov_model_rows(ids: &[&str]) -> Vec<haider_provider::DiscoveredModel> {
    ids.iter()
        .map(|slug| haider_provider::DiscoveredModel {
            slug: (*slug).to_owned(),
            display_name: (*slug).to_owned(),
            context_window: None,
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        })
        .collect()
}

/// Probing runs as a tracked network worker and writes no configuration,
/// account, vault entry, model cache, or revision. The sole public result is
/// the discovered picker inventory and the provider's first/default id.
#[tokio::test]
async fn customprov_probe_is_read_only_and_never_echoes_a_staged_key() {
    for (reflected_key, fail_with_key, invisible_separator) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (true, false, Some('\u{200b}')),
        (true, false, Some('\u{feff}')),
    ] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let accounts = memory_accounts();
        let vault = MemoryVault::new();
        let providers = test_provider_registry();
        let prior = providers.summaries(&|_| false);
        let discoverer: Arc<dyn ProviderModelDiscoverer> = Arc::new(CustomprovFixtureDiscovery {
            reflected_key,
            fail_with_key,
            invisible_separator,
        });
        let mut tasks = JoinSet::new();
        let mut routes = HashMap::new();
        let (sink, mut frames) = channel_sink();
        begin_provider_models_probe(
            &accounts,
            &vault,
            &providers,
            &discoverer,
            &mut tasks,
            &mut routes,
            ProviderModelsProbeJob {
                provider: "customprov-probe".into(),
                origin: "http://127.0.0.1:18080/v1".into(),
                api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
                keyless: false,
                probe_secret: Some(Zeroizing::new(b"CUSTOMPROV_STAGED_KEY".to_vec())),
                route: LoginRoute {
                    request_id: RequestId::new("customprov-probe"),
                    sink,
                },
            },
        );
        assert_eq!(
            tasks.len(),
            1,
            "network work must not block the account actor"
        );
        tasks
            .join_next()
            .await
            .expect("probe task exists")
            .expect("probe worker completes");
        let frame = frames.try_recv().expect("probe reply");
        assert!(!format!("{frame:?}").contains("CUSTOMPROV_STAGED_KEY"));
        assert!(
            !serde_json::to_string(&frame)
                .expect("public probe frame")
                .contains("CUSTOMPROV_STAGED_KEY")
        );
        match frame {
            WireFrame::Response {
                body:
                    ResponseBody::ProviderModelsProbe {
                        provider,
                        models,
                        default_model,
                    },
                ..
            } => {
                assert!(!reflected_key && !fail_with_key);
                assert_eq!(provider, "customprov-probe");
                assert_eq!(models, vec!["z-server-default", "a-other-model"]);
                assert_eq!(default_model.as_deref(), Some("z-server-default"));
            }
            WireFrame::Response {
                body:
                    ResponseBody::Error {
                        data: Some(ErrorData::ProviderProbeFailed { failure, .. }),
                        ..
                    },
                ..
            } => {
                assert_eq!(
                    failure,
                    if reflected_key {
                        ProviderProbeFailureWire::NonOpenAiCompatibleBody
                    } else {
                        ProviderProbeFailureWire::Unreachable
                    }
                );
            }
            other => panic!("unexpected probe reply: {other:?}"),
        }
        assert!(
            frames.try_recv().is_err(),
            "probe cannot emit account events"
        );
        assert!(providers.get("customprov-probe").is_none());
        assert_eq!(providers.summaries(&|_| false), prior);
        assert!(accounts.list().is_empty());
        assert!(vault.list().expect("vault entries").is_empty());
        assert!(
            store
                .provider_models("customprov-probe".into())
                .await
                .expect("read probe cache")
                .is_none()
        );
        assert_eq!(
            store
                .management_revision()
                .await
                .expect("management revision"),
            0
        );
        store.close().await.expect("close probe store");
    }
}

pub(super) struct CustomprovCanonicalEndpoint;

#[async_trait::async_trait]
impl ProviderEndpointValidator for CustomprovCanonicalEndpoint {
    async fn validate(&self, origin: &str) -> Result<String, HaiderError> {
        Ok(origin.trim_end_matches('/').to_owned())
    }
}

struct CustomprovNoSecondDiscovery;

#[async_trait::async_trait]
impl ProviderModelDiscoverer for CustomprovNoSecondDiscovery {
    async fn discover(
        &self,
        _: CatalogSource,
        _: CatalogDestination,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        panic!("a confirmed picker or manual fallback must not require a second model discovery")
    }
}

/// The complete chosen picker list survives create as provider configuration
/// and in modelcat's list_models projection. An edit can also choose a manual id
/// after a failed probe even when the old endpoint's cached list disagrees.
#[tokio::test]
async fn customprov_confirmed_inventory_and_manual_edit_reach_list_models_without_reprobe() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = MemoryVault::new();
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut providers = test_provider_registry();
    let mut pending_catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(true);
    for (revision, ids, selected) in [
        (0, vec!["server-default", "other-model"], "other-model"),
        (1, vec!["manual-id"], "manual-id"),
    ] {
        let (sink, mut frames) = channel_sink();
        handle_provider_configure(
            ProviderConfigureContext {
                profile_id: "test-profile",
                store: &store,
                accounts: &mut accounts,
                snapshot: &snapshot,
                vault: &vault,
                management: Some(&management),
                providers: &mut providers,
                pending_catalog_discoveries: &mut pending_catalog_discoveries,
                endpoint_validator: Arc::new(CustomprovCanonicalEndpoint),
                model_discoverer: &CustomprovNoSecondDiscovery,
            },
            ProviderConfigureJob {
                command_id: format!("customprov-confirm-{revision}"),
                input: ProviderConfigureInput {
                    provider: "customprov-confirm".into(),
                    api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
                    origin: Some("http://127.0.0.1:18080/v1".into()),
                    auth_requirement: Some(ProviderAuthRequirementWire::None),
                    enabled: true,
                    trust: None,
                    models: ids.iter().map(|id| (*id).to_owned()).collect(),
                    default_model: Some(selected.into()),
                    response_open_timeout_ms: None,
                    chunk_idle_timeout_ms: None,
                    semantic_progress_timeout_ms: None,
                },
                probe_secret: None,
                expected_revision: revision,
                route: LoginRoute {
                    request_id: RequestId::new(format!("customprov-confirm-{revision}")),
                    sink,
                },
            },
        )
        .await;
        match frames.try_recv().expect("configure reply") {
            WireFrame::Response {
                body:
                    ResponseBody::ProviderConfigure {
                        provider,
                        revision: result_revision,
                    },
                ..
            } => {
                assert_eq!(result_revision, revision + 1);
                assert_eq!(provider.default_model.as_deref(), Some(selected));
                assert_eq!(provider.models.len(), ids.len());
                assert!(
                    ids.iter()
                        .all(|id| provider.models.iter().any(|model| model == id))
                );
            }
            other => panic!("unexpected confirm reply: {other:?}"),
        }
        assert!(
            store
                .provider_models("customprov-confirm".into())
                .await
                .expect("cache read")
                .is_none(),
            "explicit configured models must not become fetched inventory"
        );
        let view = management.read().expect("published management");
        let catalog = crate::model_select::ModelSelectionAuthority::new(None, Some(view.providers))
            .model_catalog(Some("customprov-confirm"), 50);
        assert_eq!(catalog.models.len(), ids.len());
        assert!(
            ids.iter()
                .all(|id| catalog.models.iter().any(|row| row.model == *id))
        );
    }
    store.close().await.expect("close confirm store");
}

/// Verifier V1: editing a custom provider cannot send its saved credential
/// to an origin already claimed by another provider, even during a probe.
#[tokio::test]
async fn customprov_probe_rejects_claimed_origin_before_resolving_or_sending_key() {
    let provider_store = EndpointEditProviderStore::new(vec![
        endpoint_edit_profile("custom-a", "http://127.0.0.1:18080/v1"),
        endpoint_edit_profile("custom-b", "http://127.0.0.1:18081/v1"),
    ]);
    let providers = endpoint_edit_registry(provider_store, &["custom-a", "custom-b"]);
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("customprov-repoint-key");
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: "custom-a".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "custom key".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("existing custom account");
    let vault = MemoryVault::new();
    vault
        .put(&alias, b"CUSTOMPROV_SAVED_KEY")
        .expect("saved API key");
    let discoverer: Arc<dyn ProviderModelDiscoverer> = Arc::new(CustomprovNoSecondDiscovery);
    let mut tasks = JoinSet::new();
    let mut routes = HashMap::new();
    let (sink, mut frames) = channel_sink();
    begin_provider_models_probe(
        &accounts,
        &vault,
        &providers,
        &discoverer,
        &mut tasks,
        &mut routes,
        ProviderModelsProbeJob {
            provider: "custom-a".into(),
            origin: "http://127.0.0.1:18081/v1/".into(),
            api_family: ProviderApiFamilyWire::OpenAiChatCompletions,
            keyless: false,
            probe_secret: None,
            route: LoginRoute {
                request_id: RequestId::new("claimed-probe"),
                sink,
            },
        },
    );
    assert!(
        tasks.is_empty(),
        "claimed-origin rejection must precede all network work"
    );
    assert!(routes.is_empty());
    match frames.try_recv().expect("claimed-origin refusal") {
        WireFrame::Response {
            body: ResponseBody::Error { code, message, .. },
            ..
        } => {
            assert_eq!(code, ERROR_CODE_INVALID_ARGUMENT);
            assert!(message.contains("already registered"));
            assert!(!message.contains("CUSTOMPROV_SAVED_KEY"));
        }
        other => panic!("unexpected claimed-origin reply: {other:?}"),
    }
}

/// Verifier V2 and the login follow-through: a user-confirmed custom model
/// needs URL/DNS safety, not an available /models endpoint. The real
/// production validator accepts an offline loopback origin and login stores
/// the key without another catalog request or inference side effect.
#[tokio::test]
async fn customprov_manual_offline_create_and_key_login_complete_without_models_get() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve offline endpoint");
    let origin = format!(
        "http://{}/v1/",
        listener.local_addr().expect("offline endpoint")
    );
    drop(listener);
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let vault = MemoryVault::new();
    let mut providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
    let mut pending_catalog_discoveries = AutomaticCatalogDiscoveryQueue::new(true);
    let (sink, mut frames) = channel_sink();
    handle_provider_configure(
        ProviderConfigureContext {
            profile_id: "test-profile",
            store: &store,
            accounts: &mut accounts,
            snapshot: &snapshot,
            vault: &vault,
            management: Some(&management),
            providers: &mut providers,
            pending_catalog_discoveries: &mut pending_catalog_discoveries,
            endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            model_discoverer: &CustomprovNoSecondDiscovery,
        },
        ProviderConfigureJob {
            command_id: "customprov-offline-create".into(),
            input: endpoint_create_input("customprov-offline", &origin),
            probe_secret: None,
            expected_revision: 0,
            route: LoginRoute {
                request_id: RequestId::new("customprov-offline-create"),
                sink: Arc::clone(&sink),
            },
        },
    )
    .await;
    assert!(matches!(
        frames.try_recv().expect("offline create reply"),
        WireFrame::Response {
            body: ResponseBody::ProviderConfigure { .. },
            ..
        }
    ));
    let snapshot = Arc::new(StdMutex::new(Vec::new()));
    let mut pending = HashMap::new();
    handle_login(
        &RefreshFenceRegistry::default(),
        &store,
        &mut accounts,
        &vault,
        &ProviderCredentialValidator,
        &snapshot,
        Some(&management),
        &mut providers,
        "customprov-offline-profile",
        "unused-global-model",
        &mut pending,
        &mut pending_catalog_discoveries,
        &HashSet::new(),
        LoginJob {
            command_id: "customprov-offline-login".into(),
            provider: "customprov-offline".into(),
            display_alias: Some("customprov-offline-key".into()),
            validation_model: None,
            replace_existing: false,
            secret: Some(Zeroizing::new(b"CUSTOMPROV_OFFLINE_KEY".to_vec())),
            route: LoginRoute {
                request_id: RequestId::new("customprov-offline-login"),
                sink,
            },
        },
    )
    .await;
    let reply = frames.try_recv().expect("offline login reply");
    assert!(!format!("{reply:?}").contains("CUSTOMPROV_OFFLINE_KEY"));
    match reply {
        WireFrame::Response {
            body: ResponseBody::AccountLoginApi { descriptor },
            ..
        } => {
            assert_eq!(descriptor.provider, "customprov-offline");
            assert_eq!(
                vault
                    .resolve(&descriptor.alias)
                    .expect("saved manual key")
                    .expose_secret(),
                b"CUSTOMPROV_OFFLINE_KEY"
            );
            assert!(
                !descriptor
                    .account_identity
                    .is_some_and(|identity| identity.verified)
            );
        }
        other => panic!("manual key login must complete: {other:?}"),
    }
    assert_eq!(accounts.list().len(), 1);
    assert_eq!(
        pending_catalog_discoveries.providers,
        HashSet::from(["customprov-offline".to_owned()])
    );
    store.close().await.expect("close offline store");
}

#[test]
fn customprov_manual_key_acceptance_requires_nonempty_utf8_without_controls() {
    assert!(accept_configured_custom_key("custom", b"key-value").is_ok());
    for key in [
        b"".as_slice(),
        b"   ".as_slice(),
        b"\xff".as_slice(),
        b"key\nheader".as_slice(),
    ] {
        let error = accept_configured_custom_key("custom", key).expect_err("invalid custom key");
        assert!(matches!(error.kind, ValidationFailureKind::Unauthorized));
        assert!(!error.message.contains("key\nheader"));
    }
}

pub(super) async fn create_provider_trust_test_session(
    store: &SqliteStoreHandle,
    dir: &std::path::Path,
    name: &str,
) -> haider_protocol::ids::SessionId {
    let session_id = haider_protocol::ids::SessionId::new(name);
    store
        .create_session(haider_core::SessionCreateCommand {
            resolved_model: None,
            command_id: format!("{name}-create"),
            request_digest: format!("{name}-digest"),
            request_json: r#"{"fixture":"provider-trust"}"#.into(),
            session_id: session_id.clone(),
            cwd: dir.to_string_lossy().into_owned(),
            provider: OPENAI_PROVIDER_NAME.into(),
            model_catalog_key: None,
            model: "gpt-test".into(),
            max_tokens: 4_096,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast: false,
            cache_policy: Default::default(),
            system_prompt_version: "test-system-v1".into(),
            event_id: haider_protocol::ids::EventId::new(format!("{name}-created")),
            device_id: haider_protocol::ids::DeviceId::new("trust-test"),
        })
        .await
        .expect("create trust session");

    session_id
}

async fn run_provider_trust_test_command(
    store: &SqliteStoreHandle,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    management: &ManagementSnapshot,
    command_id: &str,
    trust: ProviderTrustWire,
    expected_revision: u64,
) -> WireFrame {
    let (sink, mut frames) = channel_sink();
    handle_provider_set_trust(
        "test",
        store,
        &memory_accounts(),
        Some(management),
        providers,
        ProviderSetTrustJob {
            command_id: command_id.into(),
            provider: OPENAI_PROVIDER_NAME.into(),
            trust,
            expected_revision,
            route: LoginRoute {
                request_id: RequestId::new(command_id),
                sink,
            },
        },
    )
    .await;
    frames.recv().await.expect("trust response")
}

#[tokio::test]
async fn provider_trust_multiple_sessions_is_atomic_replayable_and_restored_after_restart() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let a = create_provider_trust_test_session(&store, dir.path(), "trust-a").await;
    let b = create_provider_trust_test_session(&store, dir.path(), "trust-b").await;
    let mut providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    // Exact QA scenario: setting full on two already-full sessions, twice.
    for (command, trust, expected) in [
        ("full-1", ProviderTrustWire::Full, 0),
        ("full-2", ProviderTrustWire::Full, 1),
        ("lock", ProviderTrustWire::Lockdown, 2),
    ] {
        for _ in 0..2 {
            let response = run_provider_trust_test_command(
                &store,
                &mut providers,
                &management,
                command,
                trust,
                expected,
            )
            .await;
            assert!(
                matches!(response, WireFrame::Response { body: ResponseBody::ProviderSetTrust { revision, .. }, .. } if revision == expected + 1),
                "{response:?}"
            );
        }
    }
    let mut ids = HashSet::new();
    for session in [&a, &b] {
        let events = StoreHandle::read(&store, session, 0, 64)
            .await
            .expect("events");
        let changes: Vec<_> = events
            .iter()
            .filter(|e| e.payload["type"] == "provider.trust_changed")
            .collect();
        assert_eq!(
            changes.len(),
            3,
            "each command journals exactly once per session"
        );
        for (i, event) in changes.iter().enumerate() {
            assert!(
                ids.insert(event.event_id.clone()),
                "global event ids must be unique"
            );
            assert_eq!(event.payload["revision"], (i + 1) as u64);
        }
    }
    assert_eq!(management.read().expect("snapshot").revision, 3);
    store.close().await.expect("close");
    let store = open_store(dir.path()).await;
    let mut reopened = test_provider_registry();
    assert_eq!(
        reopened.get(OPENAI_PROVIDER_NAME).expect("provider").trust,
        ProviderTrustWire::Full
    );
    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut reopened)
        .await
        .expect("restore committed trust");
    assert_eq!(
        reopened.get(OPENAI_PROVIDER_NAME).expect("provider").trust,
        ProviderTrustWire::Lockdown
    );
    assert_eq!(store.management_revision().await.expect("revision"), 3);
    store.close().await.expect("close");
}

#[tokio::test]
async fn provider_trust_second_session_append_failure_rolls_back_events_receipt_and_live_state() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let a = create_provider_trust_test_session(&store, dir.path(), "trust-a").await;
    let b = create_provider_trust_test_session(&store, dir.path(), "trust-b").await;
    let mut providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let command = "atomic-failure";
    // Fail the SECOND insert with a real SQLite UNIQUE violation. The first
    // session's insert has already executed inside the same transaction.
    let mut collision = StoreHandle::read(&store, &b, 0, 1).await.expect("seed")[0].clone();
    let event_id = format!("provider-trust-{command}");
    collision.event_id =
        haider_protocol::ids::EventId::new(format!("{}:{event_id}:{b}", event_id.len()));
    collision.payload = serde_json::to_value(EventPayload::IdleDecayed)
        .expect("payload")
        .into();
    StoreHandle::append(&store, std::slice::from_mut(&mut collision))
        .await
        .expect("inject conflict");
    let before_a = StoreHandle::read(&store, &a, 0, 64).await.expect("a");
    let before_b = StoreHandle::read(&store, &b, 0, 64).await.expect("b");
    let response = run_provider_trust_test_command(
        &store,
        &mut providers,
        &management,
        command,
        ProviderTrustWire::Lockdown,
        0,
    )
    .await;
    assert!(
        matches!(response, WireFrame::Response { body: ResponseBody::Error { ref message, .. }, .. } if message.contains("UNIQUE constraint failed")),
        "{response:?}"
    );
    assert_eq!(
        StoreHandle::read(&store, &a, 0, 64)
            .await
            .expect("a unchanged"),
        before_a
    );
    assert_eq!(
        StoreHandle::read(&store, &b, 0, 64)
            .await
            .expect("b unchanged"),
        before_b
    );
    assert_eq!(
        providers.get(OPENAI_PROVIDER_NAME).expect("provider").trust,
        ProviderTrustWire::Full
    );
    assert_eq!(management.read().expect("snapshot").revision, 0);
    assert_eq!(store.management_revision().await.expect("revision"), 0);
    let receipts = store
        .management_receipts(PROVIDER_SET_TRUST_METHOD.into())
        .await
        .expect("receipts");
    assert!(
        receipts.is_empty(),
        "failed operations leave no pending mutation to replay"
    );
    store.close().await.expect("close");
    let store = open_store(dir.path()).await;
    let mut reopened = test_provider_registry();
    reconcile_provider_receipts(&store, "test-profile", &memory_accounts(), &mut reopened)
        .await
        .expect("restart after failed operation");
    assert_eq!(
        reopened.get(OPENAI_PROVIDER_NAME).expect("provider").trust,
        ProviderTrustWire::Full
    );
    assert_eq!(store.management_revision().await.expect("revision"), 0);
    store.close().await.expect("close");
}

/// The production refresh entrypoint must reach public discovery with no
/// account and no broker, even after another provider fails credentials.
#[tokio::test]
async fn public_catalog_refresh_bypasses_credentials_and_keeps_provider_failures_local() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let accounts = memory_accounts();
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(TestProviderStore::default());
    let providers = ProviderRegistry::new(
        provider_store,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([
                HAIDER_CODE_PROVIDER_NAME.to_owned(),
                OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            ]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("providers");
    let source_registry = empty_source_registry();
    let discoverer = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::from([
            ModelDiscoveryFixture::Return(Ok(DiscoveredCatalog {
                models: vec![DiscoveredModel {
                    slug: "deepseek-v4-flash".into(),
                    display_name: "deepseek-v4-flash".into(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                etag: None,
            })),
        ])),
    });
    let discoverer_trait: Arc<dyn ProviderModelDiscoverer> = discoverer.clone();
    let (commands, mut received) = mpsc::channel(8);
    let mut tasks = JoinSet::new();
    let mut routes = HashMap::new();
    let mut followers = HashMap::new();
    let mut refreshing = HashSet::new();
    let (failed_sink, mut failed_frames) = channel_sink();
    begin_provider_models_refresh(
        &store,
        &accounts,
        &providers,
        "test-profile",
        &source_registry,
        None,
        &discoverer_trait,
        &commands,
        &mut tasks,
        &mut routes,
        &mut followers,
        &mut refreshing,
        OPENAI_OAUTH_PROVIDER_NAME.into(),
        None,
        ProviderModelsRefreshCompletion::Wire(LoginRoute {
            request_id: RequestId::new("missing-oauth"),
            sink: failed_sink,
        }),
    )
    .await;
    assert!(matches!(
        failed_frames.recv().await,
        Some(WireFrame::Response {
            body: ResponseBody::Error { .. },
            ..
        })
    ));
    let failed = providers
        .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| false)
        .expect("failed provider");
    assert!(matches!(
        failed.inventory,
        haider_rpc::ModelInventoryWire::Unavailable { .. }
    ));
    assert_eq!(
        providers
            .summary(HAIDER_CODE_PROVIDER_NAME, &|_| false)
            .expect("public")
            .inventory,
        haider_rpc::ModelInventoryWire::Static
    );
    let (sink, mut frames) = channel_sink();
    begin_provider_models_refresh(
        &store,
        &accounts,
        &providers,
        "test-profile",
        &source_registry,
        None,
        &discoverer_trait,
        &commands,
        &mut tasks,
        &mut routes,
        &mut followers,
        &mut refreshing,
        HAIDER_CODE_PROVIDER_NAME.into(),
        None,
        ProviderModelsRefreshCompletion::Wire(LoginRoute {
            request_id: RequestId::new("public"),
            sink,
        }),
    )
    .await;
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        discoverer.started.notified(),
    )
    .await
    .expect("public discovery started without broker");
    discoverer.release.notify_one();
    let completion = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, received.recv())
        .await
        .expect("completion deadline")
        .expect("completion");
    let AccountCommand::ProviderModelsRefreshCompleted {
        provider,
        account_alias,
        explicit_account,
        cache_key,
        expected_active_cache_key: _,
        cached,
        result,
        completed,
        ..
    } = completion
    else {
        panic!("refresh completion");
    };
    finish_provider_models_refresh(
        ProviderModelsRefreshContext {
            profile_id: "refresh-owner-test",
            store: &store,
            accounts: &accounts,
            management: None,
            providers: &providers,
            completed: &completed,
        },
        provider,
        account_alias.as_ref(),
        explicit_account,
        cache_key,
        cached,
        result,
    )
    .await;
    assert!(matches!(
        frames.recv().await,
        Some(WireFrame::Response {
            body: ResponseBody::ProviderModelsRefresh { .. },
            ..
        })
    ));
    assert_eq!(
        discoverer.seen.lock().expect("seen").as_slice(),
        [(CatalogSource::HaiderCodeApi, None, None)]
    );
    let public = providers
        .summary(HAIDER_CODE_PROVIDER_NAME, &|_| false)
        .expect("public");
    assert_eq!(public.models, ["deepseek-v4-flash"]);
    assert_eq!(public.default_model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(
        providers
            .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| false)
            .expect("failed")
            .inventory,
        failed.inventory
    );
    for (auth_method, reason) in [
        (
            AuthMethod::ApiKey,
            "provider model discovery requires an active OAuth credential",
        ),
        (AuthMethod::OAuth, "OAuth credential broker is unavailable"),
    ] {
        let mut invalid_accounts = memory_accounts();
        invalid_accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,
                alias: CredentialAlias::new("catalog-test-account"),
                provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
                base_url: None,
                auth_method,
                identity: "catalog test account".into(),
                status: CredentialStatus::Ok,
                active: true,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("test descriptor without secret");
        let (sink, mut frames) = channel_sink();
        begin_provider_models_refresh(
            &store,
            &invalid_accounts,
            &providers,
            "test-profile",
            &source_registry,
            None,
            &discoverer_trait,
            &commands,
            &mut tasks,
            &mut routes,
            &mut followers,
            &mut refreshing,
            OPENAI_OAUTH_PROVIDER_NAME.into(),
            None,
            ProviderModelsRefreshCompletion::Wire(LoginRoute {
                request_id: RequestId::new("credential-preflight"),
                sink,
            }),
        )
        .await;
        assert!(matches!(
            frames.recv().await,
            Some(WireFrame::Response {
                body: ResponseBody::Error { .. },
                ..
            })
        ));
        assert_eq!(
            providers
                .summary(OPENAI_OAUTH_PROVIDER_NAME, &|_| true)
                .expect("credential failure")
                .inventory,
            haider_rpc::ModelInventoryWire::Unavailable {
                reason: reason.into(),
            }
        );
        assert_eq!(
            providers
                .summary(HAIDER_CODE_PROVIDER_NAME, &|_| false)
                .expect("public catalog remains intact"),
            public
        );
    }
    while tasks.join_next().await.is_some() {}
    store.close().await.expect("close");
}

#[tokio::test]
async fn keyless_typed_usage_limit_and_transient_429_do_not_require_a_stored_credential() {
    let provider = "ollama";
    let metadata = haider_protocol::session::SessionMetadataV1 {
        model_catalog_key: None,
        resolved_model: None,
        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/keyless-dispatch".to_owned(),
        provider: provider.to_owned(),
        account_alias: None,
        model: "llama3.1:8b".to_owned(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let factory = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(Vec::new())),
        ManagementSnapshot::new(
            0,
            Vec::new(),
            vec![keyless_summary(provider, "http://127.0.0.1:11434/v1")],
        ),
        VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
        Arc::new(ProductionAccountBuilder::default()),
    );
    let resolver =
        AccountsAttemptResolver::new(factory, metadata, ProviderTuning::default(), None, true);
    for limit in [
        None,
        Some(haider_provider::UsageLimitInfo {
            window: "weekly".into(),
            resets_at_ms: Some(unix_ms_after(Duration::from_secs(5))),
            source: haider_provider::UsageLimitSource::BodyTyped,
            credit_offer: false,
        }),
    ] {
        let error =
            haider_provider::ProviderError::new(ProviderErrorKind::RateLimited, "fake limit")
                .with_usage_limit(limit);
        assert!(matches!(
            resolver
                .resolve(&CredentialAlias::new(provider), &error)
                .await
                .expect("no credential bookkeeping"),
            haider_core::ProviderAttemptDecision::Wait
        ));
    }
}

#[tokio::test]
async fn parked_alternate_eligibility_covers_reset_reauth_new_and_model_windows() {
    let (resolver, current) = fallback_chain_resolver_fixture();
    let factory = resolver.factory;
    let mut metadata = resolver.metadata;
    metadata.account_alias = None;
    metadata.provider_base_url = None;
    let now = unix_ms_after(Duration::ZERO);
    let descriptor = CredentialDescriptor {
        credential_digest: None,
        incarnation: 0,
        alias: CredentialAlias::new("new-alternate"),
        provider: metadata.provider.clone(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "synthetic".into(),
        status: CredentialStatus::Ok,
        active: false,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let mut current_descriptor = descriptor.clone();
    current_descriptor.alias = current.clone();
    let legacy_context = haider_core::UsageMeterAccount {
        descriptor: current_descriptor,
        revision: None,
    };
    for (status, model, expected) in [
        (CredentialStatus::Ok, "claude-sonnet-4", true),
        (CredentialStatus::Expired, "claude-sonnet-4", false),
        (
            CredentialStatus::NeedsAttention {
                reason: CredentialAttentionReason::SourceGone,
            },
            "claude-sonnet-4",
            false,
        ),
        (CredentialStatus::Revoked, "claude-sonnet-4", false),
        (
            CredentialStatus::Limited {
                until_ms: now - 1,
                window: Some("weekly".into()),
                reset_unknown: false,
                additional_windows: vec![],
            },
            "claude-sonnet-4",
            true,
        ),
        (
            CredentialStatus::Limited {
                until_ms: now + 18_000_000,
                window: Some("weekly".into()),
                reset_unknown: false,
                additional_windows: vec![],
            },
            "claude-sonnet-4",
            false,
        ),
        (
            CredentialStatus::Limited {
                until_ms: now + 18_000_000,
                window: Some("weekly_opus".into()),
                reset_unknown: false,
                additional_windows: vec![],
            },
            "claude-sonnet-4",
            true,
        ),
        (
            CredentialStatus::Limited {
                until_ms: now + 18_000_000,
                window: Some("weekly_opus".into()),
                reset_unknown: false,
                additional_windows: vec![],
            },
            "claude-opus-4",
            false,
        ),
    ] {
        let mut alternate = descriptor.clone();
        alternate.status = status;
        *factory.snapshot.lock().expect("snapshot") = vec![alternate];
        metadata.model = model.into();
        assert_eq!(
            matches!(
                AutomaticAlternate {
                    descriptors: &factory.snapshot.lock().expect("snapshot"),
                    provider: &metadata.provider,
                    model: Some(&metadata.model),
                }
                .on_limited(&current, u64::MAX),
                RotationDecision::RotateTo(_)
            ),
            expected,
            "model={model}"
        );
    }
    metadata.model = "claude-sonnet-4".into();
    for (sonnet_reset, expected) in [(now - 1, true), (now + 18_000_000, false)] {
        let mut alternate = descriptor.clone();
        alternate.status = CredentialStatus::Limited {
            until_ms: now + 18_000_000,
            window: Some("weekly_opus".into()),
            reset_unknown: false,
            additional_windows: vec![haider_protocol::credential::LimitedWindowV1 {
                until_ms: sonnet_reset,
                window: Some("weekly_sonnet".into()),
                reset_unknown: false,
            }],
        };
        *factory.snapshot.lock().expect("snapshot") = vec![alternate];
        assert_eq!(
            matches!(
                AutomaticAlternate {
                    descriptors: &factory.snapshot.lock().expect("snapshot"),
                    provider: &metadata.provider,
                    model: Some(&metadata.model),
                }
                .on_limited(&current, u64::MAX),
                RotationDecision::RotateTo(_)
            ),
            expected,
            "all simultaneous windows that cover the requested model must free"
        );
    }
    *factory.snapshot.lock().expect("snapshot") = vec![descriptor.clone()];
    metadata.account_alias = Some(current.as_str().into());
    assert!(
        factory
            .parked_account_resume_cause(
                &metadata,
                current.as_str(),
                None,
                Some(&legacy_context),
                None
            )
            .await
            .is_none(),
        "pinned alias stays pinned"
    );
    metadata.account_alias = None;
    metadata.provider_base_url = Some("http://127.0.0.1:9".into());
    assert!(
        factory
            .parked_account_resume_cause(
                &metadata,
                current.as_str(),
                None,
                Some(&legacy_context),
                None
            )
            .await
            .is_none(),
        "pinned origin stays pinned"
    );
    metadata.provider_base_url = None;
    let mut repaired = descriptor.clone();
    repaired.alias = current.clone();
    *factory.snapshot.lock().expect("snapshot") = vec![repaired];
    assert_eq!(
        factory
            .parked_account_resume_cause(
                &metadata,
                current.as_str(),
                None,
                Some(&legacy_context),
                None
            )
            .await,
        Some(haider_protocol::state::RunResumeCauseV1::Reset),
        "same alias re-authentication clears the wait"
    );
    metadata.provider_base_url = None;
    let mut other = descriptor;
    other.provider = "unrelated".into();
    *factory.snapshot.lock().expect("snapshot") = vec![other];
    assert!(
        factory
            .parked_account_resume_cause(
                &metadata,
                current.as_str(),
                None,
                Some(&legacy_context),
                None
            )
            .await
            .is_none()
    );
}

#[tokio::test]
async fn parked_current_quota_refresh_preserves_timer_and_unknown_cadence() {
    let (resolver, current) = fallback_chain_resolver_fixture();
    let factory = resolver.factory;
    let mut metadata = resolver.metadata;
    metadata.model = "claude-sonnet-4".into();
    metadata.account_alias = Some(current.as_str().into());
    metadata.provider_base_url = None;
    let now = unix_ms_after(Duration::ZERO);
    let future = now + 18_000_000;
    let past = now - 1;
    let limited =
        |window: &str, until_ms, reset_unknown, additional_windows| CredentialStatus::Limited {
            until_ms,
            window: Some(window.into()),
            reset_unknown,
            additional_windows,
        };
    let sonnet = |until_ms| haider_protocol::credential::LimitedWindowV1 {
        until_ms,
        window: Some("weekly_sonnet".into()),
        reset_unknown: false,
    };
    for (status, parked_window, parked_until, expected) in [
        (
            limited("weekly_sonnet", past, false, vec![]),
            "weekly_sonnet",
            Some(future),
            true,
        ),
        (
            limited("weekly_opus", future, false, vec![sonnet(past)]),
            "weekly_sonnet",
            Some(future),
            true,
        ),
        (
            limited("weekly_opus", future, false, vec![]),
            "weekly_sonnet",
            Some(future),
            true,
        ),
        (
            limited("weekly_sonnet", future, false, vec![]),
            "weekly_sonnet",
            Some(future),
            false,
        ),
        (
            limited("weekly_opus", future, false, vec![sonnet(future)]),
            "weekly_sonnet",
            Some(future),
            false,
        ),
        (
            limited("session_5h", future, false, vec![sonnet(past)]),
            "weekly_sonnet",
            Some(future),
            false,
        ),
        // The ordinary reset retains its existing timer and per-run jitter.
        (
            limited("weekly_sonnet", past, false, vec![]),
            "weekly_sonnet",
            Some(past),
            false,
        ),
        // Expired unknown cooldowns retain the bounded Reprobe cadence.
        (
            limited("weekly_sonnet", past, true, vec![]),
            "weekly_sonnet",
            None,
            false,
        ),
        (
            limited("weekly", past, true, vec![]),
            "weekly_sonnet",
            Some(future),
            false,
        ),
        // A scope mismatch in an unchanged provider error is not a new event.
        (
            limited("weekly_opus", future, false, vec![]),
            "weekly_opus",
            Some(future),
            false,
        ),
        (
            limited("weekly_opus", future, true, vec![]),
            "weekly_opus",
            None,
            false,
        ),
        (
            limited("weekly_opus", future, false, vec![]),
            "weekly_sonnet",
            None,
            true,
        ),
    ] {
        let descriptor = CredentialDescriptor {
            credential_digest: None,
            incarnation: 0,
            alias: current.clone(),
            provider: metadata.provider.clone(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "synthetic".into(),
            status,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        };
        *factory.snapshot.lock().expect("snapshot") = vec![descriptor];
        let parked_limit = haider_provider::UsageLimitInfo {
            window: parked_window.into(),
            resets_at_ms: parked_until,
            source: haider_provider::UsageLimitSource::Unknown,
            credit_offer: false,
        };
        let legacy_context = haider_core::UsageMeterAccount {
            descriptor: factory.snapshot.lock().expect("snapshot")[0].clone(),
            revision: None,
        };
        assert_eq!(
            factory
                .parked_account_resume_cause(
                    &metadata,
                    current.as_str(),
                    Some(&parked_limit),
                    Some(&legacy_context),
                    None
                )
                .await,
            expected.then_some(haider_protocol::state::RunResumeCauseV1::Reset),
            "window={parked_window}, original={parked_until:?}"
        );
    }
    let legacy_context = haider_core::UsageMeterAccount {
        descriptor: factory.snapshot.lock().expect("snapshot")[0].clone(),
        revision: None,
    };
    assert!(
        factory
            .parked_account_resume_cause(
                &metadata,
                current.as_str(),
                None,
                Some(&legacy_context),
                None
            )
            .await
            .is_none(),
        "a quota refresh needs the original park context"
    );
}

// Production receipt-failure regression adapted from the independent Astra probe.
#[tokio::test]
async fn astra_gate_fixed_display_failed_receipt_held_plan() {
    production_api_intake_meter_receipt_boundary(true).await;
}

#[tokio::test]
async fn intake_meter_production_legacy_api_failed_receipt() {
    production_api_intake_meter_receipt_boundary(false).await;
}

async fn production_api_intake_meter_receipt_boundary(with_receipt: bool) {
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
            let meter = UsageReportService::with_clock(
                snapshot.clone(),
                None,
                Arc::new(ReqwestUsageMeterHttp::new()) as Arc<dyn UsageMeterHttp>,
                Box::new(move || now),
            )
            .with_account_store(store.clone());
            let original_quota = resolved_quota_account(&store, &original)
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
                    .cached_limit("haider-code", &alias, "weekly", "fake-model")
                    .await
                    .is_some(),
                credits == 0.0
            );
            let validator = SyntheticSuccess {
                lock_path: fail_receipt.then(|| dir.path().join("store.sqlite")),
                writer: StdMutex::new(None),
            };
            let mut providers = test_provider_registry();
            let refresh_fences = RefreshFenceRegistry::default();
            let mut pending = HashMap::new();
            let mut discoveries = AutomaticCatalogDiscoveryQueue::new(true);
            let (sink, mut frames) = channel_sink();
            handle_login(
                &refresh_fences,
                &store,
                &mut accounts,
                &vault,
                &validator,
                &snapshot,
                None,
                &mut providers,
                "astra-synthetic",
                "fake-model",
                &mut pending,
                &mut discoveries,
                &HashSet::new(),
                LoginJob {
                    command_id: "astra-replacement".into(),
                    provider: "haider-code".into(),
                    display_alias: Some(alias.as_str().into()),
                    validation_model: Some("fake-model".into()),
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
                println!("ASTRA_INTAKE real_sqlite_contention_released=true profile_fault=false");
            }
            assert_eq!(
                vault
                    .resolve(&alias)
                    .expect("resolved credential")
                    .expose_secret(),
                b"ASTRA_SYNTHETIC_REPLACEMENT"
            );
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
            println!("ASTRA_INTAKE descriptor_file_is_B=true");
            let funded = meter.overage_funded("haider-code", &alias).await;
            let limit = meter
                .cached_limit("haider-code", &alias, "weekly", "fake-model")
                .await;
            println!(
                "ASTRA_INTAKE with_receipt={with_receipt} fail_receipt={fail_receipt} credits={credits} credential_is_B=true snapshot_is_A={} funded={funded} cached_limit={}",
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
            store.close().await.expect("close synthetic store");
            if !with_receipt && fail_receipt {
                // Reload the actual external descriptor and durable reservation,
                // then run the production pre-ready reconciliation on MemoryVault.
                let restarted_store = open_store(dir.path()).await;
                let mut restarted_accounts = AccountStore::new(Box::new(JsonFileStore::new(
                    dir.path(),
                ))
                    as Box<dyn StoreLike>)
                .expect("reload B after restart");
                assert!(
                    restarted_store
                        .account_meter_incarnation(&alias)
                        .await
                        .expect("pending survived restart")
                        .is_none()
                );
                let restarted_vault: Arc<dyn Vault> = Arc::new(vault);
                reconcile_login_receipts(
                    &restarted_store,
                    &mut restarted_accounts,
                    &VaultProvision::Available(restarted_vault.clone()),
                )
                .await
                .expect("reconcile external B");
                refresh_resolver_snapshot(&snapshot, &restarted_accounts);
                let restarted_meter = UsageReportService::with_clock(
                    snapshot.clone(),
                    None,
                    Arc::new(ReqwestUsageMeterHttp::new()),
                    Box::new(move || now),
                )
                .with_account_store(restarted_store.clone());
                assert!(
                    restarted_meter
                        .current_identity("haider-code", &alias)
                        .await
                        .is_none(),
                    "an in-place re-key remains ambiguous after restart and cannot use A's quota"
                );
                assert!(!restarted_meter.overage_funded("haider-code", &alias).await);
                assert!(
                    restarted_meter
                        .cached_limit("haider-code", &alias, "weekly", "fake-model")
                        .await
                        .is_none()
                );
                // R10 requires a fresh-stage same-command retry for an in-place
                // re-key. It must retain B's external identity and finish the
                // reservation before enabling B's own quota context.
                let retry_validator = SyntheticSuccess {
                    lock_path: None,
                    writer: StdMutex::new(None),
                };
                let (retry_sink, mut retry_frames) = channel_sink();
                handle_login(
                    &refresh_fences,
                    &restarted_store,
                    &mut restarted_accounts,
                    restarted_vault.as_ref(),
                    &retry_validator,
                    &snapshot,
                    None,
                    &mut providers,
                    "astra-synthetic",
                    "fake-model",
                    &mut HashMap::new(),
                    &mut discoveries,
                    &HashSet::new(),
                    LoginJob {
                        command_id: "astra-replacement".into(),
                        provider: "haider-code".into(),
                        display_alias: Some(alias.as_str().into()),
                        validation_model: Some("fake-model".into()),
                        replace_existing: true,
                        secret: Some(Zeroizing::new(b"ASTRA_SYNTHETIC_REPLACEMENT".to_vec())),
                        route: LoginRoute {
                            request_id: RequestId::new("astra-replacement-retry"),
                            sink: retry_sink,
                        },
                    },
                )
                .await;
                assert!(matches!(
                    retry_frames.try_recv().expect("production retry response"),
                    WireFrame::Response {
                        body: ResponseBody::AccountLoginApi { .. },
                        ..
                    }
                ));
                let repaired = restarted_meter
                    .current_identity("haider-code", &alias)
                    .await
                    .expect("B meter identity after reconciliation");
                assert!(repaired.matches_descriptor(&resolved.descriptor));
                let fresh_b = HaiderCodePlanSnapshotV1 {
                    plan: Some("go".into()),
                    plan_label: None,
                    weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
                        percent_remaining: Some(0.0),
                        state: None,
                        resets_at_ms: Some(now + 600_000),
                        grace_until_ms: None,
                    }),
                    usage_credits_usd: Some(7.0),
                    auto_topup_enabled: Some(false),
                    hold: None,
                    models_live: None,
                    refresh_after_s: None,
                    cached: Some(false),
                };
                restarted_meter
                    .capture_haider_code_plan_status(
                        &restarted_store,
                        alias.clone(),
                        fresh_b,
                        PlanMeterValues::default(),
                    )
                    .await
                    .expect("synthetic B funding after repair");
                assert!(
                    restarted_meter
                        .overage_funded_for_request("haider-code", &alias, Some(&repaired))
                        .await
                );
                assert!(
                    !restarted_meter
                        .overage_funded_for_request("haider-code", &alias, Some(&original_quota))
                        .await
                );
                assert!(restarted_store.profile_fault().is_none());
                restarted_store
                    .close()
                    .await
                    .expect("close restarted store");
            }
        }
    }
    assert!(
        inherited.is_empty(),
        "replacement credential inherited original account's held plan: {inherited:?}"
    );
}

async fn check_saved_account_wait_decisions(
    store: SqliteStoreHandle,
    accounts: AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: AccountsSnapshot,
    alias: &CredentialAlias,
    quota: Option<haider_core::UsageMeterAccount>,
) {
    let provider = snapshot.lock().expect("snapshot")[0].provider.clone();
    let mut actor = start_account_actor(AccountActorConfig {
        store,
        accounts,
        vault: vault.clone(),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: snapshot.clone(),
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "saved-account-wait".into(),
        default_model: "fake-model".into(),
        providers: test_provider_registry(),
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
    let factory = AccountsProviderFactory::with_broker(
        snapshot,
        VaultProvision::Available(vault),
        TuningRecordingBuilder::new(),
        broker,
    );
    let mut metadata = enterprise_metadata(&provider, "fake-model");
    for known in [false, true] {
        let limit = haider_provider::UsageLimitInfo {
            window: "weekly".into(),
            resets_at_ms: known.then(|| unix_ms_after(Duration::from_secs(300))),
            source: haider_provider::UsageLimitSource::BodyTyped,
            credit_offer: false,
        };
        let health_at_park = factory
            .record_usage_park(alias.as_str(), &limit, quota.as_ref())
            .await
            .expect("record usage wait");
        for pinned in [false, true] {
            metadata.account_alias = pinned.then(|| alias.as_str().to_owned());
            assert_eq!(
                factory
                    .parked_account_resume_cause(
                        &metadata,
                        alias.as_str(),
                        Some(&limit),
                        quota.as_ref(),
                        health_at_park.as_ref()
                    )
                    .await,
                None,
                "saved account must retain its provider wait: provider={provider}, known={known}, pinned={pinned}"
            );
        }
    }
    actor.shutdown().await;
}

/// Exercise the actor's completion CALL SITE, not just its predicate. A
/// retired producer must neither publish rows nor write them to SQLite.
#[tokio::test]
async fn actor_completion_after_incarnation_mint_rejects_retired_producer() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: Some("synthetic-A".into()),
            alias: CredentialAlias::new("work"),
            provider: KIMI_OAUTH_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "synthetic".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("A");
    let providers = ProviderRegistry::new(
        Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([KIMI_OAUTH_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("authenticated catalog provider");
    let retired = catalog_producer(
        "actor-fence",
        KIMI_OAUTH_PROVIDER_NAME,
        &accounts,
        &providers,
    )
    .expect("A producer");
    accounts
        .mint_incarnation(&CredentialAlias::new("work"))
        .expect("new incarnation");
    let current = catalog_producer(
        "actor-fence",
        KIMI_OAUTH_PROVIDER_NAME,
        &accounts,
        &providers,
    )
    .expect("B producer");
    let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let management =
        ManagementSnapshot::new(0, accounts.list().to_vec(), providers.summaries(&|_| true));
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: Arc::new(MemoryVault::new()),
        validator: Arc::new(ProviderCredentialValidator),
        snapshot,
        management: Some(management.clone()),
        device_discovery: DeviceDiscoverySnapshot::new(true),
        profile_id: "actor-fence".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let current_incarnation = current.incarnation;
    let expected_active_cache_key = Some(current.cache_key.clone());
    for (producer, slug, accepted) in [(retired, "a-private", false), (current, "b-current", true)]
    {
        let key = producer.cache_key.clone();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        actor
            .commands()
            .send(AccountCommand::ProviderModelsRefreshCompleted {
                provider: KIMI_OAUTH_PROVIDER_NAME.into(),
                account_alias: producer.alias.clone(),
                explicit_account: false,
                expected_active_cache_key: expected_active_cache_key.clone(),
                producer,
                cache_key: key.clone(),
                cached: None,
                result: ProviderModelsRefreshResult::Discovery(Ok(DiscoveredCatalog {
                    models: vec![DiscoveredModel {
                        slug: slug.into(),
                        display_name: slug.into(),
                        context_window: None,
                        max_output_tokens: None,
                        description: None,
                        default_effort: None,
                        supported_efforts: vec![],
                        visible: true,
                        priority: None,
                        use_responses_lite: None,
                        extensions: None,
                    }],
                    etag: None,
                })),
                completed: ProviderModelsRefreshCompletion::internal(sender),
            })
            .await
            .expect("completion command");
        let result = tokio::time::timeout(Duration::from_secs(10), receiver)
            .await
            .expect("completion deadline")
            .expect("completion");
        assert_eq!(
            result.is_ok(),
            accepted,
            "actor must fence the retired producer"
        );
        assert_eq!(
            store
                .provider_models(key.into())
                .await
                .expect("durable rows")
                .is_some(),
            accepted
        );
        let view = management.read().expect("management");
        assert!(
            !view
                .providers
                .iter()
                .any(|row| row.models.contains(&"a-private".into()))
        );
        if accepted {
            let summary = view
                .providers
                .iter()
                .find(|row| row.provider == KIMI_OAUTH_PROVIDER_NAME)
                .expect("current summary");
            let scope = summary
                .catalog_scope
                .as_ref()
                .expect("authenticated catalog owner");
            assert_eq!(scope.account_alias.as_deref(), Some("work"));
            assert_eq!(scope.account_incarnation, current_incarnation);
            assert!(!scope.key.is_empty());
        }
    }
    actor.shutdown().await;
    store.close().await.expect("close");
}

#[test]
fn transient_linked_source_failure_preserves_proof_and_recovery_requeues() {
    let profile = test_store_dir();
    let root = profile.path().join("kimi-source");
    write_linked_kimi_source(&root, "synthetic-A", "kimi-code.json");
    let file = root.join("credentials/kimi-code.json");
    let bytes = std::fs::read(&file).expect("source bytes");
    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("registry");
    registry
        .enroll(CredentialSourceKind::KimiCodeHome, &root, None)
        .expect("enroll");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("initial scan");
    let original = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("A")
        .clone();
    std::fs::write(&file, b"{").expect("partial write");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("partial scan");
    let partial = accounts
        .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
        .expect("partial")
        .clone();
    assert_eq!(original.incarnation, partial.incarnation);
    assert_eq!(original.credential_digest, partial.credential_digest);
    std::fs::write(&file, bytes).expect("restore source");
    reconcile_credential_sources(&mut registry, &mut accounts).expect("recovery");
    assert_eq!(
        original.incarnation,
        accounts
            .active_for_provider(KIMI_OAUTH_PROVIDER_NAME)
            .expect("recovered")
            .incarnation
    );
    let mut providers = ProviderRegistry::new(
        Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([KIMI_OAUTH_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("linked provider registry");
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    clear_catalogs_after_account_change(&[partial], &accounts, &mut providers, &mut pending);
    assert!(pending.providers.contains(KIMI_OAUTH_PROVIDER_NAME));
}

#[tokio::test]
async fn same_account_linked_rotation_race_completes_then_reconciles_and_retries() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let root = dir.path().join("grok-source");
    write_linked_grok_source(&root, "stable-user", "stable@example.test");
    let mut sources = CredentialSourceRegistry::load(dir.path()).expect("registry");
    sources
        .enroll(CredentialSourceKind::GrokHome, &root, None)
        .expect("enroll");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut sources, &mut accounts).expect("A scan");
    let incarnation = accounts
        .active_for_provider(GROK_OAUTH_PROVIDER_NAME)
        .expect("A")
        .incarnation;
    let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let sources = Arc::new(StdMutex::new(sources));
    let file = root.join("auth.json");
    let bytes = std::fs::read_to_string(&file).expect("synthetic source");
    std::fs::write(
        &file,
        bytes.replace("grok-access-token-fixture", "grok-access-token-rotated"),
    )
    .expect("same-user rotation");
    let providers = ProviderRegistry::new(
        Box::new(TestProviderStore::default()) as Box<dyn ProviderRegistryStoreLike>,
        initial_provider_profiles(
            &std::collections::BTreeSet::from([GROK_OAUTH_PROVIDER_NAME.to_owned()]),
            "unused",
        ),
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("linked provider registry");
    let (commands, mut received) = mpsc::channel(8);
    let broker = CredentialBroker::new(
        Arc::new(MemoryVault::new()),
        OAuthProviderCatalog::default(),
        snapshot,
        commands.clone(),
    )
    .expect("broker");
    let discoverer: Arc<dyn ProviderModelDiscoverer> = Arc::new(BlockingModelDiscoverer {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        seen: StdMutex::new(Vec::new()),
        results: StdMutex::new(std::collections::VecDeque::new()),
    });
    let mut tasks = JoinSet::new();
    let mut routes = HashMap::new();
    let mut followers = HashMap::new();
    let mut refreshing = HashSet::new();
    begin_provider_models_refresh(
        &store,
        &accounts,
        &providers,
        "race-profile",
        &sources,
        Some(&broker),
        &discoverer,
        &commands,
        &mut tasks,
        &mut routes,
        &mut followers,
        &mut refreshing,
        GROK_OAUTH_PROVIDER_NAME.into(),
        None,
        ProviderModelsRefreshCompletion::Automatic,
    )
    .await;
    let first = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .expect("completion deadline")
        .expect("completion");
    assert!(matches!(
        first,
        AccountCommand::ProviderModelsRefreshCompleted {
            result: ProviderModelsRefreshResult::Credential(_),
            ..
        }
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await
            .expect("reconcile deadline"),
        Some(AccountCommand::ReconcileSources)
    ));
    reconcile_credential_sources(&mut sources.lock().expect("registry"), &mut accounts)
        .expect("B scan");
    assert_eq!(
        accounts
            .active_for_provider(GROK_OAUTH_PROVIDER_NAME)
            .expect("B")
            .incarnation,
        incarnation
    );
    let retry = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .expect("retry deadline")
        .expect("retry");
    let AccountCommand::RetryCatalogAfterSourceReconcile { provider } = retry else {
        panic!("expected catalog retry");
    };
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    retry_catalog_after_source_reconcile(&provider, &accounts, &providers, &sources, &mut pending);
    assert!(pending.providers.contains(GROK_OAUTH_PROVIDER_NAME));
    // An unreadable source must not create an unbounded retry loop.
    std::fs::write(&file, b"{").expect("partial write");
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    retry_catalog_after_source_reconcile(&provider, &accounts, &providers, &sources, &mut pending);
    assert!(pending.is_empty());
    while tasks.join_next().await.is_some() {}
    store.close().await.expect("close");
}

#[test]
fn frozen_resilience_selections_are_fenced_by_active_incarnation() {
    let mut accounts = memory_accounts();
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: Some("synthetic".into()),
            alias: CredentialAlias::new("work"),
            provider: OPENAI_PROVIDER_NAME.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "synthetic".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
        .expect("A");
    let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let factory = AccountsProviderFactory::new(
        snapshot.clone(),
        VaultProvision::Unsupported,
        Arc::new(ProductionAccountBuilder::default()),
    )
    .with_resilience(AccountsResilienceConfig {
        fallback_chain: vec![ProviderTargetV1 {
            provider: OPENAI_PROVIDER_NAME.into(),
            model: Some("a-private".into()),
        }],
        promotion_targets: HashMap::new(),
    });
    let mut profile = test_provider_registry()
        .summary(OPENAI_PROVIDER_NAME, &|_| true)
        .expect("profile");
    let mut model = profile.model_details[0].clone();
    model.name = "a-private".into();
    model.source = Some(haider_rpc::ModelDetailSourceWire::Remote);
    profile.model_details = vec![model];
    assert!(factory.resilience_model_is_current(&profile, "a-private"));
    accounts
        .mint_incarnation(&CredentialAlias::new("work"))
        .expect("B");
    *snapshot.lock().expect("snapshot") = accounts.list().to_vec();
    assert!(!factory.resilience_model_is_current(&profile, "a-private"));
    profile.model_details[0].source = Some(haider_rpc::ModelDetailSourceWire::Configured);
    assert!(
        factory.resilience_model_is_current(&profile, "a-private"),
        "explicit configuration survives"
    );
}

#[test]
fn persisted_configured_deployment_turns_share_the_selection_availability_rule() {
    let mut summary = keyless_summary("azure-test", "https://synthetic.openai.azure.com/openai/v1");
    summary.models = vec!["my-deployment".into()];
    summary.inventory = haider_rpc::ModelInventoryWire::Configured;
    summary.inventory_authority = haider_rpc::ModelInventoryAuthorityWire::Advisory;
    let management = ManagementSnapshot::new(0, Vec::new(), vec![summary.clone()]);
    let factory = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(Vec::new())),
        management.clone(),
        VaultProvision::Unsupported,
        Arc::new(ProductionAccountBuilder::default()),
    );
    let metadata = enterprise_metadata("azure-test", "my-deployment");
    for (reason, selectable) in [
        (
            "model list not fetched — fetch models before selecting",
            false,
        ),
        (
            "server returned 503 for /models — retry model-list fetch",
            true,
        ),
        (
            "configured (unverified): server returned 404 for /models",
            true,
        ),
    ] {
        summary.availability = if selectable {
            ProviderAvailabilityWire::Available
        } else {
            ProviderAvailabilityWire::Unavailable
        };
        summary.availability_reason = Some(reason.into());
        management.publish(
            1,
            Vec::new(),
            vec![summary.clone()],
            HashMap::new(),
            HashMap::new(),
        );
        let result = factory.admit_persisted_model(&metadata);
        assert_eq!(result.is_ok(), selectable);
        if !selectable {
            assert_eq!(result.expect_err("refusal").message, reason);
        }
    }
    // A FRESH successful empty list is definite negative evidence. (An aged
    // one is uncertainty and stays selectable by the shared aging rule —
    // `project_inventory_at_time`; the old fixture time of 1 ms was aged.)
    let fresh_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis(),
    )
    .expect("millisecond clock fits u64");
    summary.inventory = haider_rpc::ModelInventoryWire::Fetched {
        fetched_at_ms: fresh_ms,
    };
    summary.models.clear();
    summary.availability = ProviderAvailabilityWire::Unavailable;
    summary.availability_reason = Some("model list is empty".into());
    management.publish(
        2,
        Vec::new(),
        vec![summary.clone()],
        HashMap::new(),
        HashMap::new(),
    );
    assert!(factory.admit_persisted_model(&metadata).is_err());
    summary.endpoint = Some("http://127.0.0.1:18123/v1".into());
    summary.availability = ProviderAvailabilityWire::Unavailable;
    management.publish(3, Vec::new(), vec![summary], HashMap::new(), HashMap::new());
    assert!(
        factory.admit_persisted_model(&metadata).is_err(),
        "configured deployments share availability across origins"
    );
}

#[test]
fn management_read_ages_configured_admission_without_rewriting_the_published_list() {
    let mut summary = keyless_summary("work", "http://127.0.0.1:19373/v1");
    summary.catalog = haider_rpc::ProviderCatalogKindWire::Custom;
    summary.configured_models = vec!["deployment".into()];
    summary.models.clear();
    summary.model_details.clear();
    summary.default_model = None;
    summary.inventory = haider_rpc::ModelInventoryWire::Fetched { fetched_at_ms: 1 };
    summary.inventory_authority = haider_rpc::ModelInventoryAuthorityWire::Authoritative;
    summary.availability = ProviderAvailabilityWire::Unavailable;
    summary.catalog_scope = Some(haider_rpc::ProviderCatalogScopeWire {
        target_incarnation: None,
        source_key: None,
        key: "pending".into(),
        account_alias: None,
        account_incarnation: None,
    });
    summary.catalog_scope =
        AccountsProviderFactory::descriptor_catalog_key(&summary, None).map(|key| {
            haider_rpc::ProviderCatalogScopeWire {
                target_incarnation: None,
                source_key: None,
                key,
                account_alias: None,
                account_incarnation: None,
            }
        });
    let management = ManagementSnapshot::new(7, Vec::new(), vec![summary]);
    let view = management.read().expect("aged view");
    assert_eq!(view.revision, 7);
    assert!(view.providers[0].model_is_selectable("deployment"));
    assert!(
        crate::model_select::ModelSelectionAuthority::new(None, Some(view.providers))
            .validate_selection_with_status("work", None, "deployment")
            .is_ok()
    );
    let factory = AccountsProviderFactory::new_with_management(
        Arc::new(StdMutex::new(Vec::new())),
        management.clone(),
        VaultProvision::Unsupported,
        Arc::new(ProductionAccountBuilder::default()),
    );
    assert!(
        factory
            .admit_persisted_model(&enterprise_metadata("work", "deployment"))
            .is_ok()
    );
    assert!(
        management
            .inspect(|published| published.providers[0].models.is_empty())
            .expect("raw snapshot")
    );
    let mut retired = management.read().expect("aged view").providers.remove(0);
    retired.catalog_scope.as_mut().expect("producer scope").key = "retired-owner".into();
    management.publish(8, Vec::new(), vec![retired], HashMap::new(), HashMap::new());
    assert!(
        factory
            .admit_persisted_model(&enterprise_metadata("work", "deployment"))
            .is_err()
    );
}

#[tokio::test]
async fn pending_fetched_default_recovery_keeps_its_owner_and_drops_retired_owners() {
    for (model, retire, expected) in [
        ("a-private", false, Some("a-private")),
        ("a-private", true, None),
        ("configured-deployment", true, Some("configured-deployment")),
    ] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let mut accounts = memory_accounts();
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: Some("synthetic-A".into()),
                alias: CredentialAlias::new("work"),
                provider: "work".into(),
                base_url: None,
                auth_method: AuthMethod::ApiKey,
                identity: "synthetic".into(),
                status: CredentialStatus::Ok,
                active: true,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("A");
        let mut providers = test_provider_registry();
        providers
            .configure(ProviderConfigureInput {
                provider: "work".into(),
                api_family: Some(ProviderApiFamilyWire::OpenAiChatCompletions),
                origin: Some("https://synthetic.example.test/v1".into()),
                auth_requirement: Some(ProviderAuthRequirementWire::ApiKey),
                enabled: true,
                models: vec!["configured-deployment".into()],
                default_model: Some("configured-deployment".into()),
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                trust: None,
            })
            .expect("provider");
        let owner = catalog_selection_scope("work", &accounts, &providers);
        providers
            .reconcile_catalog_scope("work", owner.clone())
            .expect("scope");
        if model == "a-private" {
            providers.replace_discovered_models(
                "work".into(),
                vec![DiscoveredModel {
                    slug: model.into(),
                    display_name: model.into(),
                    context_window: None,
                    max_output_tokens: None,
                    description: None,
                    default_effort: None,
                    supported_efforts: vec![],
                    visible: true,
                    priority: None,
                    use_responses_lite: None,
                    extensions: None,
                }],
                u64::MAX,
            );
        } else {
            providers.models_unsupported("work", "not supported".into());
        }
        providers
            .set_default_model("work", model)
            .expect("validated selection");
        let (json, digest) = command_json(&SetDefaultModelIdentity {
            provider: "work".into(),
            model: model.into(),
            expected_revision: 0,
        })
        .expect("identity");
        store
            .management_claim_receipt::<ProviderReceipt>(
                "pending-default".into(),
                ACCOUNT_SET_DEFAULT_MODEL_METHOD.into(),
                digest,
                json,
                Some(
                    serde_json::to_string(&SetDefaultModelRecovery {
                        catalog_selection_key: owner,
                    })
                    .expect("recovery"),
                ),
                Some(0),
            )
            .await
            .expect("claim");
        if retire {
            accounts
                .mint_incarnation(&CredentialAlias::new("work"))
                .expect("B");
        }
        providers.clear_discovered_models("work");
        reconcile_provider_receipts(&store, "test-profile", &accounts, &mut providers)
            .await
            .expect("crash recovery");
        assert_eq!(
            providers
                .get("work")
                .expect("profile")
                .default_model
                .as_deref(),
            expected
        );
        assert_eq!(
            providers.get("work").expect("profile").configured_models,
            ["configured-deployment"]
        );
        assert!(
            store
                .management_receipts(ACCOUNT_SET_DEFAULT_MODEL_METHOD.into())
                .await
                .expect("receipts")
                .iter()
                .all(|row| row.state == "committed")
        );
        store.close().await.expect("close");
    }
}

/// Exercise the real vault-first login at the descriptor persistence boundary.
/// A failed commit must not let a discovery read B's bytes as A, even when A
/// was migrated without a credential digest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_login_fences_reads_until_commit_or_rollback() {
    struct HeldDescriptorStore {
        durable: StdMutex<Vec<CredentialDescriptor>>,
        armed: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        released: (StdMutex<bool>, std::sync::Condvar),
        fail: bool,
    }
    struct HeldStore(Arc<HeldDescriptorStore>);
    impl StoreLike for HeldStore {
        fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
            Ok(floor + 1)
        }
        fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
            Ok(self.0.durable.lock().expect("durable rows").clone())
        }
        fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
            if self.0.armed.swap(false, Ordering::AcqRel) {
                self.0.entered.notify_one();
                let (lock, wake) = &self.0.released;
                let (released, _) = wake
                    .wait_timeout_while(
                        lock.lock().expect("release lock"),
                        Duration::from_secs(30),
                        |released| !*released,
                    )
                    .expect("held descriptor commit");
                assert!(*released, "test released the descriptor commit");
                if self.0.fail {
                    return Err(HaiderError::new(
                        ErrorCode::StoreLocked,
                        "synthetic descriptor failure",
                        true,
                    ));
                }
            }
            *self.0.durable.lock().expect("durable rows") = descriptors.to_vec();
            Ok(())
        }
    }
    struct SuccessValidator;
    #[async_trait::async_trait]
    impl CredentialValidator for SuccessValidator {
        fn supports(&self, provider: &str) -> bool {
            provider == "anthropic"
        }
        async fn validate(
            &self,
            _provider: &str,
            _model: &str,
            _secret: &[u8],
            _endpoint: Option<&str>,
        ) -> Result<ValidatedIdentity, ValidationError> {
            Ok(ValidatedIdentity {
                identity: "synthetic key B".into(),
            })
        }
    }
    for legacy in [false, true] {
        for failure in [0, 1, 2] {
            for prior_missing in [false, true] {
                let dir = test_store_dir();
                let store = open_store(dir.path()).await;
                let alias = CredentialAlias::new("work");
                let prior = CredentialDescriptor {
                    incarnation: 1,
                    credential_digest: (!legacy)
                        .then(|| blake3::hash(b"SYNTHETIC_KEY_A").to_hex().to_string()),
                    alias: alias.clone(),
                    provider: "anthropic".into(),
                    base_url: None,
                    auth_method: AuthMethod::ApiKey,
                    identity: "synthetic key A".into(),
                    status: CredentialStatus::Ok,
                    active: true,
                    label: None,
                    account_identity: None,
                    created_at_ms: None,
                };
                let held = Arc::new(HeldDescriptorStore {
                    durable: StdMutex::new(vec![prior.clone()]),
                    armed: std::sync::atomic::AtomicBool::new(true),
                    entered: tokio::sync::Notify::new(),
                    released: (StdMutex::new(false), std::sync::Condvar::new()),
                    fail: failure == 1,
                });
                let backing: Box<dyn StoreLike> = Box::new(HeldStore(Arc::clone(&held)));
                let mut accounts = AccountStore::new(backing).expect("held accounts");
                let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![prior.clone()]));
                let vault = Arc::new(MemoryVault::new());
                if !prior_missing {
                    vault.put(&alias, b"SYNTHETIC_KEY_A").expect("seed A");
                }
                let fences = RefreshFenceRegistry::default();
                let (commands, _receiver) = mpsc::channel(2);
                let broker = CredentialBroker::new_with_fences(
                    vault.clone() as Arc<dyn Vault>,
                    OAuthProviderCatalog::default(),
                    Arc::clone(&snapshot),
                    commands,
                    fences.clone(),
                )
                .expect("API key broker");
                if prior_missing {
                    assert!(broker.resolve(&prior).await.is_err());
                } else {
                    assert_eq!(
                        broker
                            .resolve(&prior)
                            .await
                            .expect("A before replacement")
                            .expose_secret(),
                        b"SYNTHETIC_KEY_A"
                    );
                }
                let (sink, mut frames) = channel_sink();
                let mut job = login_job(
                    "synthetic-replace",
                    "synthetic-replace-request",
                    Some(b"SYNTHETIC_KEY_B"),
                    &sink,
                );
                job.replace_existing = true;
                let task_store = store.clone();
                let task_snapshot = Arc::clone(&snapshot);
                let task_vault = Arc::clone(&vault);
                let task = tokio::spawn(async move {
                    handle_login(
                        &fences,
                        &task_store,
                        &mut accounts,
                        task_vault.as_ref(),
                        &SuccessValidator,
                        &task_snapshot,
                        None,
                        &mut login_registry(),
                        "synthetic-profile",
                        "claude-test",
                        &mut HashMap::new(),
                        &mut AutomaticCatalogDiscoveryQueue::new(true),
                        &HashSet::new(),
                        job,
                    )
                    .await;
                });
                let entered =
                    tokio::time::timeout(Duration::from_secs(10), held.entered.notified()).await;
                let read =
                    tokio::time::timeout(Duration::from_secs(10), broker.resolve(&prior)).await;
                if failure == 2 {
                    store.clone().close().await.expect("inject receipt failure");
                }
                *held.released.0.lock().expect("release commit") = true;
                held.released.1.notify_all();
                task.await.expect("login task");
                entered.expect("replacement reached descriptor commit");
                assert!(
                    read.expect("read completed").is_err(),
                    "legacy={legacy}, failure={failure}, prior_missing={prior_missing}: B cannot be returned under A's descriptor"
                );
                let frame = frames.try_recv().expect("login response");
                if failure == 1 {
                    assert!(matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::Error { .. },
                            ..
                        }
                    ));
                    if prior_missing {
                        assert!(
                            broker.resolve(&prior).await.is_err(),
                            "rollback deleted uncommitted B"
                        );
                    } else {
                        assert_eq!(
                            broker
                                .resolve(&prior)
                                .await
                                .expect("A after rollback")
                                .expose_secret(),
                            b"SYNTHETIC_KEY_A"
                        );
                    }
                } else if failure == 2 {
                    assert!(matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::Error { .. },
                            ..
                        }
                    ));
                    assert_eq!(
                        snapshot.lock().expect("old published snapshot")[0].incarnation,
                        prior.incarnation
                    );
                    assert_eq!(
                        vault
                            .resolve(&alias)
                            .expect("committed B vault")
                            .expose_secret(),
                        b"SYNTHETIC_KEY_B"
                    );
                    assert!(
                        broker.resolve(&prior).await.is_err(),
                        "failed receipt publication cannot expose B under legacy A"
                    );
                } else {
                    assert!(matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::AccountLoginApi { .. },
                            ..
                        }
                    ));
                    assert!(
                        broker.resolve(&prior).await.is_err(),
                        "retired descriptor cannot read B"
                    );
                    let current = snapshot.lock().expect("snapshot")[0].clone();
                    assert!(current.incarnation > prior.incarnation);
                    assert_eq!(
                        broker
                            .resolve(&current)
                            .await
                            .expect("B after commit")
                            .expose_secret(),
                        b"SYNTHETIC_KEY_B"
                    );
                }
                broker.shutdown().await;
                if failure != 2 {
                    store.close().await.expect("close store");
                }
            }
        }
    }
}

#[tokio::test]
async fn configured_unverified_is_excluded_from_automatic_failover() {
    use haider_core::ProviderAttemptResolver as _;
    let (mut resolver, current) = fallback_chain_resolver_fixture();
    let mut summary = keyless_summary(
        OPENAI_PROVIDER_NAME,
        "https://synthetic.openai.azure.com/openai/v1",
    );
    summary.models = vec!["gpt-test".into()];
    summary.configured_models = vec!["gpt-test".into()];
    summary.default_model = Some("gpt-test".into());
    summary.inventory = haider_rpc::ModelInventoryWire::Configured;
    summary.inventory_authority = haider_rpc::ModelInventoryAuthorityWire::Advisory;
    summary.availability = ProviderAvailabilityWire::Available;
    summary.availability_reason =
        Some("configured (unverified): server returned 404 for /models".into());
    let management = ManagementSnapshot::new(0, Vec::new(), vec![summary.clone()]);
    resolver.factory.management = Some(management.clone());
    let quota = ProviderError::new(ProviderErrorKind::QuotaExhausted, "synthetic quota");
    assert!(matches!(
        resolver
            .resolve_fallback(&current, &quota)
            .await
            .expect("decision"),
        haider_core::ProviderAttemptDecision::Stop
    ));
    summary.inventory = haider_rpc::ModelInventoryWire::Fetched {
        fetched_at_ms: u64::MAX,
    };
    management.publish(1, Vec::new(), vec![summary], HashMap::new(), HashMap::new());
    assert!(matches!(
        resolver
            .resolve_fallback(&current, &quota)
            .await
            .expect("positive control"),
        haider_core::ProviderAttemptDecision::Switch(_)
    ));
}

#[tokio::test]
async fn startup_reconciles_legacy_defaults_against_only_active_hydrated_inventory() {
    for (default, expected) in [
        ("a-private-beta", Some("a-private-beta")),
        ("foreign-private", None),
    ] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        // The first store open bootstraps schema zero; a real upgrade is a reopen.
        store.close().await.expect("close seed");
        let store = open_store(dir.path()).await;
        let mut profile = removable_provider_profile("work");
        profile.api_family = ProviderApiFamilyWire::OpenAiChatCompletions;
        profile.auth_requirement = ProviderAuthRequirementWire::None;
        profile.base_url = Some("http://127.0.0.1:19373/v1".into());
        profile.configured_models.clear();
        profile.default_model = Some(default.into());
        profile.catalog_selection_key = None;
        JsonProviderRegistryStore::new(dir.path())
            .save(&[profile.clone()])
            .expect("legacy file");
        let provider_store: Box<dyn ProviderRegistryStoreLike> =
            Box::new(JsonProviderRegistryStore::new(dir.path()));
        let providers = ProviderRegistry::new(
            provider_store,
            vec![],
            Arc::new(CachedProviderModelSource::default()),
        )
        .expect("registry");
        let accounts = memory_accounts();
        let key =
            active_catalog_cache_key("work", &accounts, &providers).expect("anonymous producer");
        let models = ["a-private-alpha", "a-private-beta"].map(|slug| DiscoveredModel {
            slug: slug.into(),
            display_name: slug.into(),
            context_window: None,
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: vec![],
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        });
        store
            .put_provider_models(
                key.into(),
                serde_json::to_string(&models).expect("models"),
                None,
                1,
            )
            .await
            .expect("seed active cache");
        let mut runtime = AccountsRuntime::initialize(
            &store,
            &AccountsDependencies {
                vault: VaultProvision::Unsupported,
                ..AccountsDependencies::default()
            },
            dir.path(),
            "startup-legacy",
            "startup-legacy",
            "unused",
            &std::collections::BTreeSet::new(),
            true,
            None,
        )
        .await
        .expect("startup");
        let persisted = JsonProviderRegistryStore::new(dir.path())
            .load()
            .expect("persisted");
        let persisted = persisted
            .iter()
            .find(|row| row.provider_id == "work")
            .expect("work");
        assert_eq!(
            persisted.default_model.as_deref(),
            expected,
            "startup must persist ownership even when summary alone would hide a foreign default"
        );
        assert!(persisted.catalog_selection_key.is_some());
        runtime.actor.take().expect("actor").shutdown().await;
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn stale_catalog_refreshes_in_background_without_refusing_existing_admission() {
    struct UncertainCatalog(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl ProviderModelDiscoverer for UncertainCatalog {
        async fn discover(
            &self,
            _source: CatalogSource,
            _destination: CatalogDestination,
            _access: Option<&str>,
            _etag: Option<&str>,
        ) -> Result<DiscoveredCatalog, CatalogError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(CatalogError::Transport {
                reason: "synthetic timeout / 503".into(),
            })
        }
    }
    for origin in [
        "https://synthetic.openai.azure.com/openai/v1",
        "http://127.0.0.1:19373/v1",
    ] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let source = Arc::new(CachedProviderModelSource::default());
        let mut profile = removable_provider_profile("work");
        profile.api_family = ProviderApiFamilyWire::OpenAiChatCompletions;
        profile.auth_requirement = ProviderAuthRequirementWire::None;
        profile.base_url = Some(origin.into());
        profile.configured_models = vec!["deployment".into()];
        profile.default_model = Some("deployment".into());
        let provider_store: Box<dyn ProviderRegistryStoreLike> =
            Box::new(TestProviderStore::default());
        let providers =
            ProviderRegistry::new(provider_store, vec![profile], source.clone()).expect("registry");
        providers.replace_discovered_models(
            "work".into(),
            vec![DiscoveredModel {
                slug: "deployment".into(),
                display_name: "deployment".into(),
                context_window: Some(123_456),
                max_output_tokens: None,
                description: None,
                default_effort: None,
                supported_efforts: vec![],
                visible: true,
                priority: None,
                use_responses_lite: None,
                extensions: None,
            }],
            1,
        );
        let accounts = memory_accounts();
        let snapshot = Arc::new(StdMutex::new(Vec::new()));
        let management =
            ManagementSnapshot::new(0, Vec::new(), catalog_summaries(&accounts, &providers));
        let factory = AccountsProviderFactory::new_with_management(
            snapshot.clone(),
            management.clone(),
            VaultProvision::Unsupported,
            Arc::new(ProductionAccountBuilder::default()),
        );
        let metadata = enterprise_metadata("work", "deployment");
        assert!(
            factory.admit_persisted_model(&metadata).is_ok(),
            "old successful list admits existing sessions"
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (commands, receiver) = mpsc::channel(ACTOR_CAPACITY);
        let (force_stop, forced) = watch::channel(false);
        let mut actor = spawn_account_actor(
            AccountActorConfig {
                store: store.clone(),
                accounts,
                vault: Arc::new(MemoryVault::default()),
                validator: Arc::new(ProviderCredentialValidator),
                snapshot,
                management: Some(management.clone()),
                device_discovery: DeviceDiscoverySnapshot::new(false),
                profile_id: "stale-background".into(),
                default_model: "unused".into(),
                providers,
                provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                reserved_aliases: HashSet::new(),
                refresh_fences: RefreshFenceRegistry::default(),
                source_registry: empty_source_registry(),
                source_snapshot: empty_source_snapshot(),
            },
            commands,
            receiver,
            force_stop,
            forced,
            None,
            Arc::new(UncertainCatalog(calls.clone())),
            Arc::new(UnreachableGcloud),
            Arc::new(StrictNoNativeCredentialStore),
        );
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let view = management.read().expect("view");
                if calls.load(Ordering::SeqCst) > 0
                    && view.providers.iter().any(|row| {
                        row.availability_reason
                            .as_deref()
                            .is_some_and(|reason| reason.contains("synthetic timeout"))
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("automatic refresh observed without an admission request");
        assert!(
            factory.admit_persisted_model(&metadata).is_ok(),
            "refresh uncertainty admits the existing session"
        );
        let summary = management
            .read()
            .expect("view")
            .providers
            .into_iter()
            .find(|row| row.provider == "work")
            .expect("work");
        assert!(
            crate::model_select::ModelSelectionAuthority::new(None, Some(vec![summary]))
                .validate_selection_with_status("work", None, "deployment")
                .is_ok(),
            "new session is admitted too"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "backoff bounds repeated stale refreshes"
        );
        actor.shutdown().await;
        store.close().await.expect("close");
    }
}

#[test]
fn daemon_turn_and_new_session_admission_agree_across_configured_provider_kinds() {
    for catalog in [
        haider_rpc::ProviderCatalogKindWire::Custom,
        haider_rpc::ProviderCatalogKindWire::Public,
        haider_rpc::ProviderCatalogKindWire::Authenticated,
        haider_rpc::ProviderCatalogKindWire::Offline,
        haider_rpc::ProviderCatalogKindWire::Adapter,
    ] {
        for (inventory, available) in [
            (haider_rpc::ModelInventoryWire::Configured, false),
            (haider_rpc::ModelInventoryWire::Configured, true),
            (
                haider_rpc::ModelInventoryWire::Stale {
                    fetched_at_ms: 1,
                    reason: "synthetic timeout / 503".into(),
                },
                true,
            ),
            (
                haider_rpc::ModelInventoryWire::Fetched {
                    fetched_at_ms: u64::MAX,
                },
                true,
            ),
        ] {
            let mut summary = keyless_summary("synthetic", "http://127.0.0.1:19373/v1");
            summary.catalog = catalog;
            summary.models = vec!["deployment".into()];
            summary.configured_models = vec!["deployment".into()];
            summary.inventory = inventory.clone();
            summary.availability = if available {
                ProviderAvailabilityWire::Available
            } else {
                ProviderAvailabilityWire::Unavailable
            };
            summary.inventory_authority = haider_rpc::ModelInventoryAuthorityWire::Advisory;
            let descriptor = a18_descriptor("configured-owner", "synthetic", "configured owner");
            if catalog == haider_rpc::ProviderCatalogKindWire::Authenticated {
                summary.auth_methods = vec![AuthMethod::OAuth];
            }
            let management = ManagementSnapshot::new(0, Vec::new(), Vec::new());
            management.publish(
                1,
                vec![descriptor.clone()],
                vec![summary.clone()],
                HashMap::from([(
                    summary.provider.clone(),
                    ProviderModelCacheKey::for_account(&summary.provider, &descriptor),
                )]),
                HashMap::new(),
            );
            let factory = AccountsProviderFactory::new_with_management(
                Arc::new(StdMutex::new(vec![descriptor])),
                management.clone(),
                VaultProvision::Unsupported,
                Arc::new(ProductionAccountBuilder::default()),
            );
            let metadata = enterprise_metadata("synthetic", "deployment");
            assert_eq!(
                factory.admit_persisted_model(&metadata).is_ok(),
                available,
                "{catalog:?} {inventory:?}"
            );
            assert_eq!(
                crate::model_select::ModelSelectionAuthority::new(None, Some(vec![summary]))
                    .validate_selection_with_status("synthetic", None, "deployment")
                    .is_ok(),
                available
            );
            management.publish(2, Vec::new(), Vec::new(), HashMap::new(), HashMap::new());
            assert!(
                factory.admit_persisted_model(&metadata).is_err(),
                "provider removal is definitive for {catalog:?}"
            );
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RecordedAdapterRoute {
    provider: String,
    descriptor_endpoint: Option<String>,
    profile_endpoint: Option<String>,
}

#[derive(Default)]
struct RouteBoundaryRecordingBuilder {
    routes: StdMutex<Vec<RecordedAdapterRoute>>,
}

impl AccountProviderBuilder for RouteBoundaryRecordingBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        haider_provider::BUILTIN_PROVIDER_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn build(
        &self,
        _provider: &str,
        _credential: haider_accounts::SecretHandle,
        _model: &str,
        _alias: &CredentialAlias,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        Ok(Arc::new(haider_provider::FakeProvider::new(Vec::new())))
    }

    fn build_profile_descriptor(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        self.routes
            .lock()
            .expect("record route")
            .push(RecordedAdapterRoute {
                provider: descriptor.provider.clone(),
                descriptor_endpoint: descriptor.base_url.clone(),
                profile_endpoint: profile.and_then(|profile| profile.endpoint.clone()),
            });
        self.build(&descriptor.provider, credential, model, &descriptor.alias)
    }
}

#[tokio::test]
async fn run_route_recovery_tests_fallback_honors_explicit_selectors() {
    for (account_pin, endpoint_pin, rebind_only) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        let (mut resolver, current) = fallback_chain_resolver_fixture();
        let builder = Arc::new(RouteBoundaryRecordingBuilder::default());
        resolver.factory.builder = builder.clone();
        resolver.metadata.provider_base_url =
            endpoint_pin.then(|| "http://127.0.0.1:31701/v1".into());
        resolver.metadata.provider_rebind_id =
            (account_pin || endpoint_pin || rebind_only).then(|| "previous-provider-route".into());
        resolver.metadata.account_alias = account_pin.then(|| current.as_str().to_owned());
        let decision = resolver
            .resolve_fallback(
                &current,
                &haider_provider::ProviderError::new(
                    ProviderErrorKind::QuotaExhausted,
                    "synthetic quota",
                ),
            )
            .await
            .expect("resolve fallback");
        if account_pin || endpoint_pin {
            assert!(
                matches!(decision, haider_core::ProviderAttemptDecision::Stop),
                "explicit account/endpoint selectors prohibit automatic fallback"
            );
            assert!(builder.routes.lock().expect("routes").is_empty());
        } else {
            let haider_core::ProviderAttemptDecision::Switch(target) = decision else {
                panic!("the unselected default pool permits a credentialed replacement");
            };
            assert_eq!(target.account.as_str(), "fallback-openai");
            assert_eq!(target.provider_name, OPENAI_PROVIDER_NAME);
            assert_eq!(
                *builder.routes.lock().expect("routes"),
                vec![RecordedAdapterRoute {
                    provider: OPENAI_PROVIDER_NAME.to_owned(),
                    descriptor_endpoint: None,
                    profile_endpoint: None,
                }]
            );
        }
    }
}

#[test]
fn catalog_evidence_scope_covers_the_complete_attempt_identity() {
    let providers = test_provider_registry();
    let descriptor = CredentialDescriptor {
        incarnation: 7,
        credential_digest: Some("synthetic-digest".into()),
        alias: CredentialAlias::new("A"),
        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "synthetic-A".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    let producer = catalog_producer_for_account(
        "profile",
        OPENAI_OAUTH_PROVIDER_NAME,
        Some(&descriptor),
        &providers,
    )
    .expect("producer");
    let key = catalog_evidence_scope(&producer);
    assert_eq!(catalog_evidence_scope(&producer.clone()), key);
    let mut rotated = descriptor.clone();
    rotated.credential_digest = Some("synthetic-rotated-digest".into());
    assert_eq!(
        catalog_evidence_scope(
            &catalog_producer_for_account(
                "profile",
                OPENAI_OAUTH_PROVIDER_NAME,
                Some(&rotated),
                &providers,
            )
            .expect("same identity")
        ),
        key,
        "token rotation keeps the inventory owner; a positive list clears the rejection"
    );
    let mut variants = Vec::new();
    let mut other = producer.clone();
    other.profile = "other-profile".into();
    variants.push(other);
    let mut other = producer.clone();
    other.provider = "other-provider".into();
    variants.push(other);
    let mut other = producer.clone();
    other.alias = Some(CredentialAlias::new("B"));
    variants.push(other);
    let mut other = producer.clone();
    other.incarnation = Some(8);
    variants.push(other);
    let mut other = producer.clone();
    other.origin = Some("http://127.0.0.1:19374/v1".into());
    variants.push(other);
    let mut other = producer.clone();
    other.auth = ProviderAuthRequirementWire::None;
    variants.push(other);
    let mut other = producer.clone();
    other.source = CatalogSource::OpenAiCompatible {
        origin: "http://127.0.0.1:19375/v1".into(),
    };
    variants.push(other);
    let mut other = producer.clone();
    other.cache_key = ProviderModelCacheKey::public("other");
    variants.push(other);
    for other in variants {
        assert_ne!(catalog_evidence_scope(&other), key, "{other:?}");
    }
}

#[tokio::test]
async fn startup_restores_catalog_rejection_only_for_the_exact_producer() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    store.close().await.expect("close schema bootstrap");
    let store = open_store(dir.path()).await;
    let mut profile = removable_provider_profile("work");
    profile.api_family = ProviderApiFamilyWire::OpenAiChatCompletions;
    profile.auth_requirement = ProviderAuthRequirementWire::None;
    profile.base_url = Some("http://127.0.0.1:19373/v1".into());
    profile.configured_models = vec!["deployment".into()];
    profile.default_model = Some("deployment".into());
    let json_store = JsonProviderRegistryStore::new(dir.path());
    json_store.save(&[profile]).expect("profile");
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(json_store);
    let providers = ProviderRegistry::new(
        provider_store,
        vec![],
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    let producer =
        catalog_producer("owner", "work", &memory_accounts(), &providers).expect("producer");
    providers
        .record_catalog_rejection(
            "work",
            &catalog_evidence_scope(&producer),
            "synthetic authentication failed".into(),
        )
        .expect("persist evidence");
    for (profile_id, expected) in [("other-owner", false), ("owner", true)] {
        let mut runtime = AccountsRuntime::initialize(
            &store,
            &AccountsDependencies {
                vault: VaultProvision::Unsupported,
                ..AccountsDependencies::default()
            },
            dir.path(),
            profile_id,
            profile_id,
            "unused",
            &std::collections::BTreeSet::new(),
            true,
            None,
        )
        .await
        .expect("startup");
        let summary = runtime
            .facade
            .management
            .read()
            .expect("view")
            .providers
            .into_iter()
            .find(|row| row.provider == "work")
            .expect("work");
        assert_eq!(
            summary.availability_reason.as_deref() == Some("synthetic authentication failed"),
            expected,
            "startup must restore only the exact producer: {summary:?}"
        );
        assert!(!summary.model_is_selectable("deployment"));
        runtime.actor.take().expect("actor").shutdown().await;
    }
    store.close().await.expect("close");
}

#[tokio::test]
async fn refresh_completion_restores_reactivated_owner_rejection_before_uncertainty() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let mut profile = removable_provider_profile("work");
    profile.api_family = ProviderApiFamilyWire::OpenAiChatCompletions;
    profile.auth_requirement = ProviderAuthRequirementWire::None;
    profile.base_url = Some("http://127.0.0.1:19373/v1".into());
    profile.configured_models = vec!["deployment".into()];
    profile.default_model = Some("deployment".into());
    let json_store = JsonProviderRegistryStore::new(dir.path());
    json_store.save(&[profile]).expect("profile");
    let provider_store: Box<dyn ProviderRegistryStoreLike> = Box::new(json_store);
    let providers = ProviderRegistry::new(
        provider_store,
        vec![],
        Arc::new(CachedProviderModelSource::default()),
    )
    .expect("registry");
    let accounts = memory_accounts();
    let producer = catalog_producer("owner", "work", &accounts, &providers).expect("producer");
    let scope = catalog_evidence_scope(&producer);
    providers
        .record_catalog_rejection("work", &scope, "synthetic authentication failed".into())
        .expect("rejected");
    for result in [
        CatalogError::Transport {
            reason: "synthetic timeout / 503".into(),
        },
        CatalogError::Unsupported {
            reason: "server returned 404 for /models".into(),
        },
    ] {
        providers.clear_discovered_models("work");
        finish_provider_models_refresh(
            ProviderModelsRefreshContext {
                profile_id: "owner",
                store: &store,
                accounts: &accounts,
                management: None,
                providers: &providers,
                completed: &ProviderModelsRefreshCompletion::Automatic,
            },
            "work".into(),
            producer.alias.as_ref(),
            false,
            producer.cache_key.clone(),
            None,
            ProviderModelsRefreshResult::Discovery(Err(result)),
        )
        .await;
        let summary = providers.summary("work", &|_| true).expect("summary");
        assert!(!summary.model_is_selectable("deployment"));
        assert_eq!(
            summary.availability_reason.as_deref(),
            Some("synthetic authentication failed")
        );
    }
    store.close().await.expect("close");
}

struct RefuseRemoteDiscovery(std::sync::atomic::AtomicUsize);

struct RecordRemoteDiscovery(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl ProviderModelDiscoverer for RecordRemoteDiscovery {
    fn destination(&self, _: &CatalogSource) -> CatalogDestination {
        CatalogDestination::Remote
    }

    async fn discover(
        &self,
        _: CatalogSource,
        _: CatalogDestination,
        token: Option<&str>,
        _: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        self.0
            .lock()
            .expect("recorded tokens")
            .push(token.expect("credential passed").to_owned());
        Ok(DiscoveredCatalog {
            models: Vec::new(),
            etag: None,
        })
    }
}

#[tokio::test]
async fn all_live_oauth_catalog_sendpoints_reach_mock_remote_endpoint() {
    for (provider, source) in [
        (
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            CatalogSource::AnthropicSubscription,
        ),
        (
            OPENAI_OAUTH_PROVIDER_NAME,
            CatalogSource::OpenAiSubscription,
        ),
        (KIMI_OAUTH_PROVIDER_NAME, CatalogSource::KimiOAuth),
        (GROK_OAUTH_PROVIDER_NAME, CatalogSource::GrokOAuth),
    ] {
        let (broker, descriptor, token) = crate::oauth::live_issued_broker_for_sendpoint(provider);
        let discoverer = RecordRemoteDiscovery(std::sync::Mutex::new(Vec::new()));
        let (result, source_mismatch) =
            discover_models_with_account(&broker, &descriptor, &discoverer, source, None, None)
                .await;
        assert!(!source_mismatch);
        assert!(matches!(
            result,
            ProviderModelsRefreshResult::Discovery(Ok(_))
        ));
        assert_eq!(*discoverer.0.lock().expect("recorded tokens"), vec![token]);
        assert!(broker.shutdown().await);
    }
}

#[async_trait::async_trait]
impl ProviderModelDiscoverer for RefuseRemoteDiscovery {
    fn destination(&self, _: &CatalogSource) -> CatalogDestination {
        CatalogDestination::Remote
    }

    async fn discover(
        &self,
        _: CatalogSource,
        _: CatalogDestination,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(CatalogError::Unauthorized)
    }
}

#[tokio::test]
async fn remote_catalog_sendpoint_refuses_non_live_issued_bundle_before_discovery() {
    let (broker, descriptor) =
        crate::oauth::non_live_issued_broker_for_sendpoint(ANTHROPIC_OAUTH_PROVIDER_NAME).await;
    let discoverer = RefuseRemoteDiscovery(std::sync::atomic::AtomicUsize::new(0));
    let (result, source_mismatch) = discover_models_with_account(
        &broker,
        &descriptor,
        &discoverer,
        CatalogSource::AnthropicSubscription,
        None,
        None,
    )
    .await;
    assert!(
        !source_mismatch
            && matches!(result, ProviderModelsRefreshResult::Credential(error) if error.code == ErrorCode::Unauthorized)
    );
    assert_eq!(discoverer.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn production_catalog_uses_the_destination_chosen_before_discovery() {
    const CHILD: &str = "HAIDER_CATALOG_DESTINATION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let destination =
            url::Url::parse(&std::env::var("HAIDER_CATALOG_SELECTED_URL").expect("selected URL"))
                .expect("URL");
        let _ = ProductionProviderModelDiscoverer
            .discover(
                CatalogSource::AnthropicSubscription,
                CatalogDestination::Loopback(destination),
                Some("fake-at-catalog-test"),
                None,
            )
            .await;
        return;
    }
    async fn serve_once(listener: TcpListener) -> usize {
        let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(Duration::from_secs(4), listener.accept()).await
        else {
            return 0;
        };
        let mut request = [0_u8; 2048];
        let _ = stream.read(&mut request).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await;
        1
    }
    let first = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("first catalog");
    let second = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("selected catalog");
    let first_origin = format!("http://{}", first.local_addr().expect("first address"));
    let selected_url = format!(
        "http://{}/v1/models",
        second.local_addr().expect("second address")
    );
    let first_task = tokio::spawn(serve_once(first));
    let second_task = tokio::spawn(serve_once(second));
    let output = tokio::process::Command::new(std::env::current_exe().expect("test executable"))
        .arg("production_catalog_uses_the_destination_chosen_before_discovery")
        .arg("--nocapture")
        .env(CHILD, "1")
        .env("HAIDER_TEST_FAKE_OAUTH_ORIGIN", first_origin)
        .env("HAIDER_CATALOG_SELECTED_URL", selected_url)
        .output()
        .await
        .expect("catalog child");
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        first_task.await.expect("first task"),
        0,
        "re-deciding the destination sent a bearer to the wrong origin"
    );
    assert_eq!(
        second_task.await.expect("second task"),
        1,
        "selected destination received the catalog request"
    );
}

#[tokio::test]
async fn turn_factory_refuses_non_live_issued_bundle() {
    let (broker, descriptor) =
        crate::oauth::non_live_issued_broker_for_sendpoint(OPENAI_OAUTH_PROVIDER_NAME).await;
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let factory = AccountsProviderFactory::with_broker(
        snapshot,
        VaultProvision::Unsupported,
        Arc::new(ProductionAccountBuilder::default()),
        broker,
    );
    let error = factory
        .resolve_secret(&descriptor)
        .await
        .expect_err("turn credential refused");
    assert_eq!(error.code, ErrorCode::Unauthorized);
}

#[test]
fn custom_catalog_refuses_an_oauth_bundle_before_vault_or_discovery() {
    let vault = VaultTouchCounter::new();
    let alias = CredentialAlias::new("custom-catalog-crosswire");
    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        "customprov".into(),
        "http://127.0.0.1:45678".into(),
        "synthetic-audience".into(),
        None,
        "Bearer".into(),
        Zeroizing::new(b"fake-custom-catalog-access".to_vec()),
        None,
        u64::MAX - 1,
        None,
        Vec::new(),
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "synthetic-subject".into(),
            display_identity: "Synthetic".into(),
        },
        1,
    )
    .expect("synthetic bundle");
    vault
        .put(&alias, &bundle.encode().expect("encode"))
        .expect("seed bundle");
    let mut descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,

        alias: alias.clone(),
        provider: "customprov".into(),
        base_url: Some("http://127.0.0.1:9".into()),
        auth_method: AuthMethod::OAuth,
        identity: "Synthetic".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    };
    assert!(matches!(
        custom_catalog_api_key(&vault, &descriptor)
            .expect_err("OAuth bundle cannot supply a custom catalog API key"),
        CustomCatalogKeyError::WrongAuthMethod
    ));
    assert_eq!(vault.resolves(), 0, "no secret reached the discoverer");

    descriptor.auth_method = AuthMethod::ApiKey;
    vault.put(&alias, b"synthetic-api-key").expect("seed key");
    assert_eq!(
        custom_catalog_api_key(&vault, &descriptor)
            .expect("API key still resolves")
            .expose_secret(),
        b"synthetic-api-key"
    );
}

#[tokio::test]
async fn auth_retry_refuses_non_live_issued_bundle() {
    let (broker, descriptor) =
        crate::oauth::non_live_issued_broker_for_sendpoint(OPENAI_OAUTH_PROVIDER_NAME).await;
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let factory = AccountsProviderFactory::with_broker(
        snapshot,
        VaultProvision::Unsupported,
        Arc::new(ProductionAccountBuilder::default()),
        broker,
    );
    let metadata = haider_protocol::session::SessionMetadataV1 {
        resolved_model: None,
        model_catalog_key: None,

        selection_epoch: None,
        route_reset_epoch: None,
        budget_clamp_notice_epoch: None,
        resolved_route_alias: None,
        resolved_route_seen: false,
        launch_origin: None,
        workspace_allocation: None,
        provider_base_url: None,
        provider_rebind_id: None,
        cwd: "/tmp/non-live-issuer".into(),
        provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
        account_alias: Some(descriptor.alias.as_str().into()),
        model: "gpt-5.6-sol".into(),
        max_tokens: 64,
        max_tokens_source: None,
        permission_overrides: None,
        interaction_mode: Default::default(),
        system_prompt_version: None,
        title: None,
        effort: None,
        fast: false,
        cache_policy: Default::default(),
        context_economy: Default::default(),
        created_at_ms: 1,
        agent_type: None,
    };
    let resolver = AccountsAttemptResolver::new(
        factory,
        metadata,
        ProviderTuning::default(),
        Some([0; 32]),
        false,
    );
    let decision = resolver
        .resolve(
            &descriptor.alias,
            &ProviderError::new(ProviderErrorKind::Authentication, "synthetic 401"),
        )
        .await
        .expect("typed refusal yields stop");
    assert!(matches!(
        decision,
        haider_core::ProviderAttemptDecision::Stop
    ));
}

#[test]
fn startup_refresh_and_login_legacy_probes_share_the_hardened_source() {
    let source = include_str!("accounts.rs");
    let implementation = source
        .split("impl LegacyAnthropicProfileSource for ProductionLegacyAnthropicProfile")
        .nth(1)
        .expect("production profile source");
    assert!(
        implementation
            .split("/// When a legacy identity upgrade runs.")
            .next()
            .expect("impl body")
            .contains(
                "crate::oauth::legacy_anthropic_profile_identity(access_token, issuer).await"
            )
    );
    for (path, needle) in [
        (
            "startup",
            "&ProductionLegacyAnthropicProfile,\n        IdentityUpgradeScope::Startup",
        ),
        (
            "account refresh",
            "&ProductionLegacyAnthropicProfile,\n                    &snapshot",
        ),
        (
            "login legacy match",
            "&ProductionLegacyAnthropicProfile,\n            &requested_alias",
        ),
    ] {
        assert!(
            source
                .split_whitespace()
                .collect::<String>()
                .contains(&needle.split_whitespace().collect::<String>()),
            "{path} bypassed the hardened legacy profile source"
        );
    }
}

fn stable_test_identity(email: &str, account_id: Option<&str>) -> AccountIdentity {
    AccountIdentity {
        subject_hash: None,
        email: Some(email.to_owned()),
        display_name: Some("Account Owner".to_owned()),
        account_id: account_id.map(str::to_owned),
        plan: Some("pro".to_owned()),
        issuer: Some("https://issuer.example.test".to_owned()),
        captured_at: 1,
        verified: true,
    }
}

#[tokio::test]
async fn oauth_relogin_reuses_stable_identity_alias_and_makes_it_active() {
    let mut accounts = memory_accounts();
    let old_alias = CredentialAlias::new("old-default");
    let canonical_alias = CredentialAlias::new("codex-existing");
    for (alias, active, identity) in [
        (
            old_alias.clone(),
            true,
            stable_test_identity("other@example.test", Some("other-account")),
        ),
        (
            canonical_alias.clone(),
            false,
            stable_test_identity("support@splutter.ai", Some("acct-973")),
        ),
    ] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias,
                provider: "fake-oauth".to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: identity.summary(),
                status: CredentialStatus::Ok,
                active,
                label: None,
                account_identity: Some(identity),
                created_at_ms: None,
            })
            .expect("seed OAuth account");
    }
    let bundle = oauth_bundle().with_account_identity(stable_test_identity(
        "SUPPORT@splutter.ai",
        Some("acct-973"),
    ));
    let requested_alias = CredentialAlias::new("fake-oauth-3");
    let selected = oauth_alias_for_identity(&accounts, "fake-oauth", &requested_alias, &bundle);
    assert_eq!(selected, canonical_alias);

    let vault: Arc<dyn Vault> = Arc::new(MemoryVault::new());
    persist_oauth_bundle(
        &mut accounts,
        vault,
        "fake-oauth",
        &selected,
        &bundle,
        None,
        OAuthBundleIntake::Interactive,
    )
    .await
    .expect("interactive OAuth commit");

    assert_eq!(accounts.list().len(), 2, "re-login must not add a row");
    assert_eq!(
        accounts
            .active_for_provider("fake-oauth")
            .map(|descriptor| &descriptor.alias),
        Some(&canonical_alias)
    );
}

#[test]
fn oauth_provider_without_stable_identity_keeps_requested_alias() {
    let accounts = memory_accounts();
    let requested_alias = CredentialAlias::new("kimi-oauth-2");
    assert_eq!(
        oauth_alias_for_identity(&accounts, "fake-oauth", &requested_alias, &oauth_bundle()),
        requested_alias
    );

    let current = stable_test_identity("owner@example.test", Some("account-a"));
    let different_account = stable_test_identity("OWNER@example.test", Some("account-b"));
    assert!(
        !current.same_stable_principal(&different_account),
        "different provider account IDs are authoritative over a reused email"
    );
    let legacy = stable_test_identity("OWNER@example.test", None);
    assert!(
        current.same_stable_principal(&legacy),
        "email bridges a legacy row that predates stable account-ID capture"
    );
}

#[test]
fn email_only_bridge_does_not_merge_distinct_workspace_accounts() {
    let mut accounts = memory_accounts();
    for (alias, id, active) in [
        ("legacy-email", None, true),
        ("known-workspace", Some("user=a;workspace=one"), false),
    ] {
        let identity = stable_test_identity("owner@example.test", id);
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: CredentialAlias::new(alias),
                provider: "fake-oauth".to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: identity.summary(),
                status: CredentialStatus::Ok,
                active,
                label: None,
                account_identity: Some(identity),
                created_at_ms: None,
            })
            .expect("seed account");
    }
    let incoming = oauth_bundle().with_account_identity(stable_test_identity(
        "owner@example.test",
        Some("user=a;workspace=two"),
    ));
    let requested = CredentialAlias::new("new-workspace");
    assert_eq!(
        oauth_alias_for_identity(&accounts, "fake-oauth", &requested, &incoming),
        requested
    );
}

#[test]
fn openai_same_workspace_relogin_matches_user_only() {
    let mut accounts = memory_accounts();
    let existing = CredentialAlias::new("openai-user-a");
    let a = haider_provider::openai_user_account_coordinate("user-a", Some("team"));
    let b = haider_provider::openai_user_account_coordinate("user-b", Some("team"));
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,

            alias: existing.clone(),
            provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: "user-a@example.test".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: Some(stable_test_identity("user-a@example.test", Some(&a))),
            created_at_ms: None,
        })
        .expect("seed first workspace member");
    let requested = CredentialAlias::new("openai-new-login");
    let same =
        oauth_bundle().with_account_identity(stable_test_identity("user-a@example.test", Some(&a)));
    assert_eq!(
        oauth_alias_for_identity(&accounts, OPENAI_OAUTH_PROVIDER_NAME, &requested, &same),
        existing
    );
    let other =
        oauth_bundle().with_account_identity(stable_test_identity("user-b@example.test", Some(&b)));
    assert_eq!(
        oauth_alias_for_identity(&accounts, OPENAI_OAUTH_PROVIDER_NAME, &requested, &other),
        requested
    );
}

#[tokio::test]
async fn openai_team_members_keep_separate_vault_rows_and_relogin_selects_existing_user() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    for (user, requested, expected) in [
        ("user-a", "openai-member-a", "openai-member-a"),
        ("user-b", "openai-member-b", "openai-member-b"),
        ("user-b", "openai-member-b-again", "openai-member-b"),
    ] {
        let coordinate = haider_provider::openai_user_account_coordinate(user, Some("shared-team"));
        let email = format!("{user}@example.test");
        let bundle = openai_import_test_bundle(b"synthetic-access", b"synthetic-refresh", 1)
            .with_account_identity(stable_test_identity(&email, Some(&coordinate)));
        commands
            .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                command_id: format!("login-{requested}"),
                provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
                display_alias: requested.to_owned(),
                claim: Some(OAuthReadyClaim::for_account_test(
                    OPENAI_OAUTH_PROVIDER_NAME,
                    requested,
                    bundle,
                )),
                route: LoginRoute {
                    request_id: RequestId::new(format!("request-{requested}")),
                    sink: Arc::clone(&sink),
                },
            })))
            .await
            .expect("send synthetic login");
        let response = tokio::time::timeout(Duration::from_secs(2), frames.recv())
            .await
            .expect("login deadline")
            .expect("login response");
        assert!(
            matches!(response, WireFrame::Response { body: ResponseBody::AccountAdd { descriptor }, .. } if descriptor.alias.as_str() == expected && descriptor.active)
        );
    }
    {
        let rows = snapshot.lock().expect("account snapshot");
        assert_eq!(rows.len(), 2, "same-user re-login must update in place");
        assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
        assert!(
            rows.iter()
                .any(|row| row.alias.as_str() == "openai-member-b" && row.active)
        );
    }
    assert!(
        vault
            .resolve(&CredentialAlias::new("openai-member-a"))
            .is_ok()
    );
    assert!(
        vault
            .resolve(&CredentialAlias::new("openai-member-b"))
            .is_ok()
    );
    actor.shutdown().await;
    store.close().await.expect("close store");
}

#[test]
fn upgraded_legacy_anthropic_row_is_reused_without_deleting_duplicates() {
    let mut accounts = memory_accounts();
    let old = CredentialAlias::new("anthropic-oauth-2");
    let duplicate = CredentialAlias::new("anthropic-oauth-3");
    let stable = "account=person-uuid;organization=team-uuid";
    for (alias, id, active) in [
        (old.clone(), "anthropic:old-hash", true),
        (duplicate.clone(), stable, false),
    ] {
        let identity = stable_test_identity("owner@example.test", Some(id));
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias,
                provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: identity.summary(),
                status: CredentialStatus::Ok,
                active,
                label: None,
                account_identity: Some(identity),
                created_at_ms: None,
            })
            .expect("seed legacy row");
    }
    accounts
        .set_identity(
            &old,
            Some(stable_test_identity("owner@example.test", Some(stable))),
        )
        .expect("profile upgrade");
    let incoming = oauth_bundle()
        .with_account_identity(stable_test_identity("owner@example.test", Some(stable)));
    let requested = CredentialAlias::new("anthropic-oauth-4");
    assert_eq!(
        oauth_alias_for_identity(
            &accounts,
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            &requested,
            &incoming
        ),
        old
    );
    assert_eq!(
        accounts.list().len(),
        2,
        "both existing credentials remain for explicit removal"
    );
}

#[tokio::test]
async fn legacy_anthropic_profiles_upgrade_each_own_vault_bundle() {
    struct FakeProfile;
    #[async_trait::async_trait]
    impl LegacyAnthropicProfileSource for FakeProfile {
        async fn identity(&self, access_token: &[u8], _issuer: &str) -> Option<AccountIdentity> {
            access_token.starts_with(b"synthetic-legacy-").then(|| {
                stable_test_identity(
                    "owner@example.test",
                    Some("account=owner;organization=team"),
                )
            })
        }
    }
    let mut accounts = memory_accounts();
    let vault = MemoryVault::new();
    for (alias, token, active) in [
        ("anthropic-oauth-2", b"synthetic-legacy-a".as_slice(), true),
        ("anthropic-oauth-3", b"synthetic-legacy-b".as_slice(), false),
        ("anthropic-oauth-4", b"synthetic-legacy-c".as_slice(), false),
        ("anthropic-oauth-5", b"synthetic-legacy-d".as_slice(), false),
        ("anthropic-oauth-6", b"synthetic-legacy-e".as_slice(), false),
    ] {
        let alias = CredentialAlias::new(alias);
        let identity = stable_test_identity("owner@example.test", Some("anthropic:old-hash"));
        // `-6` models a row whose refresh is in flight (durably Expired).
        let status = if alias.as_str() == "anthropic-oauth-6" {
            CredentialStatus::Expired
        } else {
            CredentialStatus::Ok
        };
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: alias.clone(),
                provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: identity.summary(),
                status,
                active,
                label: None,
                account_identity: Some(identity),
                created_at_ms: None,
            })
            .expect("seed legacy account");
        let bundle = haider_accounts::OAuthTokenBundleV1::new(
            ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
            "https://claude.ai".to_owned(),
            "test-audience".to_owned(),
            None,
            "Bearer".to_owned(),
            Zeroizing::new(token.to_vec()),
            None,
            u64::MAX,
            None,
            vec!["user:inference".to_owned()],
            haider_accounts::OAuthIdentityV1 {
                subject_hash: "legacy-subject".to_owned(),
                display_identity: "Claude".to_owned(),
            },
            1,
        )
        .expect("synthetic bundle");
        vault
            .put(&alias, &bundle.encode().expect("encode bundle"))
            .expect("seed secret");
    }
    let fences = RefreshFenceRegistry::default();
    let in_flight = CredentialAlias::new("anthropic-oauth-6");
    assert!(
        upgrade_legacy_anthropic_identities(
            &mut accounts,
            &vault,
            &fences,
            &FakeProfile,
            IdentityUpgradeScope::Live,
        )
        .await
    );
    // A live upgrade must not bump the generation under an in-flight refresh:
    // that refresh's rotated token would be rejected as stale and lost.
    let untouched = haider_accounts::OAuthTokenBundleV1::decode(
        vault
            .resolve(&in_flight)
            .expect("in-flight bundle")
            .expose_secret(),
    )
    .expect("decode in-flight bundle");
    assert_eq!(untouched.generation, 1);
    assert_eq!(fences.current(&in_flight), 0);
    assert_eq!(
        accounts
            .get(&in_flight)
            .and_then(|row| row.account_identity.as_ref())
            .and_then(|identity| identity.account_id.as_deref()),
        Some("anthropic:old-hash")
    );
    // At actor startup no refresh can be in flight, so the row upgrades.
    assert!(
        upgrade_legacy_anthropic_identities(
            &mut accounts,
            &vault,
            &fences,
            &FakeProfile,
            IdentityUpgradeScope::Startup,
        )
        .await
    );
    assert_eq!(
        accounts.list().len(),
        5,
        "migration never deletes credentials"
    );
    for row in accounts.list() {
        assert_eq!(
            row.account_identity
                .as_ref()
                .and_then(|identity| identity.account_id.as_deref()),
            Some("account=owner;organization=team")
        );
        let stored = vault.resolve(&row.alias).expect("upgraded vault bundle");
        let stored = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
            .expect("decode bundle");
        assert_eq!(stored.generation, 2);
        assert_eq!(fences.current(&row.alias), 1);
        assert_eq!(
            stored
                .account_identity
                .as_ref()
                .and_then(|identity| identity.email.as_deref()),
            Some("owner@example.test")
        );
    }
    let incoming = oauth_bundle().with_account_identity(stable_test_identity(
        "owner@example.test",
        Some("account=owner;organization=team"),
    ));
    assert_eq!(
        oauth_alias_for_identity(
            &accounts,
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            &CredentialAlias::new("anthropic-oauth-7"),
            &incoming
        ),
        CredentialAlias::new("anthropic-oauth-2"),
        "a fresh login reuses the first upgraded row instead of adding another"
    );
}

/// MUTATION CHECK: probe legacy rows sequentially without the per-probe
/// budget. Expected runtime failure: the hanging profile endpoint never
/// returns, so the pass (and actor startup) stalls past the deadline.
#[tokio::test(start_paused = true)]
async fn legacy_profile_probes_run_concurrently_within_one_budget() {
    struct HangingProfile;
    #[async_trait::async_trait]
    impl LegacyAnthropicProfileSource for HangingProfile {
        async fn identity(&self, access_token: &[u8], _issuer: &str) -> Option<AccountIdentity> {
            if access_token == b"synthetic-legacy-hang" {
                std::future::pending::<()>().await;
            }
            Some(stable_test_identity(
                "owner@example.test",
                Some("account=owner;organization=team"),
            ))
        }
    }
    let mut accounts = memory_accounts();
    let vault = MemoryVault::new();
    for (alias, token) in [
        ("anthropic-hang", b"synthetic-legacy-hang".as_slice()),
        ("anthropic-ok", b"synthetic-legacy-ok".as_slice()),
    ] {
        let alias = CredentialAlias::new(alias);
        let identity = stable_test_identity("owner@example.test", Some("anthropic:old-hash"));
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: alias.clone(),
                provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: identity.summary(),
                status: CredentialStatus::Ok,
                active: false,
                label: None,
                account_identity: Some(identity),
                created_at_ms: None,
            })
            .expect("seed legacy account");
        let bundle = haider_accounts::OAuthTokenBundleV1::new(
            ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
            "https://claude.ai".to_owned(),
            "test-audience".to_owned(),
            None,
            "Bearer".to_owned(),
            Zeroizing::new(token.to_vec()),
            None,
            u64::MAX,
            None,
            vec!["user:inference".to_owned()],
            haider_accounts::OAuthIdentityV1 {
                subject_hash: "legacy-subject".to_owned(),
                display_identity: "Claude".to_owned(),
            },
            1,
        )
        .expect("synthetic bundle");
        vault
            .put(&alias, &bundle.encode().expect("encode bundle"))
            .expect("seed secret");
    }
    let fences = RefreshFenceRegistry::default();
    let started = tokio::time::Instant::now();
    let changed = tokio::time::timeout(
        LEGACY_PROFILE_PROBE_BUDGET * 2,
        upgrade_legacy_anthropic_identities(
            &mut accounts,
            &vault,
            &fences,
            &HangingProfile,
            IdentityUpgradeScope::Startup,
        ),
    )
    .await
    .expect("a pass is bounded by one probe budget");
    assert!(changed);
    assert!(started.elapsed() <= LEGACY_PROFILE_PROBE_BUDGET + Duration::from_millis(100));
    let id = |alias: &str| {
        accounts
            .get(&CredentialAlias::new(alias))
            .and_then(|row| row.account_identity.as_ref())
            .and_then(|identity| identity.account_id.clone())
    };
    assert_eq!(
        id("anthropic-ok").as_deref(),
        Some("account=owner;organization=team")
    );
    assert_eq!(
        id("anthropic-hang").as_deref(),
        Some("anthropic:old-hash"),
        "an unanswered probe leaves the row for a later pass"
    );
}

#[test]
fn legacy_openai_workspace_row_upgrades_from_its_own_id_token() {
    let id_token = |sub: &str| {
        let claims = format!(
            r#"{{"sub":"{sub}","email":"{sub}@example.test","https://api.openai.com/auth":{{"chatgpt_account_id":"shared-team"}}}}"#
        );
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        Zeroizing::new(format!("e30.{payload}.signature").into_bytes())
    };
    let mut accounts = memory_accounts();
    let vault = MemoryVault::new();
    for (alias, sub, status) in [
        ("openai-legacy-a", "user-a", CredentialStatus::Ok),
        ("openai-legacy-b", "user-b", CredentialStatus::Expired),
    ] {
        let alias = CredentialAlias::new(alias);
        // Pre-repair rows stored the shared workspace id alone.
        let legacy = stable_test_identity(&format!("{sub}@example.test"), Some("shared-team"));
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: alias.clone(),
                provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: legacy.summary(),
                status,
                active: false,
                label: None,
                account_identity: Some(legacy),
                created_at_ms: None,
            })
            .expect("seed legacy OpenAI row");
        let bundle = openai_import_test_bundle(b"synthetic-access", b"synthetic-refresh", 1)
            .with_id_token(id_token(sub));
        vault
            .put(&alias, &bundle.encode().expect("encode bundle"))
            .expect("seed secret");
    }
    let fences = RefreshFenceRegistry::default();
    let coordinate = |accounts: &AccountStore<Box<dyn StoreLike>>, alias: &str| {
        accounts
            .get(&CredentialAlias::new(alias))
            .and_then(|row| row.account_identity.as_ref())
            .and_then(|identity| identity.account_id.clone())
    };
    // A row linked to an enrolled source is explicitly skipped: its source
    // owns the token and reconciliation rewrites the row from it.
    let linked = HashSet::from(["openai-legacy-a".to_owned()]);
    assert!(!upgrade_legacy_openai_identities(
        &mut accounts,
        &vault,
        &fences,
        &linked,
        IdentityUpgradeScope::Live,
    ));
    assert_eq!(
        coordinate(&accounts, "openai-legacy-a").as_deref(),
        Some("shared-team")
    );
    assert_eq!(fences.current(&CredentialAlias::new("openai-legacy-a")), 0);
    assert!(upgrade_legacy_openai_identities(
        &mut accounts,
        &vault,
        &fences,
        &HashSet::new(),
        IdentityUpgradeScope::Live,
    ));
    let user_a = haider_provider::openai_user_account_coordinate("user-a", Some("shared-team"));
    assert_eq!(
        coordinate(&accounts, "openai-legacy-a"),
        Some(user_a.clone())
    );
    assert_eq!(
        coordinate(&accounts, "openai-legacy-b").as_deref(),
        Some("shared-team"),
        "a live upgrade skips a row whose refresh may be in flight"
    );
    assert_eq!(fences.current(&CredentialAlias::new("openai-legacy-b")), 0);
    assert!(upgrade_legacy_openai_identities(
        &mut accounts,
        &vault,
        &fences,
        &HashSet::new(),
        IdentityUpgradeScope::Startup,
    ));
    let user_b = haider_provider::openai_user_account_coordinate("user-b", Some("shared-team"));
    assert_eq!(
        coordinate(&accounts, "openai-legacy-b"),
        Some(user_b.clone())
    );
    // The two members of one workspace stay distinct, and each login
    // selects its own upgraded row.
    for (sub, coordinate, expected) in [
        ("user-a", user_a, "openai-legacy-a"),
        ("user-b", user_b, "openai-legacy-b"),
    ] {
        let incoming =
            openai_import_test_bundle(b"fresh", b"fresh-refresh", 1).with_account_identity(
                stable_test_identity(&format!("{sub}@example.test"), Some(&coordinate)),
            );
        assert_eq!(
            oauth_alias_for_identity(
                &accounts,
                OPENAI_OAUTH_PROVIDER_NAME,
                &CredentialAlias::new("openai-oauth-new"),
                &incoming,
            ),
            CredentialAlias::new(expected)
        );
    }
}

#[tokio::test]
async fn explicit_anthropic_identity_refresh_persists_upgrade_across_repeats() {
    struct FakeProfile;
    #[async_trait::async_trait]
    impl LegacyAnthropicProfileSource for FakeProfile {
        async fn identity(&self, access_token: &[u8], _issuer: &str) -> Option<AccountIdentity> {
            (access_token == b"synthetic-refresh-access").then(|| {
                stable_test_identity(
                    "owner@example.test",
                    Some("account=owner;organization=team"),
                )
            })
        }
    }
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("anthropic-legacy-refresh");
    let legacy = stable_test_identity("owner@example.test", Some("anthropic:old-hash"));
    accounts
        .add(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,

            alias: alias.clone(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
            base_url: None,
            auth_method: AuthMethod::OAuth,
            identity: legacy.summary(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: Some(legacy),
            created_at_ms: None,
        })
        .expect("seed legacy row");
    let bundle = haider_accounts::OAuthTokenBundleV1::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        "https://claude.ai".to_owned(),
        "test-audience".to_owned(),
        None,
        "Bearer".to_owned(),
        Zeroizing::new(b"synthetic-refresh-access".to_vec()),
        None,
        u64::MAX,
        None,
        vec!["user:inference".to_owned()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "legacy-subject".to_owned(),
            display_identity: "Claude".to_owned(),
        },
        1,
    )
    .expect("synthetic bundle");
    let vault = MemoryVault::new();
    vault
        .put(&alias, &bundle.encode().expect("encode bundle"))
        .expect("seed secret");
    let fences = RefreshFenceRegistry::default();
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let management = ManagementSnapshot::new(0, accounts.list().to_vec(), Vec::new());
    let mut providers = test_provider_registry();
    let mut pending = AutomaticCatalogDiscoveryQueue::new(true);
    let source_registry = empty_source_registry();
    for revision in 1..=2 {
        let (sink, mut frames) = channel_sink();
        handle_refresh_identity(
            &store,
            &mut accounts,
            &vault,
            &fences,
            &FakeProfile,
            &snapshot,
            Some(&management),
            RefreshIdentityCatalogContext {
                providers: &mut providers,
                pending: &mut pending,
                source_registry: &source_registry,
            },
            RefreshIdentityJob {
                alias: alias.as_str().to_owned(),
                route: LoginRoute {
                    request_id: RequestId::new(format!("refresh-anthropic-{revision}")),
                    sink,
                },
            },
        )
        .await;
        let WireFrame::Response {
            body: ResponseBody::AccountRefresh { descriptor, .. },
            ..
        } = frames.try_recv().expect("refresh response")
        else {
            panic!("expected account refresh response");
        };
        assert_eq!(
            descriptor
                .account_identity
                .as_ref()
                .and_then(|identity| identity.account_id.as_deref()),
            Some("account=owner;organization=team")
        );
    }
    let stored = vault.resolve(&alias).expect("upgraded bundle");
    let stored =
        haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()).expect("decode bundle");
    assert_eq!(stored.generation, 2, "repeat must not re-upgrade");
    assert_eq!(fences.current(&alias), 1);
    assert_eq!(
        stored
            .account_identity
            .as_ref()
            .and_then(|identity| identity.account_id.as_deref()),
        Some("account=owner;organization=team")
    );
    store.close().await.expect("close store");
}

#[tokio::test]
async fn abandoned_oauth_stage_sweep_preserves_recent_stage_and_other_secrets() {
    let vault = Arc::new(MemoryVault::new());
    let accounts = memory_accounts();
    let old = oauth_staging_alias("old-stage");
    let recent = oauth_staging_alias("recent-stage");
    let ordinary = CredentialAlias::new("ordinary-account");
    let ordinary_stage_named = oauth_staging_alias("ordinary-stage-named");
    let undated = oauth_staging_alias("old-format-stage");
    put_oauth_staging(vault.clone(), &old, &oauth_bundle())
        .await
        .expect("stage old");
    put_oauth_staging(vault.clone(), &recent, &oauth_bundle())
        .await
        .expect("stage recent");
    vault
        .put(&ordinary, b"synthetic-other-secret")
        .expect("put ordinary");
    vault
        .put(&ordinary_stage_named, b"synthetic-not-an-oauth-bundle")
        .expect("put unrelated stage-named value");
    vault
        .put(
            &undated,
            &oauth_bundle().encode().expect("old format stage"),
        )
        .expect("put undated stage");
    let stored = vault.resolve(&old).expect("old stage");
    let mut aged = Zeroizing::new(stored.expose_secret().to_vec());
    let timestamp = OAUTH_STAGE_MARKER.len();
    aged[timestamp..timestamp + 8].copy_from_slice(&0_u64.to_le_bytes());
    vault.put(&old, &aged).expect("age stage");
    sweep_abandoned_oauth_stages(vault.as_ref(), &accounts);
    assert!(vault.resolve(&old).is_err());
    assert!(vault.resolve(&undated).is_err());
    let recent_secret = vault.resolve(&recent).expect("fresh stage retained");
    assert!(
        haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(
            recent_secret.expose_secret()
        ))
        .is_ok()
    );
    assert!(vault.resolve(&ordinary).is_ok());
    assert!(vault.resolve(&ordinary_stage_named).is_ok());
}

/// A same-principal interactive add replaces an existing alias while an old
/// broker refresh still holds generation 1 and fence epoch 0.
#[tokio::test]
async fn oauth_relogin_advances_generation_and_fences_late_refresh() {
    let alias = CredentialAlias::new("existing-oauth");
    let identity = stable_test_identity("same@example.test", Some("user=same;workspace=team"));
    let old = oauth_bundle().with_account_identity(identity.clone());
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,

        alias: alias.clone(),
        provider: "fake-oauth".into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: old.identity.display_identity.clone(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: Some(identity.clone()),
        created_at_ms: None,
    };
    let mut accounts = memory_accounts();
    accounts.add(descriptor.clone()).expect("seed descriptor");
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(&alias, &old.encode().expect("old bundle"))
        .expect("seed vault");
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let fences = RefreshFenceRegistry::default();
    let mut actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault.clone() as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot,
        management: None,
        device_discovery: DeviceDiscoverySnapshot::new(false),
        profile_id: "relogin-race".into(),
        default_model: "unused".into(),
        providers: test_provider_registry(),
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: fences.clone(),
        source_registry: empty_source_registry(),
        source_snapshot: empty_source_snapshot(),
    });
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    let mut fresh = oauth_bundle().with_account_identity(identity);
    fresh.generation = 1;
    commands
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: "same-principal-relogin".into(),
            provider: "fake-oauth".into(),
            display_alias: "new-requested-alias".into(),
            claim: Some(OAuthReadyClaim::for_account_test(
                "fake-oauth",
                "new-requested-alias",
                fresh,
            )),
            route: LoginRoute {
                request_id: RequestId::new("relogin-race-request"),
                sink,
            },
        })))
        .await
        .expect("send re-login");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), frames.recv()).await.expect("response deadline").expect("response"),
        WireFrame::Response { body: ResponseBody::AccountAdd { descriptor }, .. } if descriptor.alias == alias
    ));
    let committed = haider_accounts::OAuthTokenBundleV1::decode(
        vault.resolve(&alias).expect("fresh secret").expose_secret(),
    )
    .expect("fresh bundle");
    assert_eq!(committed.generation, 2);
    assert_eq!(fences.current(&alias), 1);
    let mut late = oauth_bundle();
    late.generation = 2;
    let (completed, result) = tokio::sync::oneshot::channel();
    commands
        .send(AccountCommand::ApplyOAuthRefresh {
            descriptor,
            expected: OAuthRefreshFence {
                fence_epoch: 0,
                generation: 1,
                issuer: old.issuer.clone(),
                audience: old.audience.clone(),
                resource: old.resource.clone(),
                subject_hash: old.identity.subject_hash.clone(),
            },
            encoded_bundle: late.encode().expect("late bundle"),
            completed,
        })
        .await
        .expect("send stale refresh");
    assert!(matches!(
        result.await.expect("refresh response"),
        Err(RefreshApplyError::Stale)
    ));
    actor.shutdown().await;
    store.close().await.expect("close store");
}

pub(super) fn refresh_oauth_bundle_with_access(
    access_token: &[u8],
) -> haider_accounts::OAuthTokenBundleV1 {
    haider_accounts::OAuthTokenBundleV1::new(
        OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
        "http://127.0.0.1:32111".to_owned(),
        "model-refresh-audience".to_owned(),
        Some("model-refresh-resource".to_owned()),
        "Bearer".to_owned(),
        Zeroizing::new(access_token.to_vec()),
        Some(Zeroizing::new(
            b"MODEL_REFRESH_UNUSED_REFRESH_SENTINEL_442a".to_vec(),
        )),
        u64::MAX - 1,
        Some(u64::MAX),
        vec!["inference".to_owned()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: "model-refresh-subject".to_owned(),
            display_identity: "model refresh fixture".to_owned(),
        },
        1,
    )
    .expect("model refresh bundle")
}

#[test]
fn model_refresh_skips_dead_default_and_honours_explicit_alias() {
    let mut accounts = memory_accounts();
    for (alias, status, active) in [
        ("dead-default", CredentialStatus::Expired, true),
        ("live-fallback", CredentialStatus::Ok, false),
        ("live-explicit", CredentialStatus::Ok, false),
    ] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: CredentialAlias::new(alias),
                provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: format!("{alias}@example.invalid"),
                status,
                active,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("seed account");
    }

    let aliases = |account_alias: Option<&CredentialAlias>| {
        model_refresh_candidates(
            &accounts,
            OPENAI_OAUTH_PROVIDER_NAME,
            AuthMethod::OAuth,
            account_alias,
        )
        .expect("refresh candidates")
        .into_iter()
        .map(|descriptor| descriptor.alias.as_str().to_owned())
        .collect::<Vec<_>>()
    };
    // The dead default is skipped entirely while healthy accounts exist.
    assert_eq!(aliases(None), ["live-fallback", "live-explicit"]);
    let explicit = CredentialAlias::new("live-explicit");
    assert_eq!(aliases(Some(&explicit)), ["live-explicit"]);
    assert_eq!(
        catalog_auth_failure_message(Some(&CredentialAlias::new("dead-default"))),
        "account `dead-default` cannot authenticate the model catalog; switch to a live account or re-authenticate it"
    );
}

#[test]
fn rate_limited_default_serves_catalog_and_alternate_requires_matching_auth() {
    let mut accounts = memory_accounts();
    for (alias, status, active, auth_method) in [
        (
            "limited-default",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            true,
            AuthMethod::OAuth,
        ),
        (
            "wrong-auth",
            CredentialStatus::Ok,
            false,
            AuthMethod::ApiKey,
        ),
        ("live-oauth", CredentialStatus::Ok, false, AuthMethod::OAuth),
    ] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: None,

                alias: CredentialAlias::new(alias),
                provider: OPENAI_OAUTH_PROVIDER_NAME.to_owned(),
                base_url: None,
                auth_method,
                identity: alias.to_owned(),
                status,
                active,
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("seed account");
    }
    let candidates = model_refresh_candidates(
        &accounts,
        OPENAI_OAUTH_PROVIDER_NAME,
        AuthMethod::OAuth,
        None,
    )
    .expect("candidates");
    assert_eq!(
        candidates
            .iter()
            .map(|row| row.alias.as_str())
            .collect::<Vec<_>>(),
        ["limited-default", "live-oauth"]
    );
    let live = CredentialAlias::new("live-oauth");
    assert!(provider_has_other_usable_account(
        &accounts,
        OPENAI_OAUTH_PROVIDER_NAME,
        &live,
        &ProviderAuthRequirementWire::OAuth
    ));
    accounts
        .set_status(&live, CredentialStatus::Expired)
        .expect("expire alternate");
    assert!(!provider_has_other_usable_account(
        &accounts,
        OPENAI_OAUTH_PROVIDER_NAME,
        &CredentialAlias::new("limited-default"),
        &ProviderAuthRequirementWire::OAuth
    ));
    assert!(
        !provider_has_other_usable_account(
            &accounts,
            OPENAI_OAUTH_PROVIDER_NAME,
            &CredentialAlias::new("limited-default"),
            &ProviderAuthRequirementWire::None
        ),
        "a credential-free catalog has no account-specific failure to isolate"
    );
}

/// MUTATION CHECK: remove the provably-different-account guard from
/// `handle_oauth_import_heal`. Expected runtime failure: resolving member A's
/// expired import returns member B's access token (or commits B elsewhere).
#[tokio::test(flavor = "current_thread")]
async fn import_heal_never_hands_an_alias_another_members_token() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(
        &source_path,
        codex_member_fixture("member-a", "synthetic-access-a"),
    )
    .expect("write Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::import_heal_never_hands_an_alias_another_members_token",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let source_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, broker, snapshot, refresh_fences) = start_oauth_import_heal_test_actor(
        &store,
        Arc::clone(&vault),
        import_refresh_catalog("http://127.0.0.1:1/token"),
    );
    let descriptor = import_codex_for_heal(&actor).await;
    mark_import_expired(&actor, vault.as_ref(), &refresh_fences, &descriptor).await;
    std::fs::write(
        &source_path,
        codex_member_fixture("member-b", "synthetic-access-b"),
    )
    .expect("switch Codex login to member B");

    let resolved = broker.resolve(&descriptor).await;
    assert!(
        !matches!(&resolved, Ok(access) if access.expose_secret() == b"synthetic-access-b"),
        "member A's alias must never resolve member B's token"
    );
    // A failed own-lineage refresh may leave A expired or tombstoned, but
    // never holding B's token.
    if let Ok(stored) = vault.resolve(&descriptor.alias)
        && let Ok(stored) = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
    {
        assert_ne!(stored.access_token(), b"synthetic-access-b");
    }
    assert_eq!(
        snapshot.lock().expect("snapshot").len(),
        1,
        "a background heal never creates another member's account"
    );

    assert!(broker.shutdown().await);
    actor.shutdown().await;
    store.close().await.expect("close");
}

fn codex_member_fixture(member: &str, access: &str) -> Vec<u8> {
    let claims = format!(
        r#"{{"sub":"{member}","email":"{member}@example.test","https://api.openai.com/auth":{{"chatgpt_account_id":"shared-team","chatgpt_plan_type":"team"}}}}"#
    );
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    serde_json::json!({
        "tokens": {
            "id_token": format!("e30.{payload}.signature"),
            "access_token": access,
            "refresh_token": format!("{access}-refresh"),
            "account_id": "shared-team",
        }
    })
    .to_string()
    .into_bytes()
}

/// MUTATION CHECK: make `oauth_import_retarget` return `None`. Expected
/// runtime failure: member B's import overwrites member A's `openai-oauth`
/// credential (one row, A's vault bytes replaced) instead of adding a row.
#[tokio::test(flavor = "current_thread")]
async fn codex_import_of_another_workspace_member_never_overwrites_the_first() {
    let fixture_dir = test_store_dir();
    let source_path = fixture_dir.path().join("codex-auth.json");
    std::fs::write(
        &source_path,
        codex_member_fixture("member-a", "synthetic-access-a"),
    )
    .expect("write Codex fixture");
    if run_oauth_import_env_child(
        "accounts::accounts_tests::codex_import_of_another_workspace_member_never_overwrites_the_first",
        &[("HAIDER_CODEX_AUTH_PATH", &source_path)],
    ) {
        return;
    }
    let source_path = std::path::PathBuf::from(
        std::env::var_os("HAIDER_CODEX_AUTH_PATH").expect("isolated Codex path"),
    );
    let store_dir = test_store_dir();
    let store = open_store(store_dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let access = |alias: &str| {
        let stored = vault
            .resolve(&CredentialAlias::new(alias))
            .expect("vaulted import");
        haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())
            .expect("decode import")
            .access_token()
            .to_vec()
    };
    for (step, member, expected_alias, expected_rows) in [
        (1, "member-a", "openai-oauth", 1),
        (2, "member-b", "openai-oauth-2", 2),
        (3, "member-b", "openai-oauth-2", 2),
        (4, "member-a", "openai-oauth", 2),
    ] {
        std::fs::write(
            &source_path,
            codex_member_fixture(member, &format!("synthetic-access-{member}-{step}")),
        )
        .expect("rewrite Codex fixture");
        let (sink, mut frames) = channel_sink();
        send_oauth_import(&actor.commands(), sink, &format!("import-{step}"), "codex").await;
        match tokio::time::timeout(Duration::from_secs(2), frames.recv())
            .await
            .expect("import deadline")
            .expect("import response")
        {
            WireFrame::Response {
                body: ResponseBody::AccountOAuthImport { descriptor, .. },
                ..
            } => assert_eq!(descriptor.alias.as_str(), expected_alias, "step {step}"),
            other => panic!("unexpected import response at step {step}: {other:?}"),
        }
        assert_eq!(
            snapshot.lock().expect("snapshot").len(),
            expected_rows,
            "step {step}"
        );
        assert_eq!(
            access(expected_alias),
            format!("synthetic-access-{member}-{step}").into_bytes()
        );
    }
    // Each member's credential stayed in its own row throughout.
    assert_eq!(access("openai-oauth"), b"synthetic-access-member-a-4");
    assert_eq!(access("openai-oauth-2"), b"synthetic-access-member-b-3");
    actor.shutdown().await;
    store.close().await.expect("close");
}

#[test]
fn interactive_oauth_promotion_retains_but_disables_external_source() {
    let profile = test_store_dir();
    let root = profile.path().join("codex-owned-before-relogin");
    write_linked_codex_source(&root, "acct-promotion-973", "owner@example.test");
    let source_path = root.join("auth.json");
    let source_before = std::fs::read(&source_path).expect("read source before promotion");

    let mut registry = CredentialSourceRegistry::load(profile.path()).expect("source registry");
    registry
        .enroll(CredentialSourceKind::CodexHome, &root, Some("Codex source"))
        .expect("enroll source");
    let mut accounts = memory_accounts();
    reconcile_credential_sources(&mut registry, &mut accounts).expect("reconcile source");
    let alias = CredentialAlias::new(
        registry.records()[0]
            .account_alias
            .as_deref()
            .expect("linked alias"),
    );
    let registry = Arc::new(StdMutex::new(registry));
    let snapshot = empty_source_snapshot();

    promote_linked_alias_to_haider_oauth(&registry, &snapshot, &accounts, &alias)
        .expect("promote interactive OAuth account");

    let registry_guard = registry.lock().expect("registry lock");
    let retained = &registry_guard.records()[0];
    assert!(
        !retained.enabled,
        "the enrollment remains but cannot reconcile"
    );
    assert_eq!(
        retained.account_alias, None,
        "source is no longer its owner"
    );
    assert_eq!(
        std::fs::read(&source_path).expect("read retained source"),
        source_before,
        "promotion never rewrites or removes the external credential file"
    );
    drop(registry_guard);
    let wires = snapshot.lock().expect("snapshot lock");
    assert!(wires.iter().any(|source| {
        source.kind == "codex_home" && source.account_alias.is_none() && source.health == "disabled"
    }));
    assert!(wires.iter().any(|source| {
        source.kind == "haider_oauth" && source.account_alias.as_ref() == Some(&alias)
    }));
    drop(wires);

    {
        let mut registry = registry.lock().expect("registry lock");
        registry
            .enroll(
                CredentialSourceKind::CodexHome,
                &root,
                Some("Codex source re-enrolled"),
            )
            .expect("explicitly re-enroll source");
        reconcile_credential_sources(&mut registry, &mut accounts)
            .expect("reconcile re-enrolled source");
        let source_alias = CredentialAlias::new(
            registry.records()[0]
                .account_alias
                .as_deref()
                .expect("new linked alias"),
        );
        assert_ne!(
            source_alias, alias,
            "re-enrollment cannot take the OAuth alias"
        );
        assert!(accounts.get(&source_alias).is_some());
    }
    assert!(
        accounts.get(&alias).is_some(),
        "the promoted credential is retained"
    );
    assert_eq!(
        accounts.list().len(),
        2,
        "re-enrollment is an explicit split"
    );
}

fn claude_relogin_bundle(
    access_token: &[u8],
    account_id: &str,
    expires_at_unix_ms: u64,
) -> haider_accounts::OAuthTokenBundleV1 {
    let identity = if account_id.starts_with("anthropic:") {
        AccountIdentity {
            subject_hash: None,
            email: None,
            display_name: Some("Claude Max subscription".to_owned()),
            account_id: Some(account_id.to_owned()),
            plan: None,
            issuer: Some("https://claude.ai".to_owned()),
            captured_at: 1,
            verified: false,
        }
    } else {
        stable_test_identity(&format!("{account_id}@example.test"), Some(account_id))
    };
    haider_accounts::OAuthTokenBundleV1::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        "https://claude.ai".to_owned(),
        "test-audience".to_owned(),
        None,
        "Bearer".to_owned(),
        Zeroizing::new(access_token.to_vec()),
        Some(Zeroizing::new(b"synthetic-refresh".to_vec())),
        expires_at_unix_ms,
        None,
        vec!["user:inference".to_owned()],
        haider_accounts::OAuthIdentityV1 {
            subject_hash: blake3::hash(account_id.as_bytes()).to_hex().to_string(),
            display_identity: identity.summary(),
        },
        1,
    )
    .expect("synthetic Claude bundle")
    .with_account_identity(identity)
}

async fn claude_relogin(
    commands: &mpsc::Sender<AccountCommand>,
    sink: &Arc<dyn FrameSink>,
    frames: &mut mpsc::UnboundedReceiver<WireFrame>,
    command_id: &str,
    requested: &str,
    bundle: haider_accounts::OAuthTokenBundleV1,
) -> CredentialDescriptor {
    commands
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: command_id.to_owned(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
            display_alias: requested.to_owned(),
            claim: Some(OAuthReadyClaim::for_account_test(
                ANTHROPIC_OAUTH_PROVIDER_NAME,
                requested,
                bundle,
            )),
            route: LoginRoute {
                request_id: RequestId::new(format!("request-{command_id}")),
                sink: Arc::clone(sink),
            },
        })))
        .await
        .expect("send synthetic re-login");
    match tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("re-login deadline")
        .expect("re-login response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountAdd { descriptor },
            ..
        } => descriptor,
        other => panic!("unexpected re-login response: {other:?}"),
    }
}

fn snapshot_row(snapshot: &AccountsSnapshot, alias: &str) -> CredentialDescriptor {
    snapshot
        .lock()
        .expect("account snapshot")
        .iter()
        .find(|row| row.alias.as_str() == alias)
        .cloned()
        .unwrap_or_else(|| panic!("row `{alias}` missing"))
}

/// Adjudicated 973 rule: re-login through alias X that authenticates a
/// provably different account never rewrites X. Same identity updates X in
/// place; a different identity that another row holds updates that row; an
/// unknown different identity gets `next_free_account_alias` and becomes the
/// active row. X's token, identity and label (what its pinned sessions
/// resolve through) are untouched in both retarget cases.
#[tokio::test]
async fn claude_relogin_with_a_different_account_never_replaces_the_requested_alias() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    let far = u64::MAX - 1;
    let account_a = "account=a;organization=o";
    let account_b = "account=b;organization=o";
    let account_c = "account=c;organization=o";
    for (command, alias, token, account) in [
        ("seed-a", "work", b"access-a1".as_slice(), account_a),
        ("seed-b", "personal", b"access-b1".as_slice(), account_b),
    ] {
        let saved = claude_relogin(
            &commands,
            &sink,
            &mut frames,
            command,
            alias,
            claude_relogin_bundle(token, account, far),
        )
        .await;
        assert_eq!(saved.alias.as_str(), alias);
    }
    let pinned = CredentialAlias::new("work");
    let pinned_secret = || {
        vault
            .resolve(&pinned)
            .expect("pinned alias secret")
            .expose_secret()
            .to_vec()
    };
    let before_row = snapshot_row(&snapshot, "work");
    let before_secret = pinned_secret();

    // Different identity that another row holds: that row is updated.
    let saved = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "relogin-work-as-b",
        "work",
        claude_relogin_bundle(b"access-b2", account_b, far),
    )
    .await;
    assert_eq!(saved.alias.as_str(), "personal");
    assert!(saved.active);
    assert_eq!(
        haider_accounts::OAuthTokenBundleV1::decode(
            vault
                .resolve(&CredentialAlias::new("personal"))
                .expect("personal secret")
                .expose_secret()
        )
        .expect("decode personal")
        .access_token(),
        b"access-b2"
    );
    assert_eq!(pinned_secret(), before_secret, "X's token is untouched");
    assert_eq!(
        snapshot_row(&snapshot, "work").account_identity,
        before_row.account_identity
    );

    // Different identity that no row holds: saved to the next free alias,
    // made active, X untouched.
    let saved = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "relogin-work-as-c",
        "work",
        claude_relogin_bundle(b"access-c1", account_c, far),
    )
    .await;
    assert_eq!(saved.alias.as_str(), ANTHROPIC_OAUTH_PROVIDER_NAME);
    assert!(saved.active);
    assert_eq!(
        saved
            .account_identity
            .as_ref()
            .and_then(|identity| identity.account_id.as_deref()),
        Some(account_c)
    );
    {
        let rows = snapshot.lock().expect("account snapshot");
        assert_eq!(rows.len(), 3, "exactly one new row");
        assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    }
    assert_eq!(pinned_secret(), before_secret, "X's token is untouched");
    let after_row = snapshot_row(&snapshot, "work");
    assert_eq!(after_row.account_identity, before_row.account_identity);
    assert_eq!(after_row.identity, before_row.identity);
    assert_eq!(after_row.label, before_row.label);
    assert_eq!(after_row.status, before_row.status);

    // Same identity: X is updated in place and selected.
    let saved = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "relogin-work-as-a",
        "work",
        claude_relogin_bundle(b"access-a2", account_a, far),
    )
    .await;
    assert_eq!(saved.alias.as_str(), "work");
    assert!(saved.active);
    assert_ne!(pinned_secret(), before_secret);
    assert_eq!(snapshot.lock().expect("account snapshot").len(), 3);

    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// A dead pre-973 Claude row (synthetic `anthropic:` id, expired token) can
/// never be identified, so it is never "provably different": re-login
/// through its alias upgrades it in place instead of adding a duplicate.
/// An identity-less re-login (profile unavailable) also stays in place.
#[tokio::test]
async fn dead_legacy_claude_row_relogin_upgrades_in_place() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let commands = actor.commands();
    let (sink, mut frames) = channel_sink();
    // Expired access token: no live profile probe can run for this row.
    let seeded = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "seed-legacy",
        "anthropic-oauth-2",
        claude_relogin_bundle(b"dead-access", "anthropic:0123456789abcdef", 1),
    )
    .await;
    assert_eq!(seeded.alias.as_str(), "anthropic-oauth-2");
    let saved = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "relogin-legacy",
        "anthropic-oauth-2",
        claude_relogin_bundle(
            b"fresh-access",
            "account=owner;organization=o",
            u64::MAX - 1,
        ),
    )
    .await;
    assert_eq!(saved.alias.as_str(), "anthropic-oauth-2");
    assert_eq!(
        saved
            .account_identity
            .as_ref()
            .and_then(|identity| identity.account_id.as_deref()),
        Some("account=owner;organization=o"),
        "the legacy row is upgraded to the verified coordinate"
    );
    // A verified row re-logged while the profile is unavailable keeps its
    // alias: an unverified identity never proves a different account.
    let saved = claude_relogin(
        &commands,
        &sink,
        &mut frames,
        "relogin-unverified",
        "anthropic-oauth-2",
        claude_relogin_bundle(
            b"fresh-access-2",
            "anthropic:fedcba9876543210",
            u64::MAX - 1,
        ),
    )
    .await;
    assert_eq!(saved.alias.as_str(), "anthropic-oauth-2");
    assert_eq!(snapshot.lock().expect("account snapshot").len(), 1);
    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// A fresh Claude login whose identity matches an unverified row that the
/// live upgrade skipped (`Expired`/`Revoked`) is routed into that row when
/// the row's OWN token still proves the identity; dead-token rows and
/// ambiguous matches are never guessed.
#[tokio::test]
async fn fresh_claude_login_reaches_a_skipped_legacy_row_only_by_its_own_probe() {
    struct FakeProfile;
    #[async_trait::async_trait]
    impl LegacyAnthropicProfileSource for FakeProfile {
        async fn identity(&self, access_token: &[u8], _issuer: &str) -> Option<AccountIdentity> {
            let account = match access_token {
                b"legacy-owner" | b"legacy-owner-again" => "account=owner;organization=o",
                b"legacy-other" => "account=other;organization=o",
                _ => return None,
            };
            Some(stable_test_identity("x@example.test", Some(account)))
        }
    }
    let mut accounts = memory_accounts();
    let vault = MemoryVault::new();
    let seed = |accounts: &mut AccountStore<Box<dyn StoreLike>>,
                alias: &str,
                token: &[u8],
                expires: u64,
                status: CredentialStatus| {
        let bundle = claude_relogin_bundle(token, "anthropic:0123456789abcdef", expires);
        vault
            .put(
                &CredentialAlias::new(alias),
                &bundle.encode().expect("encode"),
            )
            .expect("seed secret");
        let mut descriptor = oauth_descriptor_for(
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            &CredentialAlias::new(alias),
            &bundle,
            false,
        );
        descriptor.status = status;
        accounts.add(descriptor).expect("seed row");
    };
    let far = u64::MAX - 1;
    seed(
        &mut accounts,
        "claude-expired",
        b"legacy-owner",
        far,
        CredentialStatus::Expired,
    );
    seed(
        &mut accounts,
        "claude-other",
        b"legacy-other",
        far,
        CredentialStatus::Revoked,
    );
    seed(
        &mut accounts,
        "claude-dead",
        b"legacy-owner",
        1,
        CredentialStatus::Revoked,
    );
    let incoming = claude_relogin_bundle(b"fresh", "account=owner;organization=o", far);
    let requested = CredentialAlias::new("anthropic-oauth");
    assert_eq!(
        match_unprobed_legacy_anthropic_row(&accounts, &vault, &FakeProfile, &requested, &incoming)
            .await
            .as_ref()
            .map(CredentialAlias::as_str),
        Some("claude-expired")
    );
    // An unverified incoming identity is never matched.
    let unverified = claude_relogin_bundle(b"fresh", "anthropic:ffffffffffffffff", far);
    assert!(
        match_unprobed_legacy_anthropic_row(
            &accounts,
            &vault,
            &FakeProfile,
            &requested,
            &unverified
        )
        .await
        .is_none()
    );
    // Two provable matches are left for explicit removal, not guessed.
    seed(
        &mut accounts,
        "claude-expired-2",
        b"legacy-owner-again",
        far,
        CredentialStatus::Expired,
    );
    assert!(
        match_unprobed_legacy_anthropic_row(&accounts, &vault, &FakeProfile, &requested, &incoming)
            .await
            .is_none()
    );
}

/// A legacy profile probe sends a row's token only to the profile endpoint
/// of the authority that issued it: a bundle from another issuer (a debug
/// fake-OAuth token in a live process, or a live token under the fake) is
/// never probed.
#[tokio::test]
async fn legacy_profile_probe_never_sends_a_token_across_issuers() {
    struct CountingProfile(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl LegacyAnthropicProfileSource for CountingProfile {
        async fn identity(&self, _access_token: &[u8], _issuer: &str) -> Option<AccountIdentity> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(stable_test_identity(
                "x@example.test",
                Some("account=x;organization=o"),
            ))
        }
    }
    let mut accounts = memory_accounts();
    let vault = MemoryVault::new();
    let alias = CredentialAlias::new("anthropic-foreign");
    let mut bundle = claude_relogin_bundle(
        b"foreign-access",
        "anthropic:0123456789abcdef",
        u64::MAX - 1,
    );
    bundle.issuer = "http://127.0.0.1:9".to_owned();
    vault
        .put(&alias, &bundle.encode().expect("encode"))
        .expect("seed secret");
    accounts
        .add(oauth_descriptor_for(
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            &alias,
            &bundle,
            true,
        ))
        .expect("seed row");
    let profile = CountingProfile(std::sync::atomic::AtomicUsize::new(0));
    assert!(
        !upgrade_legacy_anthropic_identities(
            &mut accounts,
            &vault,
            &RefreshFenceRegistry::default(),
            &profile,
            IdentityUpgradeScope::Startup,
        )
        .await
    );
    assert_eq!(profile.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

fn v2_actor_with(
    store: &SqliteStoreHandle,
    accounts: AccountStore<Box<dyn StoreLike>>,
    vault: Arc<MemoryVault>,
) -> (AccountActorHandle, AccountsSnapshot, AccountSourcesSnapshot) {
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
    let source_snapshot = empty_source_snapshot();
    let providers = test_provider_registry();
    let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
    let actor = start_account_actor(AccountActorConfig {
        store: store.clone(),
        accounts,
        vault: vault as Arc<dyn Vault>,
        validator: Arc::new(ProviderCredentialValidator),
        snapshot: Arc::clone(&snapshot),
        management: Some(management),
        device_discovery: DeviceDiscoverySnapshot::new(true),
        profile_id: "v2-accounts-test".into(),
        default_model: "unused".into(),
        providers,
        provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
        reserved_aliases: HashSet::new(),
        refresh_fences: RefreshFenceRegistry::default(),
        source_registry: empty_source_registry(),
        source_snapshot: Arc::clone(&source_snapshot),
    });
    (actor, snapshot, source_snapshot)
}

/// Seeds `alias` as a verified Claude row holding `bundle` with `status`.
fn v2_seed_claude_row(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &MemoryVault,
    alias: &str,
    bundle: &haider_accounts::OAuthTokenBundleV1,
    status: CredentialStatus,
    active: bool,
) {
    let alias = CredentialAlias::new(alias);
    vault
        .put(&alias, &bundle.encode().expect("encode"))
        .expect("seed vault");
    let mut descriptor =
        oauth_descriptor_for(ANTHROPIC_OAUTH_PROVIDER_NAME, &alias, bundle, active);
    descriptor.status = status;
    accounts.add(descriptor).expect("seed row");
}

/// Item 4 (stage 8): an in-place re-login of a revoked row republishes the
/// derived source line, so it reads "ready" at once instead of "revoked"
/// until the next restart or scan. Fails without the republish.
#[tokio::test]
async fn v2_relogin_of_a_revoked_row_republishes_its_source_line() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let mut accounts = memory_accounts();
    let account = "account=a;organization=o";
    v2_seed_claude_row(
        &mut accounts,
        &vault,
        "work",
        &claude_relogin_bundle(b"old-access", account, u64::MAX - 1),
        CredentialStatus::Revoked,
        true,
    );
    let (mut actor, _snapshot, sources) = v2_actor_with(&store, accounts, Arc::clone(&vault));
    let (sink, mut frames) = channel_sink();
    let saved = claude_relogin(
        &actor.commands(),
        &sink,
        &mut frames,
        "v2-relogin-revoked",
        "work",
        claude_relogin_bundle(b"new-access", account, u64::MAX - 1),
    )
    .await;
    assert_eq!(saved.alias.as_str(), "work");
    assert_eq!(saved.status, CredentialStatus::Ok);
    let health = sources
        .lock()
        .expect("source snapshot")
        .iter()
        .find(|source| source.source_id == "haider_oauth:work")
        .map(|source| source.health.clone());
    assert_eq!(health.as_deref(), Some("ready"));
    actor.shutdown().await;
    store.close().await.expect("close store");
}

async fn v2_claim_pending_add(
    store: &SqliteStoreHandle,
    command_id: &str,
    alias: &str,
    directory: &std::path::Path,
) {
    let identity = OAuthAddIdentity {
        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
        physical_alias: alias.to_owned(),
        display_alias: alias.to_owned(),
        auth_method: "oauth".into(),
        recovery_target: None,
    };
    let json = identity.canonical_json().expect("coordinates");
    let digest = blake3::hash(json.as_bytes()).to_hex().to_string();
    assert!(matches!(
        store
            .account_add_claim_receipt(command_id.to_owned(), digest, json)
            .await
            .expect("claim"),
        AccountAddClaim::Fresh
    ));
    // Recreate the historical no-target receipt. New claims protect their
    // requested alias atomically, which the fresh-claim regression covers.
    let database = rusqlite::Connection::open(directory.join("store.sqlite"))
        .expect("historical fixture database");
    database.execute(
        "UPDATE command_receipts SET request_json = ?2, recovery_json = NULL WHERE command_id = ?1",
        rusqlite::params![command_id, identity.canonical_json().expect("historical coordinates")],
    ).expect("historical pending coordinates");
}

/// Same-process resume of an interrupted different-account retarget replays
/// the staged bundle into the alias it targeted; it must not finalize the
/// requested alias X (which it never wrote). Fails without `staged_elsewhere`.
#[tokio::test]
async fn v2_resume_of_an_interrupted_retarget_replays_the_staged_bundle() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let mut accounts = memory_accounts();
    v2_seed_claude_row(
        &mut accounts,
        &vault,
        "work",
        &claude_relogin_bundle(b"a-access", "account=a;organization=o", u64::MAX - 1),
        CredentialStatus::Revoked,
        true,
    );
    let x_before = vault
        .resolve(&CredentialAlias::new("work"))
        .expect("x")
        .expose_secret()
        .to_vec();
    // The interrupted attempt: receipt claimed and the retargeted bundle
    // staged, then the process stopped before any write.
    let command = "v2-interrupted-retarget";
    v2_claim_pending_add(&store, command, "work", dir.path()).await;
    put_oauth_staging(
        Arc::clone(&vault) as Arc<dyn Vault>,
        &oauth_staging_alias(command),
        &claude_relogin_bundle(b"b-access", "account=b;organization=o", u64::MAX - 1),
    )
    .await
    .expect("stage");
    let (mut actor, _snapshot, _sources) = v2_actor_with(&store, accounts, Arc::clone(&vault));
    let (sink, mut frames) = channel_sink();
    actor
        .commands()
        .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
            command_id: command.to_owned(),
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.to_owned(),
            display_alias: "work".to_owned(),
            claim: None,
            route: LoginRoute {
                request_id: RequestId::new("v2-resume"),
                sink: Arc::clone(&sink),
            },
        })))
        .await
        .expect("send resume");
    let saved = match tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("resume deadline")
        .expect("resume response")
    {
        WireFrame::Response {
            body: ResponseBody::AccountAdd { descriptor },
            ..
        } => descriptor,
        other => panic!("unexpected resume response: {other:?}"),
    };
    assert_eq!(saved.alias.as_str(), ANTHROPIC_OAUTH_PROVIDER_NAME);
    assert_eq!(
        vault
            .resolve(&CredentialAlias::new("work"))
            .expect("x")
            .expose_secret(),
        x_before.as_slice(),
        "X is never written by the replay"
    );
    actor.shutdown().await;
    store.close().await.expect("close store");
}

/// Item 1 (stage 8): startup reconciliation of a pending retarget records the
/// alias the staged bundle was written to, not the untouched requested X,
/// and drops the stage; a stage no row holds stays pending.
#[tokio::test]
async fn v2_restart_reconciles_a_pending_retarget_to_the_alias_it_wrote() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let mut accounts = memory_accounts();
    let b_bundle = claude_relogin_bundle(b"b-access", "account=b;organization=o", u64::MAX - 1);
    v2_seed_claude_row(
        &mut accounts,
        &vault,
        "work",
        &claude_relogin_bundle(b"a-access", "account=a;organization=o", u64::MAX - 1),
        CredentialStatus::Revoked,
        false,
    );
    v2_seed_claude_row(
        &mut accounts,
        &vault,
        "anthropic-oauth",
        &b_bundle,
        CredentialStatus::Ok,
        true,
    );
    let x_before = accounts
        .get(&CredentialAlias::new("work"))
        .cloned()
        .expect("x");
    // Retarget durable in `anthropic-oauth`, receipt still pending.
    let wrote = "v2-restart-wrote";
    v2_claim_pending_add(&store, wrote, "work", dir.path()).await;
    put_oauth_staging(
        Arc::clone(&vault) as Arc<dyn Vault>,
        &oauth_staging_alias(wrote),
        &b_bundle,
    )
    .await
    .expect("stage");
    // A second retarget that never reached its write.
    let unwritten = "v2-restart-unwritten";
    v2_claim_pending_add(&store, unwritten, "work", dir.path()).await;
    put_oauth_staging(
        Arc::clone(&vault) as Arc<dyn Vault>,
        &oauth_staging_alias(unwritten),
        &claude_relogin_bundle(b"c-access", "account=c;organization=o", u64::MAX - 1),
    )
    .await
    .expect("stage");

    let provision = VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>);
    reconcile_oauth_add_receipts(&store, &mut accounts, &provision)
        .await
        .expect("reconcile");
    let receipts = store.account_add_receipts().await.expect("receipts");
    let row = |command: &str| {
        receipts
            .iter()
            .find(|row| row.command_id == command)
            .cloned()
            .expect("receipt row")
    };
    let finalized = row(wrote);
    assert_eq!(finalized.state, "committed");
    let response: AccountAddReceiptResponse =
        serde_json::from_str(finalized.response_json.as_deref().expect("response"))
            .expect("decode response");
    assert_eq!(response.descriptor.alias.as_str(), "anthropic-oauth");
    assert!(
        vault
            .resolve(&oauth_staging_alias(wrote))
            .is_err_and(|error| error.code == ErrorCode::CredentialMissing),
        "a reconciled stage is dropped"
    );
    assert_eq!(
        row(unwritten).state,
        "pending",
        "an unwritten retarget stays pending"
    );
    assert_eq!(
        accounts.get(&CredentialAlias::new("work")),
        Some(&x_before),
        "X untouched"
    );
    store.close().await.expect("close store");
}

/// Stage-8 blocker: while the debug fake-OAuth hook fakes `anthropic-oauth`,
/// Claude credential import, device adoption and import heal are refused
/// with a typed error before any credential is read, and nothing reaches the
/// fake (0 connections of any kind: token, refresh or profile). The child
/// process runs with `HAIDER_TEST_FAKE_OAUTH_ORIGIN` pointing at a counting
/// loopback listener owned by the parent.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "current_thread")]
async fn v2_fake_oauth_mode_refuses_claude_import_adoption_and_heal() {
    const TEST: &str =
        "accounts::accounts_tests::v2_fake_oauth_mode_refuses_claude_import_adoption_and_heal";
    if std::env::var_os(OAUTH_IMPORT_ENV_CHILD).is_none() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake");
        listener.set_nonblocking(true).expect("nonblocking");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let counter = {
            let (hits, stop) = (Arc::clone(&hits), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if listener.accept().is_ok() {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let home = test_store_dir();
        let creds = home.path().join("claude-credentials.json");
        std::fs::write(&creds, CLAUDE_IMPORT_FIXTURE).expect("fixture");
        assert!(run_oauth_import_env_child(
            TEST,
            &[
                ("HOME", home.path()),
                ("HAIDER_CLAUDE_CREDS_PATH", &creds),
                (
                    crate::oauth::debug_fake_oauth::ORIGIN_ENV,
                    std::path::Path::new(&origin),
                ),
            ],
        ));
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        counter.join().expect("counter");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no token, refresh or profile call may reach the fake"
        );
        return;
    }
    let refused = |error: &HaiderError| {
        error.code == ErrorCode::Unauthorized
            && error
                .message
                .contains(crate::oauth::debug_fake_oauth::ORIGIN_ENV)
    };
    // The hook really is active here, and imports would stamp the LIVE issuer.
    let origin = std::env::var(crate::oauth::debug_fake_oauth::ORIGIN_ENV).expect("origin");
    assert_eq!(
        crate::oauth::catalog_issuer(ANTHROPIC_OAUTH_PROVIDER_NAME).as_deref(),
        Some(origin.as_str())
    );
    assert_eq!(
        crate::oauth::OAuthProviderCatalog::live()
            .registration_issuer(ANTHROPIC_OAUTH_PROVIDER_NAME)
            .as_deref(),
        Some("https://claude.ai")
    );
    let native = Arc::new(StubAccountClaudeNative::with_bytes(CLAUDE_IMPORT_FIXTURE));
    reset_oauth_import_read_count();

    // Import (file and owner-store loaders).
    // (Import material carries secrets and deliberately has no Debug.)
    let Err(error) = load_oauth_import_material_with_native(
        "claude-code",
        1,
        native.as_ref(),
        ClaudeNativeReadEvent::Significant,
    ) else {
        panic!("Claude import must be refused in fake mode");
    };
    assert!(refused(&error), "{error:?}");
    match load_claude_native_import_material(1, native.as_ref(), ClaudeNativeReadEvent::Ordinary) {
        Err(ClaudeNativeImportError::Invalid(error)) => assert!(refused(&error), "{error:?}"),
        other => panic!(
            "owner-store import must be refused: {:?}",
            other.map(|_| ())
        ),
    }
    // Import through the actor.
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let (mut actor, snapshot, _management) = start_oauth_import_test_actor(
        &store,
        Arc::clone(&vault),
        HashSet::new(),
        RefreshFenceRegistry::default(),
    );
    let (sink, mut frames) = channel_sink();
    send_oauth_import(&actor.commands(), sink, "v2-fake-import", "claude-code").await;
    match tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("import deadline")
        .expect("import response")
    {
        WireFrame::Response {
            body: ResponseBody::Error { message, .. },
            ..
        } => assert!(
            message.contains(crate::oauth::debug_fake_oauth::ORIGIN_ENV),
            "{message}"
        ),
        other => panic!("fake-mode import must be refused: {other:?}"),
    }
    assert!(snapshot.lock().expect("snapshot").is_empty());
    actor.shutdown().await;

    // Device adoption (when this build's discovery offers the owner store).
    let mut accounts = memory_accounts();
    let adoption =
        crate::device_discovery::discover_device_candidates_with_native(false, native.as_ref())
            .into_iter()
            .find(|candidate| candidate.wire.provider == ANTHROPIC_OAUTH_PROVIDER_NAME);
    println!("V2 adoption candidate offered: {}", adoption.is_some());
    if let Some(candidate) = adoption {
        let mut providers = test_provider_registry();
        let management = ManagementSnapshot::new(0, Vec::new(), providers.summaries(&|_| false));
        let adoption_snapshot: AccountsSnapshot = Arc::new(StdMutex::new(Vec::new()));
        let (sink, mut frames) = channel_sink();
        handle_device_import(
            &store,
            &mut accounts,
            Arc::clone(&vault) as Arc<dyn Vault>,
            &adoption_snapshot,
            Some(&management),
            &mut providers,
            &mut AutomaticCatalogDiscoveryQueue::new(false),
            &HashSet::new(),
            &RefreshFenceRegistry::default(),
            &HashSet::new(),
            Arc::new(UnreachableGcloud),
            native.clone(),
            DeviceImportJob {
                command_id: "v2-fake-adopt".to_owned(),
                candidate: candidate.wire.candidate,
                discovery_disabled: false,
                route: LoginRoute {
                    request_id: RequestId::new("v2-fake-adopt-request"),
                    sink,
                },
            },
        )
        .await;
        match frames.try_recv().expect("adoption response") {
            WireFrame::Response {
                body: ResponseBody::Error { message, .. },
                ..
            } => assert!(
                message.contains(crate::oauth::debug_fake_oauth::ORIGIN_ENV),
                "{message}"
            ),
            other => panic!("fake-mode adoption must be refused: {other:?}"),
        }
        assert!(accounts.list().is_empty());
    }

    // Import heal of a real-issuer (claude.ai) imported row.
    let alias = CredentialAlias::new(ANTHROPIC_OAUTH_PROVIDER_NAME);
    let bundle = claude_relogin_bundle(b"real-access", "account=r;organization=o", 1);
    assert_eq!(bundle.issuer, "https://claude.ai");
    let descriptor = oauth_descriptor_for(ANTHROPIC_OAUTH_PROVIDER_NAME, &alias, &bundle, true);
    accounts.add(descriptor.clone()).expect("seed imported row");
    vault
        .put(&alias, &bundle.encode().expect("encode"))
        .expect("seed vault");
    let identity = OAuthImportIdentity {
        source: "claude-code".into(),
        alias: alias.as_str().into(),
        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
        candidate: None,
    };
    let coordinates = identity.canonical_json().expect("coordinates");
    store
        .account_add_claim_receipt(
            "v2-imported".into(),
            blake3::hash(coordinates.as_bytes()).to_hex().to_string(),
            coordinates,
        )
        .await
        .expect("claim receipt");
    store
        .finalize_account_add_receipt(
            "v2-imported".into(),
            AccountAddReceiptResponse {
                descriptor: descriptor.clone(),
            },
        )
        .await
        .expect("commit receipt");
    let fences = RefreshFenceRegistry::default();
    let expected = OAuthRefreshFence {
        fence_epoch: fences.current(&alias),
        generation: bundle.generation,
        issuer: bundle.issuer.clone(),
        audience: bundle.audience.clone(),
        resource: bundle.resource.clone(),
        subject_hash: bundle.identity.subject_hash.clone(),
    };
    let heal_snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let error = handle_oauth_import_heal(
        &store,
        &mut accounts,
        Arc::clone(&vault) as Arc<dyn Vault>,
        &heal_snapshot,
        None,
        &mut test_provider_registry(),
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        &HashSet::new(),
        &fences,
        &HashSet::new(),
        &descriptor,
        &expected,
        native.clone(),
    )
    .await
    .expect_err("fake-mode heal must be refused, not NotImported or re-imported");
    assert!(refused(&error), "{error:?}");

    assert_eq!(native.reads(), 0, "no Claude credential was read");
    assert_eq!(oauth_import_read_count(), 0, "no import file was read");
    store.close().await.expect("close store");
}

/// Historical receipts intentionally retain the old request coordinates.
/// No migration or future-write change can substitute for reading the saved alias.
async fn a18_commit_oauth_receipt(
    store: &SqliteStoreHandle,
    command: &str,
    requested: &str,
    descriptor: CredentialDescriptor,
    source: Option<&str>,
) {
    let request = match source {
        Some(source) => OAuthImportIdentity {
            source: source.into(),
            alias: requested.into(),
            provider: descriptor.provider.clone(),
            candidate: None,
        }
        .canonical_json()
        .expect("import coordinates"),
        None => OAuthAddIdentity {
            provider: descriptor.provider.clone(),
            display_alias: requested.into(),
            physical_alias: requested.into(),
            auth_method: "oauth".into(),
            recovery_target: None,
        }
        .canonical_json()
        .expect("add coordinates"),
    };
    store
        .account_add_claim_receipt(
            command.into(),
            blake3::hash(request.as_bytes()).to_hex().to_string(),
            request.clone(),
        )
        .await
        .expect("claim historical receipt");
    store
        .finalize_account_add_receipt(command.into(), AccountAddReceiptResponse { descriptor })
        .await
        .expect("commit historical response");
    // Keep this fixture historical even when the current finalizer normalizes
    // its saved coordinate. No sign-in or key material is placed in SQLite.
    let database =
        rusqlite::Connection::open(store.root().join("store.sqlite")).expect("fixture database");
    database.execute("UPDATE command_receipts SET request_json = ?2, recovery_json = NULL WHERE command_id = ?1", rusqlite::params![command, request]).expect("historical request coordinates");
}

fn a18_descriptor(alias: &str, provider: &str, identity: &str) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,

        alias: CredentialAlias::new(alias),
        provider: provider.into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: identity.into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: Some(stable_test_identity(identity, Some(identity))),
        created_at_ms: Some(1),
    }
}

#[tokio::test]
async fn a18_immediate_restart_after_fresh_identity_dedup_preserves_one_account() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let vault = Arc::new(MemoryVault::new());
        let (mut actor, snapshot, _) = start_oauth_import_test_actor(
            &store,
            Arc::clone(&vault),
            HashSet::new(),
            RefreshFenceRegistry::default(),
        );
        let commands = actor.commands();
        let (sink, mut frames) = channel_sink();
        for (command, requested) in [("a18-first", "saved"), ("a18-dedup", "phantom")] {
            let bundle = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                openai_import_test_bundle(command.as_bytes(), b"synthetic-refresh", 1)
                    .with_account_identity(stable_test_identity(
                        "same@example.test",
                        Some("user:1:a;workspace:4:team"),
                    ))
            } else {
                claude_relogin_bundle(command.as_bytes(), "account=a;organization=o", u64::MAX - 1)
            };
            commands
                .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                    command_id: command.into(),
                    provider: provider.into(),
                    display_alias: requested.into(),
                    claim: Some(OAuthReadyClaim::for_account_test(
                        provider, requested, bundle,
                    )),
                    route: LoginRoute {
                        request_id: RequestId::new(command),
                        sink: Arc::clone(&sink),
                    },
                })))
                .await
                .expect("send fresh login");
            let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv())
                .await
                .expect("login deadline")
                .expect("login response");
            let WireFrame::Response {
                body: ResponseBody::AccountAdd { descriptor: saved },
                ..
            } = frame
            else {
                panic!("unexpected response: {frame:?}");
            };
            assert_eq!(saved.alias.as_str(), "saved");
        }
        actor.shutdown().await;
        let mut restarted = memory_accounts();
        for descriptor in snapshot.lock().expect("rows").iter().cloned() {
            restarted.add(descriptor).expect("existing projection");
        }
        reconcile_oauth_add_receipts(
            &store,
            &mut restarted,
            &VaultProvision::Available(vault as Arc<dyn Vault>),
        )
        .await
        .expect("immediate restart must not add the saved alias twice");
        assert_eq!(restarted.list().len(), 1);
        assert_eq!(restarted.list()[0].alias.as_str(), "saved");
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn a18_historical_retarget_recovery_uses_saved_alias_in_every_projection_state() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for (request_present, saved_present) in
            [(false, true), (true, false), (false, false), (true, true)]
        {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let saved = a18_descriptor("saved", provider, "latest identity");
            a18_commit_oauth_receipt(&store, "old-format", "requested", saved.clone(), None).await;
            let mut accounts = memory_accounts();
            if request_present {
                accounts
                    .add(a18_descriptor("requested", provider, "untouched identity"))
                    .expect("requested row");
            }
            if saved_present {
                accounts.add(saved.clone()).expect("saved row");
            }
            let heads = durable_account_heads(&store)
                .await
                .expect("lifecycle heads");
            assert_eq!(heads["saved"].command_id, "old-format");
            assert!(
                !heads.contains_key("requested"),
                "request is not a lifecycle write"
            );
            reconcile_oauth_add_receipts(
                &store,
                &mut accounts,
                &VaultProvision::Available(Arc::new(MemoryVault::new())),
            )
            .await
            .expect("recover committed response");
            assert_eq!(accounts.list().len(), 1 + usize::from(request_present));
            assert_eq!(
                accounts
                    .get(&CredentialAlias::new("saved"))
                    .expect("saved row")
                    .identity,
                "latest identity"
            );
            if request_present {
                assert_eq!(
                    accounts
                        .get(&CredentialAlias::new("requested"))
                        .expect("untouched request")
                        .identity,
                    "untouched identity"
                );
                if !saved_present {
                    assert!(
                        !accounts
                            .get(&CredentialAlias::new("saved"))
                            .expect("recovered row")
                            .active,
                        "healing does not steal active"
                    );
                }
            }
            // Reserving the unused request does not fence recovery of the saved alias.
            let rows = DurableAccountReceiptRows::load(&store).await.expect("rows");
            let mut missing = memory_accounts();
            reconcile_oauth_add_receipts_from(
                &store,
                &mut missing,
                &VaultProvision::Available(Arc::new(MemoryVault::new())),
                &rows.oauth_add,
                &heads,
                &HashSet::from(["requested".into()]),
            )
            .await
            .expect("request reservation is unrelated");
            assert!(missing.get(&CredentialAlias::new("saved")).is_some());
            let mut reserved = memory_accounts();
            reconcile_oauth_add_receipts_from(
                &store,
                &mut reserved,
                &VaultProvision::Available(Arc::new(MemoryVault::new())),
                &rows.oauth_add,
                &heads,
                &HashSet::from(["saved".into()]),
            )
            .await
            .expect("saved alias reserved");
            assert!(reserved.list().is_empty());
            store.close().await.expect("close");
        }
    }
}

#[tokio::test]
async fn a18_retargeted_adds_obey_tombstones_and_explicit_alias_reuse() {
    for neighbor in [false, true] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let provider = ANTHROPIC_OAUTH_PROVIDER_NAME;
        a18_commit_oauth_receipt(
            &store,
            "first-a",
            "a",
            a18_descriptor("a", provider, "A"),
            None,
        )
        .await;
        if neighbor {
            a18_commit_oauth_receipt(
                &store,
                "first-b",
                "b",
                a18_descriptor("b", provider, "B"),
                None,
            )
            .await;
        }
        a18_commit_oauth_receipt(
            &store,
            "dedup-a",
            "phantom",
            a18_descriptor("a", provider, "A refreshed"),
            None,
        )
        .await;
        let revision = store.management_revision().await.expect("revision");
        let remove_identity = RemoveIdentity {
            alias: "a".into(),
            expected_revision: Some(revision),
        };
        let (json, digest) = command_json(&remove_identity).expect("remove coordinates");
        store
            .account_remove_claim_receipt::<RemoveReceipt>(
                "remove-a".into(),
                digest,
                json,
                serde_json::to_string(&RemoveRecovery {
                    provider: provider.into(),
                    was_active: true,
                })
                .expect("recovery"),
                Some(revision),
                "a".into(),
                provider.into(),
                true,
            )
            .await
            .expect("claim remove");
        store
            .finalize_account_remove_receipt(
                "remove-a".into(),
                RemoveReceipt {
                    removed_alias: CredentialAlias::new("a"),
                    replacement_active_alias: neighbor.then(|| CredentialAlias::new("b")),
                },
            )
            .await
            .expect("remove tombstone");
        for reuse in [false, true] {
            if reuse {
                a18_commit_oauth_receipt(
                    &store,
                    "reuse-a",
                    "a",
                    a18_descriptor("a", provider, "C reused alias"),
                    None,
                )
                .await;
                // Another dedup after explicit reuse must outrank the original tombstone.
                a18_commit_oauth_receipt(
                    &store,
                    "dedup-c",
                    "phantom",
                    a18_descriptor("a", provider, "C latest"),
                    None,
                )
                .await;
            }
            let mut accounts = memory_accounts();
            let provision = VaultProvision::Available(Arc::new(MemoryVault::new()));
            reconcile_remove_receipts(&store, &mut accounts, &provision)
                .await
                .expect("remove recovery");
            reconcile_oauth_add_receipts(&store, &mut accounts, &provision)
                .await
                .expect("add recovery");
            assert_eq!(
                accounts
                    .get(&CredentialAlias::new("a"))
                    .map(|row| row.identity.as_str()),
                reuse.then_some("C latest"),
                "latest saved-alias mutation wins"
            );
            assert_eq!(accounts.get(&CredentialAlias::new("b")).is_some(), neighbor);
            assert!(accounts.get(&CredentialAlias::new("phantom")).is_none());
        }
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn a18_import_ownership_follows_saved_alias_and_keeps_untouched_source() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let provider = OPENAI_OAUTH_PROVIDER_NAME;
    let imported = a18_descriptor("openai-oauth", provider, "imported user/workspace");
    let other = a18_descriptor("other", provider, "other user/workspace");
    a18_commit_oauth_receipt(
        &store,
        "import-x",
        "openai-oauth",
        imported.clone(),
        Some("codex"),
    )
    .await;
    a18_commit_oauth_receipt(&store, "add-b", "other", other.clone(), None).await;
    // Interactive through imported X saves B; X retains source ownership.
    a18_commit_oauth_receipt(&store, "through-x", "openai-oauth", other.clone(), None).await;
    let mut accounts = memory_accounts();
    accounts.add(imported.clone()).expect("imported");
    accounts.add(other).expect("other");
    let rows = store.account_add_receipts().await.expect("receipts");
    let latest = latest_oauth_receipt_identities(&rows).expect("latest ownership");
    assert!(matches!(
        latest["openai-oauth"].1,
        OAuthReceiptIdentity::Import(_)
    ));
    assert!(matches!(latest["other"].1, OAuthReceiptIdentity::Add(_)));
    assert_eq!(
        select_oauth_import_alias(
            &store,
            &accounts,
            "next-import",
            "codex",
            provider,
            "openai-oauth"
        )
        .await
        .expect("source selection")
        .as_str(),
        "openai-oauth"
    );
    // Import then fresh interactive identity match saves X; import ownership ends.
    a18_commit_oauth_receipt(&store, "match-x", "phantom", imported, None).await;
    let rows = store.account_add_receipts().await.expect("receipts");
    let latest = latest_oauth_receipt_identities(&rows).expect("latest ownership");
    assert!(matches!(
        latest["openai-oauth"].1,
        OAuthReceiptIdentity::Add(_)
    ));
    assert!(!latest.contains_key("phantom"));
    assert_eq!(
        select_oauth_import_alias(
            &store,
            &accounts,
            "next-import",
            "codex",
            provider,
            "openai-oauth"
        )
        .await
        .expect("new import alias")
        .as_str(),
        "openai-oauth-2"
    );
    // A historical import can also carry different request and saved aliases.
    // Its source ownership and next import must resolve the saved row.
    a18_commit_oauth_receipt(
        &store,
        "retargeted-import",
        "import-request",
        accounts
            .get(&CredentialAlias::new("openai-oauth"))
            .expect("saved import")
            .clone(),
        Some("codex"),
    )
    .await;
    let rows = store.account_add_receipts().await.expect("receipts");
    let latest = latest_oauth_receipt_identities(&rows).expect("saved source ownership");
    assert!(matches!(
        latest["openai-oauth"].1,
        OAuthReceiptIdentity::Import(_)
    ));
    assert!(!latest.contains_key("import-request"));
    assert_eq!(
        select_oauth_import_alias(
            &store,
            &accounts,
            "next-import",
            "codex",
            provider,
            "openai-oauth"
        )
        .await
        .expect("retargeted source selection")
        .as_str(),
        "openai-oauth"
    );
    let descriptor = accounts
        .get(&CredentialAlias::new("openai-oauth"))
        .expect("saved imported descriptor")
        .clone();
    let fences = RefreshFenceRegistry::default();
    let bundle = openai_import_test_bundle(b"synthetic-access", b"synthetic-refresh", 1);
    let expected = OAuthRefreshFence {
        fence_epoch: fences.current(&descriptor.alias),
        generation: bundle.generation,
        issuer: bundle.issuer.clone(),
        audience: bundle.audience.clone(),
        resource: bundle.resource.clone(),
        subject_hash: bundle.identity.subject_hash.clone(),
    };
    let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![descriptor.clone()]));
    let native = Arc::new(StubAccountClaudeNative::unavailable());
    // An empty synthetic vault stops before the import source can be read.
    // Recognized source ownership must fail closed rather than NotImported.
    handle_oauth_import_heal(
        &store,
        &mut accounts,
        Arc::new(MemoryVault::new()),
        &snapshot,
        None,
        &mut test_provider_registry(),
        &mut AutomaticCatalogDiscoveryQueue::new(true),
        &HashSet::new(),
        &fences,
        &HashSet::new(),
        &descriptor,
        &expected,
        native.clone(),
    )
    .await
    .expect_err("retargeted import retains source ownership");
    assert_eq!(native.reads(), 0, "no native credential source was read");
    store.close().await.expect("close");
}

/// The older reader must leave staged work pending instead of finalizing untouched X.
/// The original request remains the same-command replay authority.
#[tokio::test]
async fn a23_pending_retarget_keeps_the_original_command_and_the_saved_target() {
    for target in ["work", "other", "missing"] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        v2_claim_pending_add(&store, "a23-command", "work", dir.path()).await;
        if target == "other" {
            let database =
                rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("database");
            database.execute("UPDATE command_receipts SET recovery_json = '{\"public_stage\":\"retained\"}' WHERE command_id = 'a23-command'", []).expect("existing additive metadata");
        }
        store
            .prepare_account_add_target("a23-command".into(), target.into())
            .await
            .expect("prepare target");
        let rows = store.account_add_receipts().await.expect("read");
        if target == "other" {
            let database =
                rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("database");
            let metadata: String = database
                .query_row(
                    "SELECT recovery_json FROM command_receipts WHERE command_id = 'a23-command'",
                    [],
                    |row| row.get(0),
                )
                .expect("metadata");
            let metadata: serde_json::Value =
                serde_json::from_str(&metadata).expect("public metadata");
            assert_eq!(metadata["public_stage"], "retained");
        }
        let request: serde_json::Value =
            serde_json::from_str(&rows[0].request_json).expect("request");
        assert!(
            request["physical_alias"]
                .as_str()
                .expect("previous coordinate")
                .starts_with("__oauth_pending_")
        );
        assert_eq!(request["recovery_target"], target);
        assert!(
            request.get("source").is_none(),
            "interactive ownership stays interactive for both readers"
        );
        assert!(
            matches!(
                serde_json::from_value::<OAuthReceiptIdentity>(request).expect("current reader"),
                OAuthReceiptIdentity::Add(_)
            ),
            "interactive ownership is preserved"
        );
        let original = OAuthAddIdentity {
            provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
            physical_alias: "work".into(),
            display_alias: "work".into(),
            auth_method: "oauth".into(),
            recovery_target: None,
        }
        .canonical_json()
        .expect("request");
        let digest = blake3::hash(original.as_bytes()).to_hex().to_string();
        assert!(matches!(
            store
                .account_add_claim_receipt("a23-command".into(), digest.clone(), original.clone())
                .await
                .expect("resume"),
            AccountAddClaim::ResumePending
        ));
        let descriptor = a18_descriptor(
            target,
            ANTHROPIC_OAUTH_PROVIDER_NAME,
            "account=a;organization=team",
        );
        store
            .finalize_account_add_receipt(
                "a23-command".into(),
                AccountAddReceiptResponse { descriptor },
            )
            .await
            .expect("finalize");
        let database =
            rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("database");
        let persisted: String = database
            .query_row(
                "SELECT request_json FROM command_receipts WHERE command_id = 'a23-command'",
                [],
                |row| row.get(0),
            )
            .expect("persisted request");
        let persisted: serde_json::Value =
            serde_json::from_str(&persisted).expect("persisted coordinates");
        assert_eq!(
            persisted["physical_alias"], target,
            "finalization atomically publishes the actual alias for the previous reader"
        );
        assert!(persisted.get("recovery_target").is_none());
        assert!(matches!(
            store
                .account_add_claim_receipt("a23-command".into(), digest.clone(), original)
                .await
                .expect("replay"),
            AccountAddClaim::Committed(_)
        ));
        assert!(
            store
                .account_add_claim_receipt(
                    "a23-command".into(),
                    digest,
                    serde_json::json!({"provider":"different"}).to_string(),
                )
                .await
                .is_err(),
            "different semantic request is refused"
        );
        let rows = store.account_add_receipts().await.expect("read committed");
        let request: serde_json::Value =
            serde_json::from_str(&rows[0].request_json).expect("request");
        assert_eq!(request["physical_alias"], target);
        assert!(
            request.get("source").is_none(),
            "committed interactive writes remain interactive for the previous reader"
        );
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn a23_historical_committed_coordinates_are_normalized_for_the_previous_reader() {
    for source in [None, Some("codex")] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        a18_commit_oauth_receipt(
            &store,
            "a23-historical",
            "x",
            a18_descriptor("y", OPENAI_OAUTH_PROVIDER_NAME, "user/workspace"),
            source,
        )
        .await;
        // Recreate an actual historical request after the new finalizer, retaining
        // its original command request in the additive recovery field.
        let database =
            rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("database");
        let old = if let Some(source) = source {
            serde_json::json!({"source":source,"alias":"x","provider":OPENAI_OAUTH_PROVIDER_NAME})
        } else {
            serde_json::json!({"provider":OPENAI_OAUTH_PROVIDER_NAME,"physical_alias":"x","display_alias":"x","auth_method":"oauth"})
        };
        database
            .execute(
                "UPDATE command_receipts SET request_json = ?1 WHERE command_id = 'a23-historical'",
                [old.to_string()],
            )
            .expect("historical fixture");
        let rows = store.account_add_receipts().await.expect("normalize");
        let identity: OAuthReceiptIdentity =
            serde_json::from_str(&rows[0].request_json).expect("identity");
        assert_eq!(identity.alias(), "y");
        assert_eq!(
            matches!(identity, OAuthReceiptIdentity::Import(_)),
            source.is_some(),
            "normalization preserves ownership"
        );
        assert_eq!(rows[0].final_revision, Some(1));
        store.close().await.expect("close");
    }
}

/// Writes synthetic profiles through the actual account actor. The paired real
/// daemon check optionally retains these fixtures in its private scratch root.
#[tokio::test]
async fn a23_same_schema_profiles_cover_identity_lifecycle_and_pending_writes() {
    let temporary = test_store_dir();
    let root = std::env::var_os("HAIDER_A23_PROFILE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_path_buf());
    std::fs::create_dir_all(&root).expect("fixture root");
    let mut manifest = Vec::new();
    for case in [
        "ordinary",
        "aa",
        "aba",
        "removed",
        "openai",
        "explicit",
        "historical",
        "readded",
        "retarget",
        "missing-y",
        "imported-x",
        "pending-retarget",
        "pending-shared-value",
        "pending-email-only",
        "pending-claim",
    ] {
        let directory = root.join(case);
        std::fs::create_dir(&directory).expect("new fixture");
        let store = open_store(&directory).await;
        let vault = Arc::new(MemoryVault::new());
        let (mut actor, snapshot, _) = start_oauth_import_test_actor(
            &store,
            Arc::clone(&vault),
            HashSet::new(),
            RefreshFenceRegistry::default(),
        );
        let (sink, mut frames) = channel_sink();
        let provider = if case == "openai" || case == "imported-x" {
            OPENAI_OAUTH_PROVIDER_NAME
        } else {
            ANTHROPIC_OAUTH_PROVIDER_NAME
        };
        let sequence: Vec<(&str, &str)> = match case {
            "ordinary" | "pending-claim" => vec![("a", "work"), ("b", "other")],
            "aba" => vec![("a", "work"), ("b", "other"), ("a", "requested")],
            "retarget"
            | "missing-y"
            | "imported-x"
            | "pending-retarget"
            | "pending-shared-value"
            | "pending-email-only" => {
                vec![("a", "work"), ("b", "other"), ("b", "work")]
            }
            "explicit" => vec![("a", "named-account"), ("a", "explicit-request")],
            _ => vec![("a", "work"), ("a", "requested")],
        };
        for (index, (who, requested)) in sequence.iter().enumerate() {
            let command = format!("a23-{case}-{index}");
            let account_id = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                format!("user:1:{who};workspace:4:team")
            } else {
                format!("account={who};organization=team")
            };
            let value: &[u8] = if matches!(case, "pending-shared-value" | "pending-email-only") {
                b"synthetic-shared-profile"
            } else {
                command.as_bytes()
            };
            let bundle = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                openai_import_test_bundle(value, b"synthetic-refresh", 1).with_account_identity(
                    stable_test_identity("same@example.test", Some(&account_id)),
                )
            } else {
                claude_relogin_bundle(value, &account_id, u64::MAX - 1).with_account_identity(
                    stable_test_identity("same@example.test", Some(&account_id)),
                )
            };
            let bundle = if case == "pending-email-only" {
                bundle.with_account_identity(stable_test_identity(
                    &format!("{who}@example.test"),
                    None,
                ))
            } else {
                bundle
            };
            actor
                .commands()
                .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                    command_id: command.clone(),
                    provider: provider.into(),
                    display_alias: (*requested).into(),
                    claim: Some(OAuthReadyClaim::for_account_test(
                        provider, requested, bundle,
                    )),
                    route: LoginRoute {
                        request_id: RequestId::new(&command),
                        sink: Arc::clone(&sink),
                    },
                })))
                .await
                .expect("sign-in command");
            let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                .await
                .expect("sign-in deadline")
                .expect("sign-in response");
            assert!(
                matches!(
                    frame,
                    WireFrame::Response {
                        body: ResponseBody::AccountAdd { .. },
                        ..
                    }
                ),
                "{case}: {frame:?}"
            );
            if case == "imported-x" && index == 0 {
                let imported = snapshot.lock().expect("snapshot")[0].clone();
                a18_commit_oauth_receipt(
                    &store,
                    "a23-import-owner",
                    "work",
                    imported,
                    Some("codex"),
                )
                .await;
            }
        }
        if case == "removed" || case == "readded" {
            actor
                .commands()
                .send(AccountCommand::Remove(Box::new(RemoveAccountJob {
                    command_id: format!("a23-{case}-remove"),
                    alias: "work".into(),
                    expected_revision: None,
                    route: LoginRoute {
                        request_id: RequestId::new("remove"),
                        sink: Arc::clone(&sink),
                    },
                })))
                .await
                .expect("remove command");
            let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                .await
                .expect("remove deadline")
                .expect("remove response");
            assert!(
                matches!(
                    frame,
                    WireFrame::Response {
                        body: ResponseBody::AccountRemove { .. },
                        ..
                    }
                ),
                "{frame:?}"
            );
            if case == "readded" {
                let bundle = claude_relogin_bundle(
                    b"synthetic-readded",
                    "account=c;organization=team",
                    u64::MAX - 1,
                );
                actor
                    .commands()
                    .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                        command_id: "a23-readd".into(),
                        provider: provider.into(),
                        display_alias: "work".into(),
                        claim: Some(OAuthReadyClaim::for_account_test(provider, "work", bundle)),
                        route: LoginRoute {
                            request_id: RequestId::new("readd"),
                            sink: Arc::clone(&sink),
                        },
                    })))
                    .await
                    .expect("readd command");
                let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                    .await
                    .expect("readd deadline")
                    .expect("readd response");
                assert!(
                    matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::AccountAdd { .. },
                            ..
                        }
                    ),
                    "{frame:?}"
                );
            }
        }
        actor.shutdown().await;
        let mut expected = snapshot.lock().expect("snapshot").clone();
        if case == "missing-y" {
            // Model a valid earlier projection, with X still selected. Startup
            // restores the committed Y without taking X's saved active slot.
            for row in &mut expected {
                row.active = row.alias.as_str() == "work";
            }
        }
        assert_eq!(
            expected.len(),
            match case {
                "removed" => 0,
                "ordinary"
                | "aba"
                | "retarget"
                | "missing-y"
                | "imported-x"
                | "pending-retarget"
                | "pending-shared-value"
                | "pending-email-only"
                | "pending-claim" => 2,
                _ => 1,
            }
        );
        if case == "historical" {
            let database =
                rusqlite::Connection::open(directory.join("store.sqlite")).expect("database");
            let request = OAuthAddIdentity {
                provider: provider.into(),
                display_alias: "requested".into(),
                physical_alias: "requested".into(),
                auth_method: "oauth".into(),
                recovery_target: None,
            }
            .canonical_json()
            .expect("historical coordinates");
            database.execute("UPDATE command_receipts SET request_json = ?1, recovery_json = NULL WHERE command_id = 'a23-historical-1'", [request]).expect("historical fixture");
        }
        if case == "pending-claim" {
            let identity = OAuthAddIdentity {
                provider: provider.into(),
                physical_alias: "work".into(),
                display_alias: "work".into(),
                auth_method: "oauth".into(),
                recovery_target: None,
            };
            let request = identity.canonical_json().expect("fresh claim coordinates");
            store
                .account_add_claim_receipt(
                    "a23-interrupted".into(),
                    blake3::hash(request.as_bytes()).to_hex().to_string(),
                    request,
                )
                .await
                .expect("fresh claim before target selection or staging");
        }
        if matches!(
            case,
            "pending-retarget" | "pending-shared-value" | "pending-email-only"
        ) {
            v2_claim_pending_add(&store, "a23-interrupted", "work", &directory).await;
            store
                .prepare_account_add_target("a23-interrupted".into(), "other".into())
                .await
                .expect("pending target");
            let bundle = vault
                .resolve(&CredentialAlias::new("other"))
                .expect("saved Y");
            let bundle = haider_accounts::OAuthTokenBundleV1::decode(bundle.expose_secret())
                .expect("synthetic bundle");
            put_oauth_staging(
                Arc::clone(&vault) as Arc<dyn Vault>,
                &oauth_staging_alias("a23-interrupted"),
                &bundle,
            )
            .await
            .expect("staged Y");
        }
        store.close().await.expect("close fixture");
        let written = expected
            .iter()
            .filter(|row| case != "missing-y" || row.alias.as_str() != "other")
            .cloned()
            .collect::<Vec<_>>();
        std::fs::write(
            directory.join("accounts.json"),
            serde_json::to_vec(&written).expect("rows"),
        )
        .expect("write account projection");
        let persisted = AccountStore::new(haider_accounts::JsonFileStore::new(&directory))
            .unwrap_or_else(|error| {
                panic!("{case}: constructed account projection must load: {error:?}")
            });
        assert_eq!(persisted.list(), written.as_slice());
        let file_vault = haider_accounts::FileVault::new(directory.join("vault"));
        for alias in vault.list().expect("synthetic slots") {
            let secret = vault.resolve(&alias).expect("synthetic slot");
            file_vault
                .put(&alias, secret.expose_secret())
                .expect("write synthetic slot");
        }
        manifest.push(serde_json::json!({"case":case,"expected":expected,"candidate_first":case=="historical","pending":matches!(case,"pending-retarget"|"pending-shared-value"|"pending-email-only"|"pending-claim"),"unwritten":case=="pending-claim","fixture":"actual actor sign-ins; historical, missing projection and pending boundaries are explicitly named fixtures"}));
    }
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).expect("manifest"),
    )
    .expect("write manifest");
}

#[tokio::test]
async fn a23_interrupted_target_publication_requires_the_command_owned_stage() {
    for boundary in ["prepared", "staged", "written", "missing-projection"] {
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let vault = Arc::new(MemoryVault::new());
        let mut accounts = memory_accounts();
        let x = claude_relogin_bundle(b"synthetic-x", "account=a;organization=team", u64::MAX - 1);
        let old_y = claude_relogin_bundle(
            b"synthetic-y-old",
            "account=b;organization=team",
            u64::MAX - 1,
        );
        let new_y = claude_relogin_bundle(
            b"synthetic-y-new",
            "account=b;organization=team",
            u64::MAX - 1,
        );
        v2_seed_claude_row(
            &mut accounts,
            &vault,
            "work",
            &x,
            CredentialStatus::Revoked,
            false,
        );
        v2_seed_claude_row(
            &mut accounts,
            &vault,
            "other",
            &old_y,
            CredentialStatus::Expired,
            true,
        );
        v2_claim_pending_add(&store, "a23-boundary", "work", dir.path()).await;
        store
            .prepare_account_add_target("a23-boundary".into(), "other".into())
            .await
            .expect("publish target");
        if boundary != "prepared" {
            put_oauth_staging(
                Arc::clone(&vault) as Arc<dyn Vault>,
                &oauth_staging_alias("a23-boundary"),
                &new_y,
            )
            .await
            .expect("stage");
        }
        if boundary == "written" || boundary == "missing-projection" {
            vault
                .put(
                    &CredentialAlias::new("other"),
                    &new_y.encode().expect("encode"),
                )
                .expect("durable Y");
        }
        if boundary == "missing-projection" {
            accounts
                .remove(&CredentialAlias::new("other"))
                .expect("missing projection fixture");
        }
        reconcile_oauth_add_receipts(
            &store,
            &mut accounts,
            &VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
        )
        .await
        .expect("restart");
        let completed = boundary == "written" || boundary == "missing-projection";
        let rows = store.account_add_receipts().await.expect("receipts");
        assert_eq!(
            rows[0].state,
            if completed { "committed" } else { "pending" },
            "{boundary}"
        );
        let (mut actor, snapshot, _) = v2_actor_with(&store, accounts, Arc::clone(&vault));
        let (sink, mut frames) = channel_sink();
        if !completed {
            actor
                .commands()
                .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                    command_id: "a23-boundary".into(),
                    provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
                    display_alias: "work".into(),
                    claim: None,
                    route: LoginRoute {
                        request_id: RequestId::new("resume"),
                        sink: Arc::clone(&sink),
                    },
                })))
                .await
                .expect("resume");
            let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                .await
                .expect("resume deadline")
                .expect("response");
            if boundary == "prepared" {
                assert!(
                    !matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::AccountAdd { .. },
                            ..
                        }
                    ),
                    "no stage cannot acknowledge untouched X or Y: {frame:?}"
                );
                actor
                    .commands()
                    .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                        command_id: "a23-boundary".into(),
                        provider: ANTHROPIC_OAUTH_PROVIDER_NAME.into(),
                        display_alias: "work".into(),
                        claim: Some(OAuthReadyClaim::for_account_test(
                            ANTHROPIC_OAUTH_PROVIDER_NAME,
                            "work",
                            new_y,
                        )),
                        route: LoginRoute {
                            request_id: RequestId::new("fresh-flow"),
                            sink: Arc::clone(&sink),
                        },
                    })))
                    .await
                    .expect("fresh flow");
                let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                    .await
                    .expect("fresh deadline")
                    .expect("fresh response");
                assert!(
                    matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::AccountAdd { .. },
                            ..
                        }
                    ),
                    "{frame:?}"
                );
            } else {
                assert!(
                    matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::AccountAdd { .. },
                            ..
                        }
                    ),
                    "{frame:?}"
                );
            }
        }
        actor.shutdown().await;
        let rows = store.account_add_receipts().await.expect("final receipt");
        assert_eq!(rows[0].state, "committed");
        let response: AccountAddReceiptResponse =
            serde_json::from_str(rows[0].response_json.as_deref().expect("response"))
                .expect("decode");
        assert_eq!(response.descriptor.alias.as_str(), "other");
        assert_eq!(snapshot.lock().expect("snapshot").len(), 2);
        assert!(
            snapshot
                .lock()
                .expect("snapshot")
                .iter()
                .any(|row| row.alias.as_str() == "other" && row.status == CredentialStatus::Ok),
            "the durable bundle repairs Y's old health projection at {boundary}"
        );
        assert!(
            vault
                .resolve(&CredentialAlias::new("work"))
                .expect("X")
                .expose_secret()
                == x.encode().expect("X encoding").as_slice(),
            "X is untouched at {boundary}"
        );
        assert!(
            vault.resolve(&oauth_staging_alias("a23-boundary")).is_err(),
            "stage cleanup at {boundary}"
        );
        store.close().await.expect("close");
    }
}

#[tokio::test]
async fn a23_staged_recovery_proves_the_saved_target_when_values_match() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for published in [false, true] {
            for written in [false, true] {
                for shared_value in [false, true] {
                    a23_check_staged_recovery_values(
                        provider,
                        A23RecoveryCase {
                            published,
                            written,
                            shared_value,
                            stable_identity: true,
                            ..A23RecoveryCase::default()
                        },
                    )
                    .await;
                    if published {
                        a23_check_staged_recovery_values(
                            provider,
                            A23RecoveryCase {
                                published,
                                written,
                                shared_value,
                                stable_identity: true,
                                same_identity: true,
                                ..A23RecoveryCase::default()
                            },
                        )
                        .await;
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a23_legacy_staged_recovery_proves_the_saved_email_only_account() {
    for shared_email in [false, true] {
        for published in [false, true] {
            for written in [false, true] {
                for shared_value in [false, true] {
                    a23_check_staged_recovery_values(
                        ANTHROPIC_OAUTH_PROVIDER_NAME,
                        A23RecoveryCase {
                            published,
                            written,
                            shared_value,
                            shared_email,
                            ..A23RecoveryCase::default()
                        },
                    )
                    .await;
                    if published {
                        a23_check_staged_recovery_values(
                            ANTHROPIC_OAUTH_PROVIDER_NAME,
                            A23RecoveryCase {
                                published,
                                written,
                                shared_value,
                                shared_email,
                                same_identity: true,
                                ..A23RecoveryCase::default()
                            },
                        )
                        .await;
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a23_recovery_keeps_a_published_target_when_the_account_list_changes() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for written in [false, true] {
            a23_check_staged_recovery_values(
                provider,
                A23RecoveryCase {
                    published: true,
                    written,
                    shared_value: true,
                    same_identity: true,
                    stable_identity: true,
                    reused_target: true,
                    ..A23RecoveryCase::default()
                },
            )
            .await;
        }
    }
}

#[tokio::test]
async fn a23_recovery_leaves_a_reserved_saved_target_pending() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for published in [false, true] {
            for written in [false, true] {
                a23_check_staged_recovery_values(
                    provider,
                    A23RecoveryCase {
                        published,
                        written,
                        stable_identity: true,
                        reserved_target: true,
                        ..A23RecoveryCase::default()
                    },
                )
                .await;
            }
        }
    }
}

#[tokio::test]
async fn a23_legacy_recovery_publishes_the_saved_target_before_finalization() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        a23_check_staged_recovery_values(
            provider,
            A23RecoveryCase {
                written: true,
                same_identity: true,
                stable_identity: true,
                reused_target: true,
                fail_finalization: true,
                ..A23RecoveryCase::default()
            },
        )
        .await;
    }
}

#[derive(Default)]
struct A23RecoveryCase {
    published: bool,
    written: bool,
    shared_value: bool,
    same_identity: bool,
    stable_identity: bool,
    shared_email: bool,
    reused_target: bool,
    reserved_target: bool,
    fail_finalization: bool,
}

async fn a23_check_staged_recovery_values(provider: &str, case: A23RecoveryCase) {
    let A23RecoveryCase {
        published,
        written,
        shared_value,
        same_identity,
        stable_identity,
        shared_email,
        reused_target,
        reserved_target,
        fail_finalization,
    } = case;
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let vault = Arc::new(MemoryVault::new());
    let mut accounts = memory_accounts();
    let bundle = |who: &str, value: &[u8]| {
        let bundle = if provider == OPENAI_OAUTH_PROVIDER_NAME {
            openai_import_test_bundle(value, b"synthetic-refresh", 1).with_account_identity(
                stable_test_identity(
                    "same@example.test",
                    Some(&format!("user:1:{who};workspace:4:team")),
                ),
            )
        } else {
            claude_relogin_bundle(
                value,
                &format!("account={who};organization=team"),
                u64::MAX - 1,
            )
        };
        if stable_identity {
            bundle
        } else {
            let email = if shared_email {
                "same@example.test".to_owned()
            } else {
                format!("{who}@example.test")
            };
            bundle.with_account_identity(stable_test_identity(&email, None))
        }
    };
    let x = bundle(
        if same_identity { "b" } else { "a" },
        if shared_value {
            b"synthetic-new"
        } else {
            b"synthetic-x"
        },
    );
    let old_y = bundle(if reused_target { "c" } else { "b" }, b"synthetic-prior");
    let new_y = bundle("b", b"synthetic-new");
    for (name, value, status, active) in [
        ("alpha", &x, CredentialStatus::Revoked, false),
        ("zulu", &old_y, CredentialStatus::Expired, true),
    ] {
        let alias = CredentialAlias::new(name);
        vault
            .put(&alias, &value.encode().expect("encode fixture"))
            .expect("seed fixture");
        let mut descriptor = oauth_descriptor_for(provider, &alias, value, active);
        descriptor.status = status;
        accounts.add(descriptor).expect("seed account");
    }
    let identity = OAuthAddIdentity {
        provider: provider.into(),
        physical_alias: "alpha".into(),
        display_alias: "alpha".into(),
        auth_method: "oauth".into(),
        recovery_target: None,
    };
    let request = identity.canonical_json().expect("coordinates");
    store
        .account_add_claim_receipt(
            "a23-equal-value".into(),
            blake3::hash(request.as_bytes()).to_hex().to_string(),
            request,
        )
        .await
        .expect("claim");
    if !published {
        // This matrix includes receipts written before target publication.
        let database = rusqlite::Connection::open(dir.path().join("store.sqlite"))
            .expect("historical fixture database");
        database.execute(
            "UPDATE command_receipts SET request_json = ?1, recovery_json = NULL WHERE command_id = 'a23-equal-value'",
            [identity.canonical_json().expect("historical coordinates")],
        ).expect("historical pending coordinates");
    }
    if published {
        store
            .prepare_account_add_target("a23-equal-value".into(), "zulu".into())
            .await
            .expect("publish target");
    }
    put_oauth_staging(
        Arc::clone(&vault) as Arc<dyn Vault>,
        &oauth_staging_alias("a23-equal-value"),
        &new_y,
    )
    .await
    .expect("stage target");
    if written {
        vault
            .put(
                &CredentialAlias::new("zulu"),
                &new_y.encode().expect("encode target"),
            )
            .expect("write target");
    }
    if fail_finalization {
        let database =
            rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("fixture database");
        database.execute_batch("CREATE TRIGGER a23_pause_finalization BEFORE UPDATE OF state ON command_receipts WHEN NEW.command_id = 'a23-equal-value' AND NEW.state = 'committed' BEGIN SELECT RAISE(ABORT, 'synthetic finalization pause'); END;").expect("pause only finalization after target publication");
    }
    let recovered = if reserved_target {
        let rows = store
            .account_add_receipts()
            .await
            .expect("pending receipts");
        reconcile_oauth_add_receipts_from(
            &store,
            &mut accounts,
            &VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
            &rows,
            &HashMap::new(),
            &HashSet::from(["zulu".to_owned()]),
        )
        .await
    } else {
        reconcile_oauth_add_receipts(
            &store,
            &mut accounts,
            &VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
        )
        .await
    };
    if fail_finalization {
        assert!(
            recovered.is_err(),
            "the synthetic finalization pause must run"
        );
    } else {
        recovered.expect("recover");
    }
    let committed = written && !reserved_target && !fail_finalization;
    let rows = store.account_add_receipts().await.expect("receipts");
    assert_eq!(
        rows[0].state,
        if committed { "committed" } else { "pending" },
        "recovery must prove Y was written: {provider}/{published}/{written}/{shared_value}/{same_identity}/{stable_identity}/{shared_email}/{reused_target}/{reserved_target}",
    );
    if (published && !committed) || fail_finalization {
        let identity: OAuthAddIdentity =
            serde_json::from_str(&rows[0].request_json).expect("pending target");
        assert_eq!(
            identity.recovery_target.as_deref(),
            Some("zulu"),
            "startup must retain the published or already saved target"
        );
    }
    if committed {
        let response: AccountAddReceiptResponse =
            serde_json::from_str(rows[0].response_json.as_deref().expect("response"))
                .expect("decode response");
        assert_eq!(
            response.descriptor.alias.as_str(),
            "zulu",
            "the saved coordinate belongs to Y"
        );
    }
    assert_eq!(
        accounts
            .get(&CredentialAlias::new("alpha"))
            .expect("X")
            .status,
        CredentialStatus::Revoked,
        "recovery must not change X's health"
    );
    assert!(
        vault
            .resolve(&CredentialAlias::new("alpha"))
            .expect("X bundle")
            .expose_secret()
            == x.encode().expect("X encoding").as_slice(),
        "recovery must leave X's saved sign-in unchanged"
    );
    if reserved_target {
        assert_eq!(
            accounts
                .get(&CredentialAlias::new("zulu"))
                .expect("reserved Y")
                .status,
            CredentialStatus::Expired,
            "recovery must leave the reserved target unchanged"
        );
    }
    assert_eq!(accounts.list().len(), 2, "saved aliases stay separate");
    assert_eq!(
        vault
            .resolve(&oauth_staging_alias("a23-equal-value"))
            .is_ok(),
        !committed,
        "only a completed target write consumes the stage"
    );
    store.close().await.expect("close");
}

#[tokio::test]
async fn a23_fresh_interactive_claim_is_safe_before_target_selection() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for alias in ["work".to_owned(), "a".repeat(58)] {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let identity = OAuthAddIdentity {
                provider: provider.into(),
                physical_alias: alias.clone(),
                display_alias: alias.clone(),
                auth_method: "oauth".into(),
                recovery_target: None,
            };
            let request = identity.canonical_json().expect("coordinates");
            let digest = blake3::hash(request.as_bytes()).to_hex().to_string();
            store
                .account_add_claim_receipt("a23-fresh".into(), digest.clone(), request.clone())
                .await
                .expect("claim");
            let rows = store.account_add_receipts().await.expect("receipt");
            let saved: serde_json::Value =
                serde_json::from_str(&rows[0].request_json).expect("saved coordinates");
            assert!(
                saved["physical_alias"]
                    .as_str()
                    .expect("old-reader coordinate")
                    .starts_with("__oauth_pending_"),
                "a fresh claim must remain pending for the previous reader before alias selection"
            );
            assert_eq!(saved["recovery_target"].as_str(), Some(alias.as_str()));
            assert!(matches!(
                store
                    .account_add_claim_receipt("a23-fresh".into(), digest, request)
                    .await
                    .expect("same semantic retry"),
                AccountAddClaim::ResumePending
            ));
            store.close().await.expect("close");
        }
        let dir = test_store_dir();
        let store = open_store(dir.path()).await;
        let request =
            serde_json::json!({"source":"synthetic-import", "alias":"work", "provider":provider})
                .to_string();
        let digest = blake3::hash(request.as_bytes()).to_hex().to_string();
        store
            .account_add_claim_receipt("a23-import-control".into(), digest, request.clone())
            .await
            .expect("import claim");
        assert_eq!(
            store.account_add_receipts().await.expect("import receipt")[0].request_json,
            request,
            "source-bound imports retain their existing recovery coordinates"
        );
        store.close().await.expect("close");
    }
}

struct SavedOAuthWritePause {
    inner: MemoryVault,
    target: CredentialAlias,
}

impl Vault for SavedOAuthWritePause {
    fn put(&self, alias: &CredentialAlias, secret: &[u8]) -> haider_accounts::AccountsResult<()> {
        if alias == &self.target {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "synthetic saved-write pause",
                true,
            ));
        }
        self.inner.put(alias, secret)
    }
    fn resolve(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<SecretHandle> {
        self.inner.resolve(alias)
    }
    fn delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
        self.inner.delete(alias)
    }
    fn list(&self) -> haider_accounts::AccountsResult<Vec<CredentialAlias>> {
        self.inner.list()
    }
}

#[tokio::test]
async fn a23_every_interactive_write_stages_its_final_generation() {
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for retarget in [false, true] {
            let dir = test_store_dir();
            let store = open_store(dir.path()).await;
            let target = CredentialAlias::new(if retarget { "other" } else { "work" });
            let vault = Arc::new(SavedOAuthWritePause {
                inner: MemoryVault::new(),
                target: target.clone(),
            });
            let mut accounts = memory_accounts();
            let bundle = |who: &str, value: &[u8]| {
                if provider == OPENAI_OAUTH_PROVIDER_NAME {
                    openai_import_test_bundle(value, b"synthetic-refresh", 1).with_account_identity(
                        stable_test_identity(
                            "same@example.test",
                            Some(&format!("user:1:{who};workspace:4:team")),
                        ),
                    )
                } else {
                    claude_relogin_bundle(
                        value,
                        &format!("account={who};organization=team"),
                        u64::MAX - 1,
                    )
                }
            };
            let mut previous = bundle("b", b"synthetic-prior");
            previous.generation = 7;
            vault
                .inner
                .put(&target, &previous.encode().expect("seed target"))
                .expect("target fixture");
            accounts
                .add(oauth_descriptor_for(provider, &target, &previous, true))
                .expect("target row");
            if retarget {
                let alias = CredentialAlias::new("work");
                let original = bundle("a", b"synthetic-original");
                vault
                    .inner
                    .put(&alias, &original.encode().expect("seed X"))
                    .expect("X fixture");
                accounts
                    .add(oauth_descriptor_for(provider, &alias, &original, false))
                    .expect("X row");
            }
            let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
            let mut actor = start_account_actor(AccountActorConfig {
                store: store.clone(),
                accounts,
                vault: vault.clone() as Arc<dyn Vault>,
                validator: Arc::new(ProviderCredentialValidator),
                snapshot,
                management: None,
                device_discovery: DeviceDiscoverySnapshot::new(true),
                profile_id: "a23-stage-final-generation".into(),
                default_model: "unused".into(),
                providers: test_provider_registry(),
                provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                reserved_aliases: HashSet::new(),
                refresh_fences: RefreshFenceRegistry::default(),
                source_registry: empty_source_registry(),
                source_snapshot: empty_source_snapshot(),
            });
            let (sink, mut frames) = channel_sink();
            actor
                .commands()
                .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                    command_id: "a23-write-pause".into(),
                    provider: provider.into(),
                    display_alias: "work".into(),
                    claim: Some(OAuthReadyClaim::for_account_test(
                        provider,
                        "work",
                        bundle("b", b"synthetic-new"),
                    )),
                    route: LoginRoute {
                        request_id: RequestId::new("write-pause"),
                        sink,
                    },
                })))
                .await
                .expect("send sign-in");
            let response = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                .await
                .expect("response deadline")
                .expect("response");
            actor.shutdown().await;
            assert!(
                matches!(
                    response,
                    WireFrame::Response {
                        body: ResponseBody::Error { .. },
                        ..
                    }
                ),
                "the saved-write pause must run"
            );
            let stage = vault
                .resolve(&oauth_staging_alias("a23-write-pause"))
                .expect(
                    "every interactive write retains its command-owned stage before persistence",
                );
            let stage = haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(
                stage.expose_secret(),
            ))
            .expect("staged bundle");
            assert_eq!(
                stage.generation, 8,
                "the stage contains the generation that will be written"
            );
            let saved = vault.resolve(&target).expect("original saved bundle");
            let saved = haider_accounts::OAuthTokenBundleV1::decode(saved.expose_secret())
                .expect("original bundle");
            assert_eq!(
                saved.generation, 7,
                "failed persistence leaves the saved generation unchanged"
            );
            assert_eq!(
                store.account_add_receipts().await.expect("pending receipt")[0].state,
                "pending"
            );
            store.close().await.expect("close");
        }
    }
}

#[tokio::test]
async fn a25_saved_generation_is_not_a_completed_staged_write() {
    let mut observations = Vec::new();
    let temporary_root = tempfile::tempdir().expect("fixture root");
    let root = std::env::var_os("HAIDER_A25_PROFILE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary_root.path().to_owned());
    for provider in [ANTHROPIC_OAUTH_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME] {
        for retarget in [false, true] {
            for completed_write in [false, true] {
                let dir = test_store_dir();
                let store = open_store(dir.path()).await;
                let target = CredentialAlias::new(if retarget { "other" } else { "work" });
                let vault = Arc::new(SavedOAuthWritePause {
                    inner: MemoryVault::new(),
                    target: target.clone(),
                });
                let mut accounts = memory_accounts();
                let bundle = |who: &str, value: &[u8]| {
                    if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        openai_import_test_bundle(value, b"synthetic-refresh", 1)
                            .with_account_identity(stable_test_identity(
                                "same@example.test",
                                Some(&format!("user:1:{who};workspace:4:team")),
                            ))
                    } else {
                        claude_relogin_bundle(
                            value,
                            &format!("account={who};organization=team"),
                            u64::MAX - 1,
                        )
                    }
                };
                let prior = bundle("b", b"synthetic-new");
                let previous = haider_accounts::OAuthTokenBundleV1::new(
                    prior.provider_id.clone(),
                    prior.issuer.clone(),
                    prior.audience.clone(),
                    prior.resource.clone(),
                    prior.token_type.clone(),
                    Zeroizing::new(prior.access_token().to_vec()),
                    Some(Zeroizing::new(b"synthetic-previous-refresh".to_vec())),
                    prior.expires_at_unix_ms - 1,
                    prior.refresh_expires_at_unix_ms,
                    prior.granted_scopes.clone(),
                    prior.identity.clone(),
                    7,
                )
                .expect("older synthetic generation")
                .with_account_identity(prior.account_identity.expect("same stable identity"));
                vault
                    .inner
                    .put(&target, &previous.encode().expect("seed target"))
                    .expect("target fixture");
                accounts
                    .add(oauth_descriptor_for(provider, &target, &previous, true))
                    .expect("target row");
                if retarget {
                    let alias = CredentialAlias::new("work");
                    let original = bundle("a", b"synthetic-original");
                    vault
                        .inner
                        .put(&alias, &original.encode().expect("seed X"))
                        .expect("X fixture");
                    accounts
                        .add(oauth_descriptor_for(provider, &alias, &original, false))
                        .expect("X row");
                }
                let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
                let mut actor = start_account_actor(AccountActorConfig {
                    store: store.clone(),
                    accounts,
                    vault: vault.clone() as Arc<dyn Vault>,
                    validator: Arc::new(ProviderCredentialValidator),
                    snapshot: Arc::clone(&snapshot),
                    management: None,
                    device_discovery: DeviceDiscoverySnapshot::new(true),
                    profile_id: "a23-stage-final-generation".into(),
                    default_model: "unused".into(),
                    providers: test_provider_registry(),
                    provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                    reserved_aliases: HashSet::new(),
                    refresh_fences: RefreshFenceRegistry::default(),
                    source_registry: empty_source_registry(),
                    source_snapshot: empty_source_snapshot(),
                });
                let (sink, mut frames) = channel_sink();
                actor
                    .commands()
                    .send(AccountCommand::AddOAuth(Box::new(OAuthAddJob {
                        command_id: "a23-write-pause".into(),
                        provider: provider.into(),
                        display_alias: "work".into(),
                        claim: Some(OAuthReadyClaim::for_account_test(
                            provider,
                            "work",
                            bundle("b", b"synthetic-new"),
                        )),
                        route: LoginRoute {
                            request_id: RequestId::new("write-pause"),
                            sink,
                        },
                    })))
                    .await
                    .expect("send sign-in");
                let response =
                    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                        .await
                        .expect("response deadline")
                        .expect("response");
                actor.shutdown().await;
                assert!(
                    matches!(
                        response,
                        WireFrame::Response {
                            body: ResponseBody::Error { .. },
                            ..
                        }
                    ),
                    "the saved-write pause must run"
                );
                let stage = vault
                .resolve(&oauth_staging_alias("a23-write-pause"))
                .expect(
                    "every interactive write retains its command-owned stage before persistence",
                );
                let stage = haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(
                    stage.expose_secret(),
                ))
                .expect("staged bundle");
                assert_eq!(
                    stage.generation, 8,
                    "the stage contains the generation that will be written"
                );
                let saved = vault.resolve(&target).expect("original saved bundle");
                let saved = haider_accounts::OAuthTokenBundleV1::decode(saved.expose_secret())
                    .expect("original bundle");
                assert_eq!(
                    saved.generation, 7,
                    "failed persistence leaves the saved generation unchanged"
                );
                assert_eq!(
                    store.account_add_receipts().await.expect("pending receipt")[0].state,
                    "pending"
                );

                std::fs::create_dir_all(&root).expect("root");
                let case = format!(
                    "{provider}-{}-{}",
                    if retarget { "retarget" } else { "same-alias" },
                    if completed_write {
                        "written-control"
                    } else {
                        "write-paused"
                    }
                );
                if completed_write {
                    vault
                        .inner
                        .put(&target, &stage.encode().expect("completed bundle"))
                        .expect("completed write control");
                }
                let exported = root.join(&case);
                std::fs::create_dir_all(&exported).expect("fixture directory");
                let public_rows = snapshot.lock().expect("snapshot").clone();
                let db = rusqlite::Connection::open(dir.path().join("store.sqlite"))
                    .expect("synthetic db");
                db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                    .expect("checkpoint");
                std::fs::copy(
                    dir.path().join("store.sqlite"),
                    exported.join("store.sqlite"),
                )
                .expect("export db");
                std::fs::write(
                    exported.join("accounts.json"),
                    serde_json::to_vec(&public_rows).expect("rows"),
                )
                .expect("projection");
                let file_vault = haider_accounts::FileVault::new(exported.join("vault"));
                for alias in vault.list().expect("fake slots") {
                    let value = vault.resolve(&alias).expect("fake slot");
                    file_vault
                        .put(&alias, value.expose_secret())
                        .expect("copy fake slot");
                }
                let mut recovered = memory_accounts();
                for row in public_rows {
                    recovered.add(row).expect("recovery projection");
                }
                reconcile_oauth_add_receipts(
                    &store,
                    &mut recovered,
                    &VaultProvision::Available(Arc::clone(&vault) as Arc<dyn Vault>),
                )
                .await
                .expect("recovery");
                let state = store
                    .account_add_receipts()
                    .await
                    .expect("recovered receipt")[0]
                    .state
                    .clone();
                let stage_retained = vault
                    .resolve(&oauth_staging_alias("a23-write-pause"))
                    .is_ok();
                let saved_after = vault.resolve(&target).expect("saved after recovery");
                let saved_after =
                    haider_accounts::OAuthTokenBundleV1::decode(saved_after.expose_secret())
                        .expect("saved bundle");
                observations.push(serde_json::json!({"case":case,"state":state,"stage_retained":stage_retained,"saved_generation":saved_after.generation,"expected_stage_generation":stage.generation,"saved_refresh_matches_stage":saved_after.refresh_token()==stage.refresh_token(),"saved_expiry_matches_stage":saved_after.expires_at_unix_ms==stage.expires_at_unix_ms,"completed_write_control":completed_write,"pass":if completed_write { state=="committed" && !stage_retained && saved_after.generation==8 && saved_after.refresh_token()==stage.refresh_token() && saved_after.expires_at_unix_ms==stage.expires_at_unix_ms } else { state=="pending" && stage_retained && saved_after.generation==7 }}));
                std::fs::write(
                    root.join("consistency-results.json"),
                    serde_json::to_vec_pretty(&observations).expect("results"),
                )
                .expect("results file");
                store.close().await.expect("close");
            }
        }
    }
    assert!(
        observations.iter().all(|row| row["pass"] == true),
        "an uncompleted staged write must stay pending across recovery; see public consistency-results.json"
    );
}

#[test]
fn a25_unverified_identity_is_not_a_deduplication_key() {
    let provider = ANTHROPIC_OAUTH_PROVIDER_NAME;
    let saved = claude_relogin_bundle(
        b"synthetic-shared",
        "anthropic:1234567890abcdef",
        u64::MAX - 1,
    );
    let mut accounts = memory_accounts();
    let alias = CredentialAlias::new("first");
    accounts
        .add(oauth_descriptor_for(provider, &alias, &saved, true))
        .expect("existing unverified row");
    let requested = CredentialAlias::new("second");
    let incoming = claude_relogin_bundle(
        b"synthetic-shared",
        "anthropic:1234567890abcdef",
        u64::MAX - 1,
    );
    let actual = oauth_alias_for_identity(&accounts, provider, &requested, &incoming);
    assert_eq!(
        oauth_alias_for_identity(&accounts, provider, &alias, &incoming),
        alias,
        "explicit same-alias login is still allowed"
    );
    let principal =
        AccountPrincipal::new(provider, incoming.account_identity.as_ref()).expect("principal");
    assert!(principal.identity_unverified());
    assert_eq!(principal.stable_account_id(), None);
    assert_eq!(
        actual, requested,
        "an unverified synthetic identity cannot redirect a fresh alias to an existing row"
    );
}

/// Same-generation writes are not command identity: a failed attempt and a
/// later successful command can both allocate generation 8 from generation 7.
#[test]
fn a25_recovery_requires_every_staged_bundle_field() {
    for provider in [
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        OPENAI_OAUTH_PROVIDER_NAME,
        "other-oauth",
    ] {
        for stable in [false, true] {
            for published in [false, true] {
                for missing_projection in [false, true] {
                    let mut staged = if provider == OPENAI_OAUTH_PROVIDER_NAME {
                        openai_import_test_bundle(b"synthetic-access", b"synthetic-refresh", 8)
                            .with_account_identity(stable_test_identity(
                                "same@example.test",
                                Some("user:1:b;workspace:4:team"),
                            ))
                    } else {
                        claude_relogin_bundle(
                            b"synthetic-access",
                            "account=b;organization=team",
                            u64::MAX - 1,
                        )
                    };
                    staged.provider_id = provider.into();
                    staged.generation = 8;
                    if !stable {
                        staged.account_identity =
                            Some(stable_test_identity("same@example.test", None));
                    }
                    let encoded = staged.encode().expect("stage");
                    for field in [
                        "complete",
                        "refresh",
                        "access",
                        "generation",
                        "expiry",
                        "refresh-expiry",
                        "issuer",
                        "audience",
                        "resource",
                        "token-type",
                        "scopes",
                        "id-token",
                        "refresh-after",
                        "rejected-until",
                        "first-use",
                        "import-source",
                        "subject",
                        "display-identity",
                        "email",
                        "display-name",
                        "plan",
                        "identity-issuer",
                        "captured-at",
                        "verified",
                        "account-id",
                        "no-identity",
                    ] {
                        let mut saved =
                            haider_accounts::OAuthTokenBundleV1::decode(&encoded).expect("copy");
                        match field {
                            "refresh" | "access" => {
                                let mut replacement = haider_accounts::OAuthTokenBundleV1::new(
                                    saved.provider_id.clone(),
                                    saved.issuer.clone(),
                                    saved.audience.clone(),
                                    saved.resource.clone(),
                                    saved.token_type.clone(),
                                    Zeroizing::new(if field == "access" {
                                        b"other-access".to_vec()
                                    } else {
                                        saved.access_token().to_vec()
                                    }),
                                    Some(Zeroizing::new(if field == "refresh" {
                                        b"other-refresh".to_vec()
                                    } else {
                                        saved.refresh_token().expect("refresh").to_vec()
                                    })),
                                    saved.expires_at_unix_ms,
                                    saved.refresh_expires_at_unix_ms,
                                    saved.granted_scopes.clone(),
                                    saved.identity.clone(),
                                    saved.generation,
                                )
                                .expect("different tokens");
                                replacement.account_identity = saved.account_identity;
                                saved = replacement;
                            }
                            "generation" => saved.generation -= 1,
                            "expiry" => saved.expires_at_unix_ms -= 1,
                            "refresh-expiry" => {
                                saved.refresh_expires_at_unix_ms = Some(u64::MAX - 2)
                            }
                            "issuer" => saved.issuer.push_str("/other"),
                            "audience" => saved.audience.push_str("-other"),
                            "resource" => {
                                saved.resource = Some("https://example.test/resource".into())
                            }
                            "token-type" => saved.token_type = "bearer".into(),
                            "scopes" => saved.granted_scopes.push("other-scope".into()),
                            "id-token" => {
                                saved = saved
                                    .with_id_token(Zeroizing::new(b"synthetic-id-token".to_vec()))
                            }
                            "refresh-after" => saved.refresh_after_unix_ms = Some(123),
                            "rejected-until" => saved.refresh_rejected_until_unix_ms = Some(456),
                            "first-use" => saved = saved.with_refresh_on_first_use(),
                            "import-source" => {
                                saved = saved.with_import_source_access_fingerprint([42; 32])
                            }
                            "subject" => saved.identity.subject_hash.push_str("-other"),
                            "display-identity" => {
                                saved.identity.display_identity.push_str(" other")
                            }
                            "no-identity" => saved.account_identity = None,
                            "complete" => {}
                            _ => {
                                let identity = saved.account_identity.as_mut().expect("identity");
                                match field {
                                    "email" => identity.email = Some("new@example.test".into()),
                                    "display-name" => {
                                        identity.display_name = Some("New Name".into())
                                    }
                                    "plan" => identity.plan = Some("new-plan".into()),
                                    "identity-issuer" => {
                                        identity.issuer = Some("new-issuer".into())
                                    }
                                    "captured-at" => identity.captured_at += 1,
                                    "verified" => identity.verified = !identity.verified,
                                    "account-id" => {
                                        identity.account_id = Some("other-account".into())
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        }
                        let vault = MemoryVault::new();
                        let alias = CredentialAlias::new("work");
                        let mut accounts = memory_accounts();
                        if !missing_projection {
                            accounts
                                .add(oauth_descriptor_for(provider, &alias, &saved, true))
                                .expect("projection");
                        }
                        vault
                            .put(&alias, &saved.encode().expect("saved"))
                            .expect("persist");
                        // Includes both historical raw stages and timestamped stages.
                        if published {
                            let mut bytes = OAUTH_STAGE_MARKER.to_vec();
                            bytes.extend_from_slice(&0_u64.to_le_bytes());
                            bytes.extend_from_slice(&encoded);
                            vault
                                .put(&oauth_staging_alias("a25-fields"), &bytes)
                                .expect("stage");
                        } else {
                            vault
                                .put(&oauth_staging_alias("a25-fields"), &encoded)
                                .expect("historical stage");
                        }
                        let actual = staged_oauth_add_target(
                            &vault,
                            &accounts,
                            "a25-fields",
                            provider,
                            &alias,
                            published,
                        )
                        .expect("recover");
                        assert!(
                            matches!((&actual, field), (StagedOAuthAdd::Wrote(target), "complete") if target == &alias)
                                || (field != "complete"
                                    && matches!(actual, StagedOAuthAdd::NotYetWritten)),
                            "recovery must prove full write: {provider}/{stable}/{published}/{missing_projection}/{field}"
                        );
                        vault
                            .put(
                                &oauth_staging_alias("a25-fields"),
                                &saved.encode().expect("completed stage"),
                            )
                            .expect("complete exact variant");
                        assert!(
                            matches!(staged_oauth_add_target(&vault, &accounts, "a25-fields", provider, &alias, published).expect("completed variant"), StagedOAuthAdd::Wrote(target) if target == alias),
                            "a complete write of {field} is accepted"
                        );
                    }
                }
            }
        }
    }
    // A placeholder cannot identify another account, but its complete
    // command-owned write must still recover after explicit alias sign-in.
    let provider = ANTHROPIC_OAUTH_PROVIDER_NAME;
    let alias = CredentialAlias::new("unverified");
    let vault = MemoryVault::new();
    let mut accounts = memory_accounts();
    let mut bundle = claude_relogin_bundle(
        b"synthetic-access",
        "anthropic:0123456789abcdef",
        u64::MAX - 1,
    );
    bundle.generation = 8;
    accounts
        .add(oauth_descriptor_for(provider, &alias, &bundle, true))
        .expect("placeholder row");
    let encoded = bundle.encode().expect("complete placeholder bundle");
    vault
        .put(&alias, &encoded)
        .expect("completed placeholder write");
    vault
        .put(&oauth_staging_alias("a25-placeholder-write"), &encoded)
        .expect("placeholder stage");
    assert!(
        matches!(staged_oauth_add_target(&vault, &accounts, "a25-placeholder-write", provider, &alias, true).expect("completed placeholder recovery"), StagedOAuthAdd::Wrote(target) if target == alias)
    );
    bundle.refresh_after_unix_ms = Some(123);
    vault
        .put(
            &oauth_staging_alias("a25-placeholder-write"),
            &bundle.encode().expect("newer lifecycle"),
        )
        .expect("incomplete placeholder stage");
    assert!(matches!(
        staged_oauth_add_target(
            &vault,
            &accounts,
            "a25-placeholder-write",
            provider,
            &alias,
            true
        )
        .expect("incomplete placeholder recovery"),
        StagedOAuthAdd::NotYetWritten
    ));
}

#[test]
fn a25_placeholder_matching_never_redirects_requested_aliases() {
    let provider = ANTHROPIC_OAUTH_PROVIDER_NAME;
    for neighbor_count in [1, 2] {
        for email_bridge in [false, true] {
            for incoming_placeholder in [false, true] {
                let mut accounts = memory_accounts();
                for name in ["first", "second"].into_iter().take(neighbor_count) {
                    let identity = stable_test_identity(
                        "same@example.test",
                        if email_bridge && incoming_placeholder {
                            None
                        } else {
                            Some("anthropic:shared")
                        },
                    );
                    let saved = claude_relogin_bundle(b"synthetic-access", "unused", u64::MAX - 1)
                        .with_account_identity(identity);
                    accounts
                        .add(oauth_descriptor_for(
                            provider,
                            &CredentialAlias::new(name),
                            &saved,
                            name == "first",
                        ))
                        .expect("saved");
                }
                let incoming = claude_relogin_bundle(b"synthetic-access", "unused", u64::MAX - 1)
                    .with_account_identity(stable_test_identity(
                        "SAME@example.test",
                        if incoming_placeholder || !email_bridge {
                            Some("anthropic:shared")
                        } else {
                            None
                        },
                    ));
                for requested in ["first", "second", "fresh"] {
                    let requested = CredentialAlias::new(requested);
                    assert_eq!(
                        oauth_alias_for_identity(&accounts, provider, &requested, &incoming),
                        requested,
                        "placeholder policy is symmetric, including email bridges and existing aliases"
                    );
                }
            }
        }
    }
    for requested_id in ["anthropic:other", "account=other;organization=team"] {
        let mut accounts = memory_accounts();
        let requested = CredentialAlias::new("requested");
        let old = claude_relogin_bundle(b"synthetic-old", requested_id, u64::MAX - 1);
        let neighbor = claude_relogin_bundle(b"synthetic-shared", "anthropic:shared", u64::MAX - 1);
        accounts
            .add(oauth_descriptor_for(provider, &requested, &old, true))
            .expect("requested row");
        accounts
            .add(oauth_descriptor_for(
                provider,
                &CredentialAlias::new("neighbor"),
                &neighbor,
                false,
            ))
            .expect("unverified neighbor");
        assert_eq!(
            oauth_alias_for_identity(&accounts, provider, &requested, &neighbor),
            requested,
            "a matching unverified neighbor cannot redirect an existing requested row with another identity"
        );
    }
}

#[test]
fn explicit_discovery_attempt_keeps_its_original_inactive_owner() {
    let mut accounts = memory_accounts();
    for alias in ["A", "B"] {
        accounts
            .add(CredentialDescriptor {
                incarnation: 0,
                credential_digest: Some(format!("synthetic-{alias}")),
                alias: CredentialAlias::new(alias),
                provider: OPENAI_OAUTH_PROVIDER_NAME.into(),
                base_url: None,
                auth_method: AuthMethod::OAuth,
                identity: alias.into(),
                status: CredentialStatus::Ok,
                active: alias == "A",
                label: None,
                account_identity: None,
                created_at_ms: None,
            })
            .expect("account");
    }
    let providers = test_provider_registry();
    let a = catalog_producer_for_account(
        "profile",
        OPENAI_OAUTH_PROVIDER_NAME,
        accounts.get(&CredentialAlias::new("A")),
        &providers,
    )
    .expect("A producer");
    let b = catalog_producer_for_account(
        "profile",
        OPENAI_OAUTH_PROVIDER_NAME,
        accounts.get(&CredentialAlias::new("B")),
        &providers,
    )
    .expect("B producer");
    assert_ne!(a, b);
    assert!(refresh_completion_is_current(
        &a, "profile", &accounts, &providers
    ));
    assert!(
        refresh_completion_is_current(&b, "profile", &accounts, &providers),
        "an unchanged inactive account can serve its explicitly pinned request"
    );
    let retired = accounts
        .remove(&CredentialAlias::new("B"))
        .expect("remove inactive producer");
    assert!(!refresh_completion_is_current(
        &b, "profile", &accounts, &providers
    ));
    accounts.add(retired).expect("replace inactive producer");
    assert!(
        !refresh_completion_is_current(&b, "profile", &accounts, &providers),
        "reusing an alias cannot restore the captured incarnation"
    );
    assert!(!refresh_completion_is_current(
        &a,
        "different-profile",
        &accounts,
        &providers
    ));
}

/// Exercise the linked-source healing command itself, including its reply.
/// A successful reply must have no unfinished account lifecycle change.
#[tokio::test]
async fn lifecycle_linked_source_healing_completes_before_reply() {
    for (restore_status, automatic_retry) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let dir = test_store_dir();
        let root = dir.path().join("synthetic-codex");
        write_linked_codex_source(&root, "synthetic-account-A", "a@example.invalid");
        let mut registry = CredentialSourceRegistry::load(dir.path()).expect("source registry");
        registry
            .enroll(CredentialSourceKind::CodexHome, &root, None)
            .expect("enroll synthetic source");
        let mut accounts = memory_accounts();
        reconcile_credential_sources(&mut registry, &mut accounts).expect("initial source");
        let mut descriptor = accounts.list()[0].clone();
        if restore_status {
            accounts
                .set_status(
                    &descriptor.alias,
                    CredentialStatus::NeedsAttention {
                        reason: CredentialAttentionReason::SourceUnreadable,
                    },
                )
                .expect("seed status");
            descriptor = accounts.get(&descriptor.alias).expect("descriptor").clone();
        } else {
            write_linked_codex_source(&root, "synthetic-account-B", "b@example.invalid");
        }
        let store = open_store(dir.path()).await;
        let providers = test_provider_registry();
        let snapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
        let management = ManagementSnapshot::new(
            0,
            accounts.list().to_vec(),
            catalog_summaries(&accounts, &providers),
        );
        let (commands, receiver) = mpsc::channel(ACTOR_CAPACITY);
        let (stop, forced) = watch::channel(false);
        let publication_failure = automatic_retry.then(|| {
            let db = rusqlite::Connection::open(dir.path().join("store.sqlite")).expect("database");
            db.execute_batch("CREATE TRIGGER source_retry_publication BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic source publication failure'); END;").expect("publication obstacle");
            db
        });
        let (sink, mut frames) = channel_sink();
        let (completed, result) = tokio::sync::oneshot::channel();
        if automatic_retry {
            commands
                .send(AccountCommand::ReconcileSources)
                .await
                .expect("queue actual source scan");
            commands
                .send(AccountCommand::SourceList {
                    completed: LoginRoute {
                        request_id: haider_rpc::RequestId::new("first-scan"),
                        sink,
                    },
                })
                .await
                .expect("queue scan barrier");
        } else {
            commands
                .send(AccountCommand::BeginOAuthImportHeal {
                    descriptor: descriptor.clone(),
                    expected: OAuthRefreshFence {
                        fence_epoch: 0,
                        generation: 1,
                        issuer: "synthetic".into(),
                        audience: "synthetic".into(),
                        resource: None,
                        subject_hash: "synthetic".into(),
                    },
                    completed,
                })
                .await
                .expect("queue real healing command before actor starts");
            commands
                .send(AccountCommand::Shutdown)
                .await
                .expect("queue deterministic drain after healing");
        }
        let mut actor = spawn_account_actor(
            AccountActorConfig {
                store: store.clone(),
                accounts,
                vault: Arc::new(MemoryVault::new()),
                validator: Arc::new(ProviderCredentialValidator),
                snapshot,
                management: Some(management.clone()),
                device_discovery: DeviceDiscoverySnapshot::new(true),
                profile_id: "linked-healing".into(),
                default_model: "unused".into(),
                providers,
                provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                reserved_aliases: HashSet::new(),
                refresh_fences: RefreshFenceRegistry::default(),
                source_registry: Arc::new(StdMutex::new(registry)),
                source_snapshot: empty_source_snapshot(),
            },
            commands,
            receiver,
            stop,
            forced,
            None,
            Arc::new(ProductionProviderModelDiscoverer),
            Arc::new(crate::gcloud::GcloudCli),
            Arc::new(StubAccountClaudeNative::unavailable()),
        );
        if let Some(db) = publication_failure {
            let first = tokio::time::timeout(
                haider_platform::TEST_WAIT_TIMEOUT,
                super::catalog_ownership::response_for(&mut frames, "first-scan"),
            )
            .await
            .expect("first scan barrier");
            assert!(matches!(first, ResponseBody::AccountSourceList { .. }));
            assert!(
                !store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("failed scan pending")
                    .is_empty(),
                "the failed publication retains the lifecycle change"
            );
            db.execute_batch("DROP TRIGGER source_retry_publication;")
                .expect("remove obstacle");
            drop(db);
            let (sink, mut retry_frames) = channel_sink();
            actor
                .commands()
                .send(AccountCommand::ReconcileSources)
                .await
                .expect("actual retry scan");
            actor
                .commands()
                .send(AccountCommand::SourceList {
                    completed: LoginRoute {
                        request_id: haider_rpc::RequestId::new("retry-scan"),
                        sink,
                    },
                })
                .await
                .expect("retry barrier");
            let reply = tokio::time::timeout(
                haider_platform::TEST_WAIT_TIMEOUT,
                super::catalog_ownership::response_for(&mut retry_frames, "retry-scan"),
            )
            .await
            .expect("retry scan completed");
            assert!(matches!(reply, ResponseBody::AccountSourceList { .. }));
        } else {
            let healed = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, result)
                .await
                .expect("bounded healing")
                .expect("reply")
                .expect("successful heal");
            actor.shutdown().await;
            assert!(matches!(
                healed,
                OAuthImportHealResult::LiveOwnerStore { .. }
            ));
        }
        assert!(
            store
                .pending_account_lifecycle_changes()
                .await
                .expect("pending")
                .is_empty(),
            "healing must complete before replying"
        );
        let current = management
            .read()
            .expect("published")
            .descriptors
            .into_iter()
            .find(|row| row.alias == descriptor.alias)
            .expect("current descriptor");
        assert_eq!(current.status, CredentialStatus::Ok);
        if !restore_status {
            assert_ne!(current.incarnation, descriptor.incarnation);
        }
        if automatic_retry {
            let revision = management.read().expect("completed scan view").revision;
            let (sink, mut controls) = channel_sink();
            actor
                .commands()
                .send(AccountCommand::ReconcileSources)
                .await
                .expect("healthy source control");
            actor
                .commands()
                .send(AccountCommand::SourceList {
                    completed: LoginRoute {
                        request_id: haider_rpc::RequestId::new("control-scan"),
                        sink,
                    },
                })
                .await
                .expect("control barrier");
            let reply = tokio::time::timeout(
                haider_platform::TEST_WAIT_TIMEOUT,
                super::catalog_ownership::response_for(&mut controls, "control-scan"),
            )
            .await
            .expect("control scan completed");
            assert!(matches!(reply, ResponseBody::AccountSourceList { .. }));
            assert!(
                store
                    .pending_account_lifecycle_changes()
                    .await
                    .expect("healthy source control")
                    .is_empty()
            );
            assert_eq!(
                management.read().expect("control view").revision,
                revision,
                "an unchanged healthy scan does not publish another lifecycle change"
            );
        }
        if automatic_retry {
            actor.shutdown().await;
        }
        store.close().await.expect("close");
    }
}
