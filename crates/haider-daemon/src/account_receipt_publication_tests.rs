#![allow(clippy::expect_used)]
use super::accounts_tests::{
    TuningRecordingBuilder, channel_sink, empty_source_registry, empty_source_snapshot,
    enterprise_metadata, memory_accounts, open_store, test_provider_registry, test_store_dir,
};
use super::*;
use crate::worker::ProviderFactory as _;

struct ReceiptFaultVault {
    memory: MemoryVault,
    database: std::path::PathBuf,
    fail_receipt: bool,
    fault: StdMutex<Option<rusqlite::Connection>>,
}

impl Vault for ReceiptFaultVault {
    fn put(&self, alias: &CredentialAlias, value: &[u8]) -> haider_accounts::AccountsResult<()> {
        self.memory.put(alias, value)?;
        if self.fail_receipt {
            let fault = rusqlite::Connection::open(&self.database).expect("fixture database");
            // Lifecycle fences commit before descriptor/vault work. Fail only
            // the final receipt transaction, after those writes have succeeded.
            fault.execute_batch("CREATE TRIGGER IF NOT EXISTS fail_login_finalize BEFORE UPDATE OF management_revision ON profile_meta BEGIN SELECT RAISE(ABORT, 'synthetic login receipt finalization failure'); END;").expect("install real SQLite receipt failure");
            *self.fault.lock().expect("fixture fault") = Some(fault);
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

struct FixtureValidator;

#[async_trait::async_trait]
impl CredentialValidator for FixtureValidator {
    fn supports(&self, provider: &str) -> bool {
        provider == "anthropic"
    }

    async fn validate(
        &self,
        _provider: &str,
        _model: &str,
        _value: &[u8],
        _endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        Ok(ValidatedIdentity {
            identity: "synthetic replacement".into(),
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Resolution {
    Ordinary,
    Pinned,
    PriorFailure,
    QuotaResume,
}

/// A failed replacement retains the old publication until a resolver observes
/// the saved account. That older view cannot authorize a quota-health resume.
/// Both real SQLite receipt failure and committed/same-key controls are exercised.
#[tokio::test]
async fn receipt_publication_resolution_and_quota_resume_matrix() {
    for resolution in [
        Resolution::Ordinary,
        Resolution::Pinned,
        Resolution::PriorFailure,
        Resolution::QuotaResume,
    ] {
        for fail_receipt in [false, true] {
            for same_key in [false, true] {
                let dir = test_store_dir();
                let store = open_store(dir.path()).await;
                let alias = CredentialAlias::new("work");
                let mut accounts = memory_accounts();
                let value_a = b"SYNTHETIC_PUBLICATION_A";
                let value_b: &[u8] = if same_key {
                    value_a
                } else {
                    b"SYNTHETIC_PUBLICATION_B"
                };
                accounts
                    .add(CredentialDescriptor {
                        incarnation: 0,
                        credential_digest: Some(blake3::hash(value_a).to_hex().to_string()),
                        alias: alias.clone(),
                        provider: "anthropic".into(),
                        base_url: None,
                        auth_method: AuthMethod::ApiKey,
                        // Hold the descriptor identity fixed in the same-key
                        // control so its intake revision must still be checked.
                        identity: if same_key {
                            "synthetic replacement".into()
                        } else {
                            "synthetic original".into()
                        },
                        status: CredentialStatus::Ok,
                        active: true,
                        label: None,
                        account_identity: Some(api_key_identity("anthropic", value_a)),
                        created_at_ms: None,
                    })
                    .expect("save original");
                let prior = accounts.get(&alias).expect("original descriptor").clone();
                store
                    .login_claim_receipt(
                        "original".into(),
                        "original".into(),
                        serde_json::json!({"physical_alias":alias}).to_string(),
                    )
                    .await
                    .expect("claim original");
                store
                    .finalize_login_receipt(
                        "original".into(),
                        LoginReceiptResponse {
                            descriptor: prior.clone(),
                        },
                    )
                    .await
                    .expect("commit original");
                let prior_quota = resolved_quota_account(&store, &prior)
                    .await
                    .expect("original intake");
                let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(vec![prior.clone()]));
                let management = ManagementSnapshot::new(1, vec![prior.clone()], Vec::new());
                let vault = Arc::new(ReceiptFaultVault {
                    memory: MemoryVault::new(),
                    database: dir.path().join("store.sqlite"),
                    fail_receipt,
                    fault: StdMutex::new(None),
                });
                vault
                    .memory
                    .put(&alias, value_a)
                    .expect("seed fixture vault");
                let fences = RefreshFenceRegistry::default();
                let mut actor = start_account_actor(AccountActorConfig {
                    store: store.clone(),
                    accounts,
                    vault: vault.clone() as Arc<dyn Vault>,
                    validator: Arc::new(FixtureValidator),
                    snapshot: snapshot.clone(),
                    management: Some(management.clone()),
                    device_discovery: DeviceDiscoverySnapshot::new(false),
                    profile_id: "receipt-publication".into(),
                    default_model: "claude-test".into(),
                    providers: test_provider_registry(),
                    provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
                    reserved_aliases: HashSet::new(),
                    refresh_fences: fences.clone(),
                    source_registry: empty_source_registry(),
                    source_snapshot: empty_source_snapshot(),
                });
                let broker = CredentialBroker::new_with_fences(
                    vault.clone() as Arc<dyn Vault>,
                    OAuthProviderCatalog::default(),
                    snapshot.clone(),
                    actor.commands(),
                    fences,
                )
                .expect("fixture broker");
                let factory = AccountsProviderFactory::with_broker(
                    snapshot.clone(),
                    VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
                    TuningRecordingBuilder::new(),
                    broker.clone(),
                );
                let (sink, mut frames) = channel_sink();
                actor
                    .commands()
                    .send(AccountCommand::Login(Box::new(LoginJob {
                        command_id: "replacement".into(),
                        provider: "anthropic".into(),
                        display_alias: Some(alias.as_str().into()),
                        validation_model: Some("claude-test".into()),
                        replace_existing: true,
                        secret: Some(Zeroizing::new(value_b.to_vec())),
                        route: LoginRoute {
                            request_id: RequestId::new("replacement"),
                            sink,
                        },
                    })))
                    .await
                    .expect("send replacement");
                let frame = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, frames.recv())
                    .await
                    .expect("replacement response deadline")
                    .expect("replacement response");
                assert_eq!(
                    matches!(
                        frame,
                        WireFrame::Response {
                            body: ResponseBody::Error { .. },
                            ..
                        }
                    ),
                    fail_receipt
                );
                assert_eq!(
                    !store
                        .pending_account_lifecycle_changes()
                        .await
                        .expect("lifecycle rows")
                        .is_empty(),
                    fail_receipt && !same_key,
                    "changed intake stays pending; committed and same-key controls do not"
                );
                if fail_receipt {
                    vault
                        .fault
                        .lock()
                        .expect("fixture fault")
                        .take()
                        .expect("receipt failure was installed")
                        .execute_batch("DROP TRIGGER fail_login_finalize;")
                        .expect("release fixture receipt failure");
                    assert_eq!(snapshot.lock().expect("failed publication")[0], prior);
                    assert_eq!(management.read().expect("management").descriptors[0], prior);
                }
                assert!(store.profile_fault().is_none());
                let mut metadata = enterprise_metadata("anthropic", "claude-test");
                let limit = haider_provider::UsageLimitInfo {
                    window: "weekly".into(),
                    resets_at_ms: Some(unix_ms_after(Duration::from_secs(300))),
                    source: haider_provider::UsageLimitSource::BodyTyped,
                    credit_offer: false,
                };
                // A had been repaired after this request parked, before the
                // subsequent replacement. Pending B cannot borrow that repair.
                let parked_health = CredentialStatus::Limited {
                    until_ms: limit.resets_at_ms.expect("known reset"),
                    window: Some(limit.window.clone()),
                    reset_unknown: false,
                    additional_windows: Vec::new(),
                };
                let published = snapshot.lock().expect("publication before resolution")[0].clone();
                let current_before = resolved_quota_account(&store, &published).await;
                let prior_still_current = haider_core::UsageMeterAccount::same_context(
                    Some(&prior_quota),
                    current_before.as_ref(),
                );
                match resolution {
                    Resolution::Ordinary => {
                        let resolved = factory
                            .resolve_account("anthropic", Some("claude-test"), None)
                            .await
                            .expect("ordinary resolution");
                        assert_eq!(resolved.descriptor.identity, "synthetic replacement");
                    }
                    Resolution::Pinned => {
                        metadata.account_alias = Some(alias.as_str().into());
                        assert_eq!(
                            factory
                                .quota_account(&metadata)
                                .await
                                .expect("pinned quota")
                                .is_none(),
                            fail_receipt
                        );
                    }
                    Resolution::PriorFailure => {
                        let (completed, response) = tokio::sync::oneshot::channel();
                        actor
                            .commands()
                            .send(AccountCommand::ResolveCredential {
                                provider: "anthropic".into(),
                                model: Some("claude-test".into()),
                                failure: Some((alias.clone(), RotationTrigger::RefreshFailed)),
                                quota_account: Some(prior_quota.clone()),
                                require_quota_match: true,
                                completed,
                            })
                            .await
                            .expect("send prior failure");
                        let resolved = response
                            .await
                            .expect("prior failure response")
                            .expect("resolve saved account");
                        assert!(resolved.rotation.is_none());
                        // If the same intake is still current, its own failure
                        // is valid; use only a genuinely prior context here.
                        assert!(
                            !prior_still_current,
                            "fixture must advance intake authority"
                        );
                        assert_eq!(resolved.descriptor.status, CredentialStatus::Ok);
                    }
                    Resolution::QuotaResume => {
                        let cause = factory
                            .parked_account_resume_cause(
                                &metadata,
                                alias.as_str(),
                                Some(&limit),
                                Some(&prior_quota),
                                Some(&parked_health),
                            )
                            .await;
                        assert_eq!(
                            cause,
                            prior_still_current
                                .then_some(haider_protocol::state::RunResumeCauseV1::Reset)
                        );
                    }
                }
                let current = snapshot.lock().expect("resolved publication")[0].clone();
                assert_eq!(
                    current.identity, "synthetic replacement",
                    "resolution={resolution:?}, fail_receipt={fail_receipt}, same_key={same_key}"
                );
                let expected_digest = blake3::hash(value_b).to_hex().to_string();
                assert_eq!(
                    current.credential_digest.as_deref(),
                    Some(expected_digest.as_str())
                );
                let current_quota = factory
                    .quota_account(&metadata)
                    .await
                    .expect("current intake");
                assert_eq!(current_quota.is_none(), fail_receipt);
                for pinned in [false, true] {
                    metadata.account_alias = pinned.then(|| alias.as_str().to_owned());
                    let cause = factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&limit),
                            current_quota.as_ref(),
                            Some(&parked_health),
                        )
                        .await;
                    assert_eq!(
                        cause,
                        (!fail_receipt).then_some(haider_protocol::state::RunResumeCauseV1::Reset),
                        "committed current intake control, resolution={resolution:?}"
                    );
                }
                metadata.account_alias = Some("newer-choice".into());
                assert_eq!(
                    factory
                        .parked_account_resume_cause(
                            &metadata,
                            alias.as_str(),
                            Some(&limit),
                            Some(&prior_quota),
                            Some(&parked_health)
                        )
                        .await,
                    Some(haider_protocol::state::RunResumeCauseV1::Switch),
                    "explicit choice retains priority"
                );
                broker.shutdown().await;
                actor.shutdown().await;
                store.close().await.expect("close fixture store");
            }
        }
    }
}
