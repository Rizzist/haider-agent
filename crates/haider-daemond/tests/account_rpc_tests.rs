#![cfg(test)]
#![allow(
    clippy::disallowed_methods,
    reason = "Test-only fixtures deliberately exercise raw account persistence; production mutations use the lifecycle wrapper."
)]
//! W3c2 account/vault acceptance over the REAL production runtime and a
//! real UnixStream (report §6.2): staged login success and replay, 401 vs
//! 403, retryable validation + restage, crash-boundary reconciliation, the
//! vault-unsupported gate, and the sentinel-secret sweep.

mod support;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use haider_accounts::{FileVault, MemoryVault, StoreLike, Vault};
use haider_daemon::{
    AccountsDependencies, CredentialValidator, DaemonConfig, DaemonDependencies, ValidatedIdentity,
    ValidationError, ValidationFailureKind, VaultProvision,
};
use haider_protocol::credential::CredentialDescriptor;
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::CredentialAlias;
use haider_rpc::{
    ClientKind, CommandId, DEFAULT_FRAME_LIMIT, ERROR_CODE_PERMISSION_DENIED,
    ERROR_CODE_PROVIDER_ERROR, ERROR_CODE_RESTAGE_REQUIRED, ERROR_CODE_UNAUTHORIZED,
    ERROR_CODE_VAULT_UNSUPPORTED, RequestBody, RequestId, ResponseBody, SecretWire, StagePurpose,
    WireFrame,
};
use support::{DEADLINE, UdsClient, ready_with_dependencies, test_root};

const LIMIT: usize = DEFAULT_FRAME_LIMIT;

// ───────────────────────────── injectable fakes ─────────────────────────────

/// Scripted validator: pops one scripted outcome per call; an empty script
/// succeeds. Never touches the network.
struct ScriptedValidator {
    provider: &'static str,
    script: StdMutex<VecDeque<Result<ValidatedIdentity, ValidationError>>>,
    calls: AtomicUsize,
    /// Secrets observed by validation calls, for sweep assertions only —
    /// this fake deliberately COPIES what production must never persist.
    observed: StdMutex<Vec<Vec<u8>>>,
}

impl ScriptedValidator {
    fn new(script: Vec<Result<ValidatedIdentity, ValidationError>>) -> Arc<Self> {
        Self::for_provider("anthropic", script)
    }

    fn for_provider(
        provider: &'static str,
        script: Vec<Result<ValidatedIdentity, ValidationError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            provider,
            script: StdMutex::new(script.into()),
            calls: AtomicUsize::new(0),
            observed: StdMutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CredentialValidator for ScriptedValidator {
    fn supports(&self, provider: &str) -> bool {
        provider == self.provider
    }

    async fn validate(
        &self,
        _provider: &str,
        _model: &str,
        secret: &[u8],
        _endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut observed) = self.observed.lock() {
            observed.push(secret.to_vec());
        }
        match self.script.lock().ok().and_then(|mut s| s.pop_front()) {
            Some(outcome) => outcome,
            None => Ok(ValidatedIdentity {
                identity: "scripted identity".into(),
            }),
        }
    }
}

fn unauthorized() -> Result<ValidatedIdentity, ValidationError> {
    Err(ValidationError {
        kind: ValidationFailureKind::Unauthorized,
        message: "credential validation reported Authentication".into(),
    })
}

fn permission_denied() -> Result<ValidatedIdentity, ValidationError> {
    Err(ValidationError {
        kind: ValidationFailureKind::PermissionDenied,
        message: "credential validation reported PermissionDenied".into(),
    })
}

fn unavailable() -> Result<ValidatedIdentity, ValidationError> {
    Err(ValidationError {
        kind: ValidationFailureKind::Unavailable,
        message: "credential validation reported Overloaded".into(),
    })
}

/// Shared in-memory descriptor store surviving in-process daemon restarts;
/// `fail_saves` injects the R10 descriptor-save failure boundary.
#[derive(Default)]
struct SharedDescriptors {
    rows: StdMutex<Vec<CredentialDescriptor>>,
    fail_saves: std::sync::atomic::AtomicBool,
}

impl SharedDescriptors {
    fn wipe(&self) {
        if let Ok(mut rows) = self.rows.lock() {
            rows.clear();
        }
    }

    fn set_fail_saves(&self, fail: bool) {
        self.fail_saves.store(fail, Ordering::SeqCst);
    }

    fn dump(&self) -> Vec<CredentialDescriptor> {
        self.rows
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default()
    }
}

impl StoreLike for SharedDescriptors {
    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        COUNTER
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |current| current.max(floor).checked_add(1),
            )
            .map(|previous| previous.max(floor) + 1)
            .map_err(|_| HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false))
    }

    fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
        Ok(self.dump())
    }

    fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(HaiderError::new(
                haider_protocol::error::ErrorCode::Internal,
                "injected descriptor save failure",
                true,
            ));
        }
        if let Ok(mut rows) = self.rows.lock() {
            *rows = descriptors.to_vec();
        }
        Ok(())
    }
}

struct AccountFixture {
    vault: Arc<MemoryVault>,
    validator: Arc<ScriptedValidator>,
    descriptors: Arc<SharedDescriptors>,
}

impl AccountFixture {
    fn new(script: Vec<Result<ValidatedIdentity, ValidationError>>) -> Self {
        Self::for_provider("anthropic", script)
    }

    fn for_provider(
        provider: &'static str,
        script: Vec<Result<ValidatedIdentity, ValidationError>>,
    ) -> Self {
        Self {
            vault: Arc::new(MemoryVault::default()),
            validator: ScriptedValidator::for_provider(provider, script),
            descriptors: Arc::new(SharedDescriptors::default()),
        }
    }

    fn dependencies(&self) -> DaemonDependencies {
        DaemonDependencies {
            accounts: AccountsDependencies {
                vault: VaultProvision::Available(self.vault.clone() as Arc<dyn Vault>),
                validator: self.validator.clone(),
                descriptor_store: Some(self.descriptors.clone() as Arc<dyn StoreLike>),
                ..AccountsDependencies::default()
            },
            ..DaemonDependencies::default()
        }
    }
}

// ───────────────────────────── wire helpers ────────────────────────────────

async fn request(client: &mut UdsClient, id: &str, body: RequestBody) -> ResponseBody {
    client
        .send(
            &WireFrame::Request {
                request_id: RequestId::new(id),
                body,
            },
            LIMIT,
        )
        .await;
    response_for(client, id).await
}

async fn response_for(client: &mut UdsClient, id: &str) -> ResponseBody {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let WireFrame::Response { request_id, body } = client.receive().await
                && request_id.as_str() == id
            {
                return body;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no response for request {id}"))
}

async fn stage_secret(client: &mut UdsClient, stage_id: &str, secret: &str) -> String {
    let body = request(
        client,
        &format!("req-stage-{stage_id}"),
        RequestBody::VaultStage {
            stage_id: stage_id.into(),
            purpose: StagePurpose::ApiKey,
            secret: SecretWire::new(secret),
        },
    )
    .await;
    match body {
        ResponseBody::VaultStage {
            vault_reference,
            expires_at_ms,
            ..
        } => {
            assert!(expires_at_ms > 0);
            vault_reference
        }
        other => panic!("expected vault.stage response, got {other:?}"),
    }
}

fn login_body(command: &str, reference: &str, alias: Option<&str>) -> RequestBody {
    login_body_for_provider(command, "anthropic", reference, alias, None)
}

fn login_body_for_provider(
    command: &str,
    provider: &str,
    reference: &str,
    alias: Option<&str>,
    validation_model: Option<&str>,
) -> RequestBody {
    RequestBody::AccountLoginApi {
        command_id: CommandId::new(command),
        provider: provider.into(),
        alias: alias.map(str::to_owned),
        vault_reference: reference.into(),
        validation_model: validation_model.map(str::to_owned),
        replace_existing: false,
    }
}

fn expect_descriptor(body: ResponseBody) -> CredentialDescriptor {
    match body {
        ResponseBody::AccountLoginApi { descriptor } => descriptor,
        other => panic!("expected login response, got {other:?}"),
    }
}

fn expect_error(body: ResponseBody) -> (String, bool) {
    match body {
        ResponseBody::Error {
            code, retryable, ..
        } => (code, retryable),
        other => panic!("expected error response, got {other:?}"),
    }
}

async fn control_client(config: &DaemonConfig) -> UdsClient {
    UdsClient::connect_control(
        &config.endpoint_path(),
        LIMIT,
        "haider-account-tests",
        "account-client-1",
        ClientKind::Cli,
    )
    .await
}

// ────────────────────────────────── tests ───────────────────────────────────

// MUTATION CHECK (R10 steps 4-9 + R7 lost-response retry): break the actor's
// commit order (finalize before descriptor add) or make the receipt include
// the vault reference. Expected failure: the replay assertions below (same
// descriptor from a NEW stage under the SAME command) or the identity check
// fail.
#[tokio::test]
async fn staged_login_commits_descriptor_lists_it_and_replays_for_lost_responses() {
    let root = test_root("hacL");
    let config = DaemonConfig::new("profile-login", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(Vec::new());
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-1", "sk-live-login-1").await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-login-1",
            login_body("command-login-1", &reference, Some("work")),
        )
        .await,
    );
    assert_eq!(descriptor.provider, "anthropic");
    // W5c.2b: the descriptor's alias IS the client's global alias, and the
    // identity is the validator-resolved provider identity — no longer the
    // display alias echoed back.
    assert_eq!(descriptor.identity, "scripted identity");
    assert!(descriptor.active);
    assert_eq!(
        descriptor.alias.as_str(),
        "work",
        "the global alias is the descriptor coordinate"
    );
    // The vault holds the secret under the PROFILE-SCOPED physical key
    // (R10): the raw global alias is never a machine-global Keychain key.
    let resolved = fixture
        .vault
        .resolve(&haider_daemon::scoped_vault_alias(
            "profile-login",
            &CredentialAlias::new(descriptor.alias.as_str()),
        ))
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(resolved.expose_secret(), b"sk-live-login-1");
    assert!(
        fixture
            .vault
            .resolve(&CredentialAlias::new(descriptor.alias.as_str()))
            .is_err(),
        "the raw global alias must not address a Keychain item"
    );

    // account.list serves the committed descriptor (View surface).
    let listed = request(
        &mut client,
        "req-list-1",
        RequestBody::AccountList {
            provider: Some("anthropic".into()),
        },
    )
    .await;
    match listed {
        ResponseBody::AccountList { descriptors, .. } => {
            assert_eq!(descriptors.len(), 1);
            assert_eq!(descriptors[0], descriptor);
        }
        other => panic!("expected account.list response, got {other:?}"),
    }

    // Lost-response retry: a NEW stage under the SAME command id replays the
    // committed result — and does not validate again.
    let calls_before = fixture.validator.calls();
    let fresh_reference = stage_secret(&mut client, "stage-2", "sk-live-login-1-retyped").await;
    let replayed = expect_descriptor(
        request(
            &mut client,
            "req-login-1-retry",
            login_body("command-login-1", &fresh_reference, Some("work")),
        )
        .await,
    );
    assert_eq!(replayed, descriptor);
    assert_eq!(
        fixture.validator.calls(),
        calls_before,
        "a committed replay must not re-validate"
    );

    // Same command id with a DIFFERENT semantic body is rejected.
    let reference_3 = stage_secret(&mut client, "stage-3", "sk-live-login-1").await;
    let (code, _) = expect_error(
        request(
            &mut client,
            "req-login-1-mismatch",
            login_body("command-login-1", &reference_3, Some("other-alias")),
        )
        .await,
    );
    assert_eq!(code, "invalid_argument");

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R10 step 8): make the actor treat Unauthorized as
// retryable (keep the pending secret / skip fail_login_receipt). Expected
// failure: the nothing-persisted assertions and the terminal-replay
// assertion below.
#[tokio::test]
async fn unauthorized_and_permission_denied_are_definitive_and_persist_nothing() {
    let root = test_root("hac4");
    let config = DaemonConfig::new("profile-4xx", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(vec![unauthorized(), permission_denied()]);
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    // 401: invalid key.
    let reference = stage_secret(&mut client, "stage-401", "sk-invalid").await;
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-401",
            login_body("command-401", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_UNAUTHORIZED);
    assert!(!retryable);

    // 403: authenticated but not permitted for the model/endpoint.
    let reference = stage_secret(&mut client, "stage-403", "sk-permitted-not").await;
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-403",
            login_body("command-403", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_PERMISSION_DENIED);
    assert!(!retryable);

    // Nothing persistent was written on either definitive failure.
    assert!(fixture.descriptors.dump().is_empty(), "no descriptors");
    assert!(
        fixture
            .vault
            .list()
            .unwrap_or_else(|error| panic!("{error:?}"))
            .is_empty(),
        "no vault entries"
    );

    // The definitive failure is terminal: a retry with a FRESH stage under
    // the same command id is a typed rejection, not a new validation.
    let calls_before = fixture.validator.calls();
    let reference = stage_secret(&mut client, "stage-401-retry", "sk-invalid").await;
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-401-retry",
            login_body("command-401", &reference, None),
        )
        .await,
    );
    assert_eq!(code, "invalid_argument");
    assert!(!retryable);
    assert_eq!(fixture.validator.calls(), calls_before);

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R10 command-owned secret): make the actor wipe the secret
// on a RETRYABLE validation failure. Expected failure: the stage-less retry
// below answers restage_required instead of succeeding.
#[tokio::test]
async fn retryable_validation_keeps_the_pending_command_for_a_stageless_retry() {
    let root = test_root("hacR");
    let config = DaemonConfig::new("profile-retry", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(vec![unavailable()]);
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-retry", "sk-eventually-good").await;
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-retry-1",
            login_body("command-retry", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(retryable, "validation unavailability must be retryable");

    // Retry the SAME command with the SAME (now consumed) reference: the
    // command still owns the secret, so no restage is needed.
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-retry-2",
            login_body("command-retry", &reference, None),
        )
        .await,
    );
    assert_eq!(fixture.validator.calls(), 2);
    // R10: the physical item lives under the profile-scoped key.
    let resolved = fixture
        .vault
        .resolve(&haider_daemon::scoped_vault_alias(
            "profile-retry",
            &CredentialAlias::new(descriptor.alias.as_str()),
        ))
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(resolved.expose_secret(), b"sk-eventually-good");

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R10 restart wipe + reconciliation): make the daemon
// resurrect pending secrets across restart (persist them anywhere) or make
// reconciliation fabricate a descriptor for a pending+neither receipt.
// Expected failure: the restage_required assertion below, or the
// post-restart list shows a descriptor before the fresh-stage retry.
#[tokio::test]
async fn restart_wipes_the_pending_secret_and_a_fresh_stage_completes_the_command() {
    let root = test_root("hacW");
    let config = DaemonConfig::new("profile-wipe", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(vec![unavailable()]);
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-w", "sk-wiped-by-restart").await;
    let (code, _) = expect_error(
        request(
            &mut client,
            "req-w-1",
            login_body("command-wipe", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);

    // Crash: the pending receipt is durable; the command-owned secret is not.
    task.crash().await;
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    // Reconciliation left the receipt pending and produced NO descriptor.
    let listed = request(
        &mut client,
        "req-w-list",
        RequestBody::AccountList { provider: None },
    )
    .await;
    match listed {
        ResponseBody::AccountList { descriptors, .. } => assert!(descriptors.is_empty()),
        other => panic!("expected account.list response, got {other:?}"),
    }

    // Same command, no stage: the daemon restart wiped the secret.
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-w-2",
            login_body("command-wipe", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_RESTAGE_REQUIRED);
    assert!(retryable);

    // A fresh stage completes the SAME durable command.
    let fresh = stage_secret(&mut client, "stage-w-2", "sk-wiped-by-restart").await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-w-3",
            login_body("command-wipe", &fresh, None),
        )
        .await,
    );
    assert_eq!(descriptor.provider, "anthropic");

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R10 step 10 committed reconciliation): remove the
// committed-receipt self-heal arm. Expected failure: the post-restart list
// below is empty.
#[tokio::test]
async fn committed_receipt_self_heals_a_missing_descriptor_on_restart() {
    let root = test_root("hacH");
    let config = DaemonConfig::new("profile-heal", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(Vec::new());
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-h", "sk-healed").await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-h-1",
            login_body("command-heal", &reference, Some("healme")),
        )
        .await,
    );

    // Lose the descriptor file contents (rollback/tamper), keep the vault.
    task.crash().await;
    fixture.descriptors.wipe();
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let listed = request(
        &mut client,
        "req-h-list",
        RequestBody::AccountList { provider: None },
    )
    .await;
    match listed {
        ResponseBody::AccountList { descriptors, .. } => {
            assert_eq!(descriptors.len(), 1, "reconciliation must self-heal");
            assert_eq!(descriptors[0].alias, descriptor.alias);
        }
        other => panic!("expected account.list response, got {other:?}"),
    }

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK: replace the production `vault.delete` in account.remove
// with success/no-op. Expected runtime failure after the fresh daemon reaches
// Ready: its FileVault still resolves the resurrected durable entry for
// `restart-removed-account`.
#[tokio::test]
async fn account_remove_survives_a_fresh_daemon_on_the_same_profile() {
    let root = test_root("hacR");
    let store_dir = root.path().join("store");
    // Deliberately share the fixture root: the durable store is not a daemon
    // runtime artifact and cleanup must retain it without failing shutdown.
    let config = DaemonConfig::new("profile-remove-restart", &store_dir, root.path());
    let validator = ScriptedValidator::new(Vec::new());
    let dependencies = DaemonDependencies {
        accounts: AccountsDependencies {
            validator,
            // Production defaults are intentional: FileVault plus the real
            // accounts.json projection must both cross this restart.
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies.clone()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-remove-restart", "sk-remove-restart").await;
    let added = expect_descriptor(
        request(
            &mut client,
            "req-add-remove-restart",
            login_body(
                "command-add-remove-restart",
                &reference,
                Some("restart-removed-account"),
            ),
        )
        .await,
    );
    let revision = match request(
        &mut client,
        "req-list-before-remove-restart",
        RequestBody::AccountList { provider: None },
    )
    .await
    {
        ResponseBody::AccountList {
            descriptors,
            revision: Some(revision),
            ..
        } => {
            assert!(
                descriptors
                    .iter()
                    .any(|account| account.alias == added.alias)
            );
            revision
        }
        other => panic!("expected revisioned account.list response, got {other:?}"),
    };
    match request(
        &mut client,
        "req-remove-before-restart",
        RequestBody::AccountRemove {
            command_id: CommandId::new("command-remove-before-restart"),
            alias: added.alias.as_str().to_owned(),
            expected_revision: Some(revision),
        },
    )
    .await
    {
        ResponseBody::AccountRemove {
            removed_alias,
            revision: removed_revision,
            ..
        } => {
            assert_eq!(removed_alias, added.alias);
            assert_eq!(removed_revision, revision + 1);
        }
        other => panic!("expected account.remove response, got {other:?}"),
    }

    // Do not inspect the live list or projection here: those assertions were
    // the old false-positive premise. Only the successor is allowed to prove
    // that the durable removal won.
    drop(client);
    task.shutdown_handle()
        .request("restart remove durability test");
    task.join()
        .await
        .unwrap_or_else(|error| panic!("first daemon joins: {error:?}"));

    let restarted = ready_with_dependencies(&config, dependencies).await;
    let mut after_restart = control_client(&config).await;
    match request(
        &mut after_restart,
        "req-list-after-remove-restart",
        RequestBody::AccountList { provider: None },
    )
    .await
    {
        ResponseBody::AccountList { descriptors, .. } => assert!(
            descriptors
                .iter()
                .all(|account| account.alias != added.alias),
            "fresh daemon resurrected account `{}`",
            added.alias
        ),
        other => panic!("expected account.list after restart, got {other:?}"),
    }
    let projection_bytes = std::fs::read(store_dir.join("accounts.json"))
        .unwrap_or_else(|error| panic!("rewritten account projection: {error}"));
    let projection: Vec<CredentialDescriptor> = serde_json::from_slice(&projection_bytes)
        .unwrap_or_else(|error| panic!("accounts.json decodes: {error}"));
    assert!(
        projection
            .iter()
            .all(|account| account.alias != added.alias),
        "rewritten projection resurrected account `{}`",
        added.alias
    );
    let file_vault = FileVault::new(store_dir.join("vault"));
    let physical_alias = haider_daemon::scoped_vault_alias(
        "profile-remove-restart",
        &CredentialAlias::new(added.alias.as_str()),
    );
    assert!(
        file_vault.resolve(&physical_alias).is_err(),
        "fresh daemon retained the durable FileVault entry for removed account `{}`",
        added.alias
    );

    restarted
        .shutdown_handle()
        .request("remove restart test complete");
    restarted
        .join()
        .await
        .unwrap_or_else(|error| panic!("restarted daemon joins: {error:?}"));
}

// R10 platform gate: a vaultless daemon rejects staging AND login with the
// stable `vault_unsupported`, never a generic internal message; listing
// still serves (empty).
#[tokio::test]
async fn vaultless_platforms_answer_the_stable_vault_unsupported_code() {
    let root = test_root("hacU");
    let config = DaemonConfig::new("profile-novault", root.path().join("store"), root.path());
    let dependencies = DaemonDependencies {
        accounts: AccountsDependencies {
            vault: VaultProvision::Unsupported,
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;

    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-nv-stage",
            RequestBody::VaultStage {
                stage_id: "stage-nv".into(),
                purpose: StagePurpose::ApiKey,
                secret: SecretWire::new("sk-nowhere-to-go"),
            },
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_VAULT_UNSUPPORTED);
    assert!(!retryable);

    let (code, _) = expect_error(
        request(
            &mut client,
            "req-nv-login",
            login_body("command-nv", "vaultref-none", None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_VAULT_UNSUPPORTED);

    let listed = request(
        &mut client,
        "req-nv-list",
        RequestBody::AccountList { provider: None },
    )
    .await;
    assert!(matches!(
        listed,
        ResponseBody::AccountList { descriptors, .. } if descriptors.is_empty()
    ));

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// THE SENTINEL-SECRET SWEEP (the brief's proof obligation): after staging,
// login, and a full daemon lifecycle, one unique key must be absent from the
// SQLite journal bytes (events + receipts), every file under the profile
// store (descriptor JSON included), and ordinary frame formatting.
//
// MUTATION CHECK: make the login receipt's request_json include the staged
// secret (or the descriptor's identity carry it). Expected failure: the
// byte-scan below finds the sentinel in store.sqlite/accounts.json.
#[tokio::test]
async fn sentinel_secret_is_absent_from_store_files_receipts_and_formatted_frames() {
    const SENTINEL: &str = "sk-sentinel-3f9a71c2d84e5b06-w3c2";

    let root = test_root("hacS");
    let store_dir = root.path().join("store");
    let config = DaemonConfig::new("profile-sentinel", store_dir.clone(), root.path());
    // Real JSON descriptor store on disk (descriptor_store: None) so the
    // sweep covers the production accounts.json bytes; vault stays in
    // memory (the Keychain is out of scope for a unit sweep).
    let vault = Arc::new(MemoryVault::default());
    let validator = ScriptedValidator::new(Vec::new());
    let dependencies = DaemonDependencies {
        accounts: AccountsDependencies {
            vault: VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
            validator: validator.clone(),
            descriptor_store: None,
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;

    // Ordinary frame formatting never reveals the secret (redaction law).
    let stage_frame = WireFrame::Request {
        request_id: RequestId::new("req-sent-stage"),
        body: RequestBody::VaultStage {
            stage_id: "stage-sentinel".into(),
            purpose: StagePurpose::ApiKey,
            secret: SecretWire::new(SENTINEL),
        },
    };
    let formatted = format!("{stage_frame:?}");
    assert!(
        !formatted.contains(SENTINEL) && formatted.contains("[REDACTED]"),
        "frame Debug must redact the staged secret"
    );
    client.send(&stage_frame, LIMIT).await;
    let reference = match response_for(&mut client, "req-sent-stage").await {
        ResponseBody::VaultStage {
            vault_reference, ..
        } => vault_reference,
        other => panic!("expected vault.stage response, got {other:?}"),
    };
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-sent-login",
            login_body("command-sentinel", &reference, Some("sweep")),
        )
        .await,
    );
    let descriptor_json =
        serde_json::to_string(&descriptor).unwrap_or_else(|error| panic!("{error}"));
    assert!(!descriptor_json.contains(SENTINEL));

    // Graceful drain flushes and closes the store, then sweep the bytes of
    // EVERY file under the profile store (SQLite journal incl. receipts,
    // accounts.json, WAL leftovers).
    task.shutdown_handle().request("sweep");
    let _ = task.join().await;
    let mut scanned = 0_usize;
    let sentinel_bytes = SENTINEL.as_bytes();
    let mut stack = vec![store_dir.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).unwrap_or_else(|error| panic!("read_dir: {error}"));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|error| panic!("entry: {error}"))
                .path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("read: {error}"));
            assert!(
                !bytes
                    .windows(sentinel_bytes.len())
                    .any(|window| window == sentinel_bytes),
                "sentinel secret leaked into {}",
                path.display()
            );
            scanned += 1;
        }
    }
    assert!(
        scanned >= 2,
        "sweep must cover the SQLite journal and accounts.json (scanned {scanned})"
    );
    // accounts.json exists on disk and carries the descriptor, sentinel-free.
    let accounts_path = store_dir.join("accounts.json");
    let accounts_text =
        std::fs::read_to_string(&accounts_path).unwrap_or_else(|error| panic!("{error}"));
    assert!(accounts_text.contains(descriptor.alias.as_str()));
}

// ─────────────── D3-5 whitelist + login→next-turn e2e ───────────────────────

// MUTATION CHECK (D3-5 whitelist unification): restore rpc.rs's deleted
// hardcoded `matches!(provider, "anthropic" | "fake")` in place of the
// installed creatable-provider registry. Expected failure: the production
// wire path below accepts "fake".
// Verified by revert on 2026-07-27.
#[tokio::test]
async fn production_wire_path_advertises_builtin_providers_but_never_fake() {
    let root = test_root("hacP");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("workspace: {error}"));
    let config = DaemonConfig::new("profile-prod", root.path().join("store"), root.path());
    // PRODUCTION-DEFAULT dependencies: the Accounts factory configuration.
    let task = ready_with_dependencies(&config, DaemonDependencies::default()).await;
    let mut client = control_client(&config).await;

    let workspace_text = workspace.display().to_string();
    let rejected = request(
        &mut client,
        "req-prod-fake",
        RequestBody::SessionCreate {
            command_id: CommandId::new("command-prod-fake"),
            cwd: workspace_text.clone(),
            provider: "fake".into(),
            model: "fake-model".into(),
            max_tokens: 64,
        },
    )
    .await;
    let (code, _) = expect_error(rejected);
    assert_eq!(
        code, "invalid_argument",
        "fake is never creatable in production"
    );

    // Remote catalog providers now start honestly NeverFetched: an arbitrary
    // model id cannot double as proof that a built-in is advertised. Inspect
    // the passive production registry instead, which is the actual roster
    // contract and never opens a provider connection.
    let advertised = request(
        &mut client,
        "req-prod-providers",
        RequestBody::ProviderList { provider: None },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = advertised else {
        panic!("production provider roster must be readable: {advertised:?}");
    };
    let advertised = providers
        .iter()
        .map(|provider| provider.provider.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for provider in haider_provider::BUILTIN_PROVIDER_NAMES {
        assert!(
            advertised.contains(provider),
            "built-in provider {provider} must be advertised"
        );
    }
    assert!(
        !advertised.contains("fake"),
        "fake must never be advertised"
    );

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

/// MUTATION CHECK: remove Gemini from validator support, the built-in
/// registry, or the account-backed builder. Expected RUNTIME failure: login
/// or session creation below returns an error instead of accepting the
/// active Gemini API-key account.
#[tokio::test]
async fn session_create_accepts_gemini_when_account_active() {
    let root = test_root("hacG");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("workspace: {error}"));
    let config = DaemonConfig::new("profile-gemini", root.path().join("store"), root.path());
    let fixture = AccountFixture::for_provider("gemini", Vec::new());
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(
        &mut client,
        "stage-gemini",
        "GEMINI_ACCOUNT_RPC_SENTINEL_71c4",
    )
    .await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-gemini-login",
            login_body_for_provider(
                "command-gemini-login",
                "gemini",
                &reference,
                Some("gemini-work"),
                Some("gemini-2.5-flash"),
            ),
        )
        .await,
    );
    assert_eq!(descriptor.provider, "gemini");
    assert!(descriptor.active);
    drop(client);
    task.shutdown_handle()
        .request("seed fetched Gemini catalog");
    let _ = task.join().await;

    // Seed a fetched row for the committed account, then load it through a
    // real daemon restart. The validator fixture does not contact Google.
    {
        let store = haider_store::Store::open(&config.store_dir)
            .unwrap_or_else(|error| panic!("seed Gemini catalog: {error:?}"));
        let models = vec![haider_provider::DiscoveredModel {
            slug: "gemini-2.5-flash".into(),
            display_name: "Gemini 2.5 Flash".into(),
            context_window: Some(1_048_576),
            max_output_tokens: Some(65_536),
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        }];
        let models_json = serde_json::to_string(&models)
            .unwrap_or_else(|error| panic!("serialize Gemini catalog: {error}"));
        store
            .put_provider_models(
                haider_store::ProviderModelCacheKey::for_account("gemini", &descriptor).as_str(),
                &models_json,
                None,
                1,
            )
            .unwrap_or_else(|error| panic!("write Gemini catalog: {error:?}"));
    }
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let created = request(
        &mut client,
        "req-gemini-create",
        RequestBody::SessionCreate {
            command_id: CommandId::new("command-gemini-create"),
            cwd: workspace.display().to_string(),
            provider: "gemini".into(),
            model: "gemini-2.5-flash".into(),
            max_tokens: 64,
        },
    )
    .await;
    assert!(
        matches!(created, ResponseBody::SessionCreate { .. }),
        "active Gemini account must be accepted by session.create: {created:?}"
    );

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

/// The e2e builder: accounts-backed RESOLUTION (active descriptor → vault
/// secret) with a fake provider adapter, recording what it was handed.
struct FakeAccountBuilder {
    provider_id: &'static str,
    fake: Arc<haider_provider::FakeProvider>,
    built: StdMutex<Vec<(String, Vec<u8>)>>,
}

impl haider_daemon::AccountProviderBuilder for FakeAccountBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::from([self.provider_id.to_owned()])
    }

    fn build(
        &self,
        _provider: &str,
        credential: haider_accounts::SecretHandle,
        _model: &str,
        alias: &haider_protocol::ids::CredentialAlias,
    ) -> Result<Arc<dyn haider_provider::Provider>, HaiderError> {
        if let Ok(mut built) = self.built.lock() {
            built.push((
                alias.as_str().to_owned(),
                credential.expose_secret().to_vec(),
            ));
        }
        Ok(self.fake.clone())
    }
}

#[derive(Default)]
struct ForbiddenCatalog {
    requested: StdMutex<Vec<haider_provider::CatalogSource>>,
}

#[async_trait::async_trait]
impl haider_daemon::ProviderModelDiscoverer for ForbiddenCatalog {
    async fn discover(
        &self,
        source: haider_provider::CatalogSource,
        _destination: haider_daemon::CatalogDestination,
        _access_token: Option<&str>,
        _etag: Option<&str>,
    ) -> Result<haider_provider::DiscoveredCatalog, haider_provider::CatalogError> {
        self.requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(source);
        Err(haider_provider::CatalogError::Unavailable {
            reason: "provider does not serve a model list to this credential (403)".into(),
        })
    }
}

struct AccountScopedCatalog;

#[async_trait::async_trait]
impl haider_daemon::ProviderModelDiscoverer for AccountScopedCatalog {
    async fn discover(
        &self,
        source: haider_provider::CatalogSource,
        _destination: haider_daemon::CatalogDestination,
        access_token: Option<&str>,
        _etag: Option<&str>,
    ) -> Result<haider_provider::DiscoveredCatalog, haider_provider::CatalogError> {
        assert_eq!(source, haider_provider::CatalogSource::XaiApi);
        match access_token {
            Some("synthetic-account-a") => Ok(haider_provider::DiscoveredCatalog {
                models: vec![haider_provider::DiscoveredModel {
                    slug: "a-only".into(),
                    display_name: "A only".into(),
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
            }),
            Some("synthetic-account-b") => Err(haider_provider::CatalogError::Unavailable {
                reason: "synthetic account B /v1/models (403)".into(),
            }),
            other => panic!("unexpected catalog credential: {other:?}"),
        }
    }
}

/// Astra B1 through the real daemon: a Kimi Code home source names the
/// SOURCE, not the account. Account A's fetched catalog is durable and shown;
/// account B then signs in at the same source (the file is rewritten) and a
/// scan runs. provider.list must immediately stop showing A's rows (the
/// accounts view and provider summaries publish together), A's durable row is
/// swept, and a restart never hydrates it as B's.
/// MUTATION CHECK: drop `identity_poor_oauth` from the cache key (A and B
/// share a key: A's row survives the sweep and rehydrates), or publish the
/// scan with `publish_next_management_revision` (stale summaries still list
/// A's row right after the scan).
#[tokio::test]
async fn same_source_kimi_account_replacement_never_shows_the_previous_rows() {
    let root = test_root("hac-kimi-src-");
    let config = DaemonConfig::new(
        "profile-kimi-source",
        root.path().join("store"),
        root.path(),
    );
    let source_dir = root.path().join("kimi-source");
    std::fs::create_dir_all(source_dir.join("credentials"))
        .unwrap_or_else(|error| panic!("source dir: {error}"));
    let write_source = |account: &str| {
        let path = source_dir.join("credentials/kimi-code.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "access_token": format!("synthetic-{account}-access"),
                "refresh_token": format!("synthetic-{account}-refresh"),
                "expires_at": 4_102_444_800_u64,
                "token_type": "Bearer",
                "scope": "kimi-code",
            })
            .to_string(),
        )
        .unwrap_or_else(|error| panic!("write source: {error}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .unwrap_or_else(|error| panic!("source mode: {error}"));
        }
    };
    let kimi_rows = |providers: &[haider_rpc::ProviderSummaryWire]| {
        providers
            .iter()
            .find(|provider| provider.provider == "kimi-oauth")
            .map(|provider| provider.models.clone())
            .unwrap_or_default()
    };
    let fixture = AccountFixture::for_provider("kimi-oauth", Vec::new());

    write_source("account-a");
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;
    let added = request(
        &mut client,
        "kimi-source-add",
        RequestBody::AccountSourceAdd {
            command_id: CommandId::new("command-kimi-source-add"),
            kind: "kimi_code_home".into(),
            root: source_dir.display().to_string(),
            label: None,
        },
    )
    .await;
    assert!(
        matches!(added, ResponseBody::AccountSourceAdd { .. }),
        "enroll the Kimi source: {added:?}"
    );
    drop(client);
    task.shutdown_handle().request("seed A's catalog");
    let _ = task.join().await;
    let account_a = fixture
        .descriptors
        .dump()
        .into_iter()
        .find(|descriptor| descriptor.provider == "kimi-oauth")
        .unwrap_or_else(|| panic!("source account A"));
    let key_a = haider_store::ProviderModelCacheKey::for_account("kimi-oauth", &account_a);
    let a_catalog = serde_json::json!([{
        "slug": "account-a-only",
        "display_name": "A only",
        "supported_efforts": [],
        "visible": true
    }])
    .to_string();
    haider_store::Store::open(&config.store_dir)
        .unwrap_or_else(|error| panic!("open store: {error:?}"))
        .put_provider_models(
            key_a.as_str(),
            &a_catalog,
            Some("a-etag"),
            u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
        )
        .unwrap_or_else(|error| panic!("seed A: {error:?}"));

    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;
    let listed = request(
        &mut client,
        "kimi-list-a",
        RequestBody::ProviderList {
            provider: Some("kimi-oauth".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = listed else {
        panic!("provider.list A: {listed:?}");
    };
    assert!(
        kimi_rows(&providers).contains(&"account-a-only".to_owned()),
        "A's fetched row is served before the replacement"
    );

    // Account B signs in at the same Kimi Code home.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_source("account-b");
    let scanned = request(&mut client, "kimi-scan", RequestBody::AccountSourceScan).await;
    assert!(
        matches!(scanned, ResponseBody::AccountSourceScan { .. }),
        "scan: {scanned:?}"
    );
    let listed = request(
        &mut client,
        "kimi-list-b",
        RequestBody::ProviderList {
            provider: Some("kimi-oauth".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = listed else {
        panic!("provider.list B: {listed:?}");
    };
    assert!(
        !kimi_rows(&providers).contains(&"account-a-only".to_owned()),
        "B never sees A's rows after the scan: {:?}",
        kimi_rows(&providers)
    );
    drop(client);
    task.shutdown_handle().request("restart as B");
    let _ = task.join().await;
    let account_b = fixture
        .descriptors
        .dump()
        .into_iter()
        .find(|descriptor| descriptor.provider == "kimi-oauth")
        .unwrap_or_else(|| panic!("source account B"));
    assert_eq!(account_a.alias, account_b.alias, "same source alias");
    let key_b = haider_store::ProviderModelCacheKey::for_account("kimi-oauth", &account_b);
    assert_ne!(key_a, key_b, "the replacement is a new catalog boundary");
    let store = haider_store::Store::open(&config.store_dir)
        .unwrap_or_else(|error| panic!("reopen store: {error:?}"));
    assert!(
        store
            .provider_models(key_a.as_str())
            .unwrap_or_else(|error| panic!("read A: {error:?}"))
            .is_none(),
        "A's durable row was swept"
    );
    drop(store);

    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;
    let listed = request(
        &mut client,
        "kimi-list-restart",
        RequestBody::ProviderList {
            provider: Some("kimi-oauth".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = listed else {
        panic!("provider.list after restart: {listed:?}");
    };
    assert!(
        !kimi_rows(&providers).contains(&"account-a-only".to_owned()),
        "a restart never hydrates A's rows as B's"
    );
    drop(client);
    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

/// Catalog cache sweep through the real daemon: the startup sweep drops
/// rows no reader uses (a legacy bare key for an account-scoped catalog, the
/// unreleased `account:<len>:` form, an orphan `account-v2:` key), keeps every
/// live account's row and the PUBLIC Haider Code catalog under its bare key
/// (Haider Code runs turns with an API key but reads a Public catalog), and
/// account removal then drops exactly the removed account's row.
/// MUTATION CHECK: classify providers by the profile's inference auth
/// instead of the catalog's auth (the F1 bug); the public `haider-code` row
/// disappears on the first restart.
#[tokio::test]
async fn catalog_sweep_keeps_public_and_live_rows_across_startup_and_account_removal() {
    let root = test_root("hac-sweep-");
    let config = DaemonConfig::new(
        "profile-catalog-sweep",
        root.path().join("store"),
        root.path(),
    );
    let fixture = AccountFixture::for_provider("xai", Vec::new());
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;
    let stage_a = stage_secret(&mut client, "sweep-a", "synthetic-xai-a").await;
    let a = expect_descriptor(
        request(
            &mut client,
            "login-sweep-a",
            login_body_for_provider("command-sweep-a", "xai", &stage_a, Some("a"), None),
        )
        .await,
    );
    let stage_b = stage_secret(&mut client, "sweep-b", "synthetic-xai-b").await;
    let b = expect_descriptor(
        request(
            &mut client,
            "login-sweep-b",
            login_body_for_provider("command-sweep-b", "xai", &stage_b, Some("b"), None),
        )
        .await,
    );
    drop(client);
    task.shutdown_handle().request("seed catalog rows");
    let _ = task.join().await;

    let key_a = haider_store::ProviderModelCacheKey::for_account("xai", &a);
    let key_b = haider_store::ProviderModelCacheKey::for_account("xai", &b);
    let public = "haider-code";
    let unread = [
        "openai-oauth",
        "account:12:openai-oauth:legacy",
        "account-v2:0000000000000000000000000000000000000000000000000000000000000000",
    ];
    {
        let store = haider_store::Store::open(&config.store_dir)
            .unwrap_or_else(|error| panic!("open store: {error:?}"));
        for key in [public, key_a.as_str(), key_b.as_str()]
            .into_iter()
            .chain(unread)
        {
            store
                .put_provider_models(key, "[]", Some("etag"), 1)
                .unwrap_or_else(|error| panic!("seed {key}: {error:?}"));
        }
    }
    let present = |key: &str| {
        haider_store::Store::open(&config.store_dir)
            .unwrap_or_else(|error| panic!("reopen store: {error:?}"))
            .provider_models(key)
            .unwrap_or_else(|error| panic!("read {key}: {error:?}"))
            .is_some()
    };

    // Startup sweep.
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    task.shutdown_handle().request("after startup sweep");
    let _ = task.join().await;
    assert!(
        present(public),
        "the public Haider Code catalog survives startup"
    );
    assert!(
        present(key_a.as_str()) && present(key_b.as_str()),
        "live accounts keep rows"
    );
    for key in unread {
        assert!(!present(key), "startup sweep removes unread row {key}");
    }

    // Account change: removing B drops only B's row.
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;
    let removed = request(
        &mut client,
        "remove-sweep-b",
        RequestBody::AccountRemove {
            command_id: CommandId::new("command-remove-sweep-b"),
            alias: b.alias.as_str().to_owned(),
            expected_revision: None,
        },
    )
    .await;
    assert!(
        matches!(removed, ResponseBody::AccountRemove { .. }),
        "remove B: {removed:?}"
    );
    drop(client);
    task.shutdown_handle().request("after account removal");
    let _ = task.join().await;
    assert!(
        present(public),
        "the public catalog survives an account change"
    );
    assert!(
        present(key_a.as_str()),
        "the remaining account keeps its row"
    );
    assert!(
        !present(key_b.as_str()),
        "the removed account's row is pruned"
    );
}

#[tokio::test]
async fn newly_active_alias_never_projects_previous_account_after_failed_refresh() {
    let root = test_root("hac-active-catalog-");
    let config = DaemonConfig::new(
        "profile-active-catalog",
        root.path().join("store"),
        root.path(),
    );
    let fixture = AccountFixture::for_provider("xai", Vec::new());
    let mut dependencies = fixture.dependencies();
    dependencies.accounts.model_discoverer = Some(Arc::new(AccountScopedCatalog));
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;

    let stage_a = stage_secret(&mut client, "active-a", "synthetic-account-a").await;
    let a = expect_descriptor(
        request(
            &mut client,
            "login-active-a",
            login_body_for_provider("command-active-a", "xai", &stage_a, Some("a"), None),
        )
        .await,
    );
    assert!(a.active);
    // The RPC harness disables automatic discovery. Explicitly fetch A's
    // catalog, then exercise the same account-change boundary as production.
    let refreshed_a = request(
        &mut client,
        "refresh-active-a",
        RequestBody::ProviderModelsRefresh {
            provider: "xai".into(),
        },
    )
    .await;
    let ResponseBody::ProviderModelsRefresh { provider, .. } = refreshed_a else {
        panic!("A refresh failed: {refreshed_a:?}");
    };
    assert!(provider.models.contains(&"a-only".into()));

    let stage_b = stage_secret(&mut client, "active-b", "synthetic-account-b").await;
    let b = expect_descriptor(
        request(
            &mut client,
            "login-active-b",
            login_body_for_provider("command-active-b", "xai", &stage_b, Some("b"), None),
        )
        .await,
    );
    assert!(b.active);
    let listed = request(
        &mut client,
        "list-active-b",
        RequestBody::ProviderList {
            provider: Some("xai".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = listed else {
        panic!("provider.list after B login: {listed:?}");
    };
    assert!(!providers[0].models.contains(&"a-only".into()));

    // The fake catalog returns 403 for B. A's row must stay absent both
    // before and after this failed refresh.
    let refreshed_b = request(
        &mut client,
        "refresh-active-b",
        RequestBody::ProviderModelsRefresh {
            provider: "xai".into(),
        },
    )
    .await;
    let ResponseBody::Error { .. } = refreshed_b else {
        panic!("XAI's failed refresh must return a provider error: {refreshed_b:?}");
    };
    let after_failure = request(
        &mut client,
        "list-after-b-failure",
        RequestBody::ProviderList {
            provider: Some("xai".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = after_failure else {
        panic!("provider.list after B failure: {after_failure:?}");
    };
    let provider = &providers[0];
    assert!(!provider.models.contains(&"a-only".into()));
    assert!(matches!(
        provider.inventory,
        haider_rpc::ModelInventoryWire::Unavailable { .. }
    ));

    task.shutdown_handle().request("test complete");
    task.join()
        .await
        .unwrap_or_else(|error| panic!("daemon joins: {error:?}"));
}

/// End to end on the production accounts factory (catalog windows from the
/// management snapshot): a static-window subscription row (haider-code /
/// deepseek-v4-flash, whose static catalog row already carries its 128K
/// window) accumulates history over several turns until the pre-request
/// estimate crosses the 85% soft threshold; that turn commits
/// `context_compaction_intent_v1` and still completes. The per-turn
/// footprint history and any terminal error text are printed for evidence.
/// The limits-table fallback for rows WITHOUT a declared window is covered
/// by `undeclared_catalog_windows_still_yield_a_daemon_compaction_threshold`
/// (haider-daemon accounts_tests), not by this test.
/// MUTATION CHECK: drop the management snapshot from the `AccountsWith` seam
/// (the worker gets no window: footprints carry no threshold and no intent
/// is ever committed).
#[tokio::test]
async fn static_window_row_auto_compacts_at_the_soft_threshold_and_completes() {
    use haider_protocol::EventPayload;
    use haider_protocol::history::COMPACTION_INTENT_EXTENSION_KIND;
    use haider_protocol::item::TurnItem;
    use haider_provider::{FakeProvider, FakeStep};

    let root = test_root("hacC");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("workspace: {error}"));
    let config = DaemonConfig::new("profile-compact", root.path().join("store"), root.path());
    let segment = |text: &str| {
        vec![
            FakeStep::EmitText { text: text.into() },
            FakeStep::Finish {
                reason: haider_protocol::provider::FinishReason::EndTurn,
            },
        ]
    };
    let script = (0..24)
        .flat_map(|index| segment(&format!("fake reply {index}")))
        .collect::<Vec<_>>();
    let fake = Arc::new(FakeProvider::new(script));
    let builder = Arc::new(FakeAccountBuilder {
        provider_id: "haider-code",
        fake: fake.clone(),
        built: StdMutex::new(Vec::new()),
    });
    let dependencies = DaemonDependencies {
        provider_factory: haider_daemon::ProviderFactoryConfig::AccountsWith(builder.clone()),
        accounts: AccountsDependencies {
            vault: VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
            validator: ScriptedValidator::for_provider("haider-code", Vec::new()),
            descriptor_store: None,
            model_discoverer: Some(Arc::new(ForbiddenCatalog::default())),
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;
    let reference = stage_secret(&mut client, "stage-compact", "sk-compact-fake-key").await;
    expect_descriptor(
        request(
            &mut client,
            "req-compact-login",
            login_body_for_provider(
                "command-compact-login",
                "haider-code",
                &reference,
                Some("compact"),
                None,
            ),
        )
        .await,
    );
    let created = request(
        &mut client,
        "req-compact-create",
        RequestBody::SessionCreate {
            command_id: CommandId::new("command-compact-create"),
            cwd: workspace.display().to_string(),
            provider: "haider-code".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: 4_096,
        },
    )
    .await;
    let (session_id, generation) = match created {
        ResponseBody::SessionCreate {
            session_id,
            worker_generation,
            ..
        } => (session_id, worker_generation),
        other => panic!("expected session.create response, got {other:?}"),
    };
    client
        .send(
            &WireFrame::Request {
                request_id: RequestId::new("req-compact-attach"),
                body: RequestBody::SessionAttach {
                    session_id: session_id.clone(),
                    after_seq: 0,
                    mode: haider_rpc::AttachMode::Control,
                    sealed_replay: false,
                },
            },
            LIMIT,
        )
        .await;
    loop {
        if let WireFrame::Response { request_id, body } = client.next().await {
            assert_eq!(request_id.as_str(), "req-compact-attach");
            assert!(matches!(body, ResponseBody::SessionAttach { .. }));
            break;
        }
    }

    // ~24K estimated tokens per prompt (bytes / 4): the 128K window's 85%
    // line (108,800) is crossed only after several turns of history.
    let chunk = "context filler for the compaction threshold ".repeat(2_200);
    let mut history = Vec::new();
    let mut compacted_turn = None;
    for turn in 0..8_usize {
        client
            .send(
                &WireFrame::Request {
                    request_id: RequestId::new(format!("req-compact-submit-{turn}")),
                    body: RequestBody::TurnSubmit {
                        command_id: CommandId::new(format!("command-compact-submit-{turn}")),
                        session_id: session_id.clone(),
                        worker_generation: generation,
                        text: format!("turn {turn}: {chunk}"),
                        attachments: Vec::new(),
                        mode: haider_protocol::DeliveryMode::Queue,
                    },
                },
                LIMIT,
            )
            .await;
        let mut footprints = Vec::new();
        let mut intent = false;
        let mut recent = std::collections::VecDeque::new();
        let terminal = loop {
            let WireFrame::Event { envelope, .. } = client.next().await else {
                continue;
            };
            let raw: serde_json::Value = envelope.payload.into();
            if recent.len() == 6 {
                recent.pop_front();
            }
            recent.push_back(raw.to_string().chars().take(600).collect::<String>());
            match serde_json::from_value::<EventPayload>(raw) {
                Ok(EventPayload::Item(haider_protocol::item::ItemEvent::Completed {
                    item: TurnItem::Extension { kind, data, .. },
                    ..
                })) => {
                    if kind == COMPACTION_INTENT_EXTENSION_KIND {
                        intent = true;
                    } else if kind == "context_footprint_v1" {
                        footprints.push((
                            data["used_tokens"].as_u64(),
                            data["context_window"].as_u64(),
                            data["soft_threshold_tokens"].as_u64(),
                        ));
                    }
                }
                Ok(EventPayload::RunState(state)) if state.is_terminal() => break state,
                _ => {}
            }
        };
        eprintln!(
            "compaction-e2e turn={turn} terminal={terminal:?} intent={intent} footprints={footprints:?}"
        );
        assert_eq!(
            terminal,
            haider_protocol::state::RunState::Done,
            "turn {turn} must complete; footprints {footprints:?}; last events {recent:?}"
        );
        assert!(
            footprints
                .iter()
                .all(|(_, window, threshold)| *window == Some(128_000)
                    && *threshold == Some(108_800)),
            "the catalog window reaches the worker: {footprints:?}"
        );
        history.push((turn, intent, footprints));
        if intent {
            compacted_turn = Some(turn);
            break;
        }
    }
    let compacted_turn = compacted_turn
        .unwrap_or_else(|| panic!("no turn crossed 85% into compaction: {history:?}"));
    assert!(
        compacted_turn >= 2,
        "compaction follows several prior turns"
    );
    let (_, _, footprints) = &history[compacted_turn];
    assert!(
        footprints
            .iter()
            .any(|(used, _, threshold)| used.zip(*threshold).is_some_and(|(u, t)| u >= t)),
        "the compacting turn crossed the soft threshold: {footprints:?}"
    );
    for (turn, intent, footprints) in &history[..compacted_turn] {
        assert!(!intent, "turn {turn} stayed under the threshold");
        assert!(
            footprints
                .iter()
                .all(|(used, _, threshold)| used.zip(*threshold).is_some_and(|(u, t)| u < t)),
            "turn {turn} was below 85%: {footprints:?}"
        );
    }

    drop(client);
    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

/// Verifier F2 reproduction (repair 2): one prior turn, then a prompt whose
/// own estimate (~142K) exceeds the whole 128K window. The window reaches the
/// worker (threshold 108,800) and the soft line is crossed, but the planner in
/// `prompt_history::plan_compaction` refuses before committing an intent:
/// `invalid_argument` "there is not enough older clean-turn history to
/// compact" (it keeps `COMPACTION_MIN_RECENT_PRIOR_TURNS` recent turns and
/// needs one more older turn). No provider request is made. This pins the
/// current compaction-internals behaviour, which belongs to the in-turn
/// compaction lane; it is not a catalog/window defect.
#[tokio::test]
async fn oversized_turn_after_one_prior_turn_is_refused_by_the_compaction_planner() {
    use haider_protocol::EventPayload;
    use haider_protocol::history::COMPACTION_INTENT_EXTENSION_KIND;
    use haider_protocol::item::TurnItem;
    use haider_provider::{FakeProvider, FakeStep};

    let root = test_root("hacV");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("workspace: {error}"));
    let config = DaemonConfig::new(
        "profile-compact-probe",
        root.path().join("store"),
        root.path(),
    );
    let segment = |text: &str| {
        vec![
            FakeStep::EmitText { text: text.into() },
            FakeStep::Finish {
                reason: haider_protocol::provider::FinishReason::EndTurn,
            },
        ]
    };
    let script = (0..24)
        .flat_map(|index| segment(&format!("fake reply {index}")))
        .collect::<Vec<_>>();
    let fake = Arc::new(FakeProvider::new(script));
    let builder = Arc::new(FakeAccountBuilder {
        provider_id: "haider-code",
        fake: fake.clone(),
        built: StdMutex::new(Vec::new()),
    });
    let dependencies = DaemonDependencies {
        provider_factory: haider_daemon::ProviderFactoryConfig::AccountsWith(builder.clone()),
        accounts: AccountsDependencies {
            vault: VaultProvision::Available(Arc::new(MemoryVault::default()) as Arc<dyn Vault>),
            validator: ScriptedValidator::for_provider("haider-code", Vec::new()),
            descriptor_store: None,
            model_discoverer: Some(Arc::new(ForbiddenCatalog::default())),
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;
    let reference = stage_secret(&mut client, "stage-compact", "sk-compact-fake-key").await;
    expect_descriptor(
        request(
            &mut client,
            "req-compact-login",
            login_body_for_provider(
                "command-compact-login",
                "haider-code",
                &reference,
                Some("compact"),
                None,
            ),
        )
        .await,
    );
    let created = request(
        &mut client,
        "req-compact-create",
        RequestBody::SessionCreate {
            command_id: CommandId::new("command-compact-create"),
            cwd: workspace.display().to_string(),
            provider: "haider-code".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: 4_096,
        },
    )
    .await;
    let (session_id, generation) = match created {
        ResponseBody::SessionCreate {
            session_id,
            worker_generation,
            ..
        } => (session_id, worker_generation),
        other => panic!("expected session.create response, got {other:?}"),
    };
    client
        .send(
            &WireFrame::Request {
                request_id: RequestId::new("req-compact-attach"),
                body: RequestBody::SessionAttach {
                    session_id: session_id.clone(),
                    after_seq: 0,
                    mode: haider_rpc::AttachMode::Control,
                    sealed_replay: false,
                },
            },
            LIMIT,
        )
        .await;
    loop {
        if let WireFrame::Response { request_id, body } = client.next().await {
            assert_eq!(request_id.as_str(), "req-compact-attach");
            assert!(matches!(body, ResponseBody::SessionAttach { .. }));
            break;
        }
    }

    // The verifier's scratch shape: one small prior turn, then a single
    // prompt whose own estimate (~140K) exceeds the whole 128K window.
    let mut outcomes = Vec::new();
    for (turn, text) in [
        (0_usize, "small prior turn".to_owned()),
        (1, "oversized ".repeat(56_000)),
    ] {
        client
            .send(
                &WireFrame::Request {
                    request_id: RequestId::new(format!("req-probe-submit-{turn}")),
                    body: RequestBody::TurnSubmit {
                        command_id: CommandId::new(format!("command-probe-submit-{turn}")),
                        session_id: session_id.clone(),
                        worker_generation: generation,
                        text,
                        attachments: Vec::new(),
                        mode: haider_protocol::DeliveryMode::Queue,
                    },
                },
                LIMIT,
            )
            .await;
        let mut footprints = Vec::new();
        let mut intent = false;
        let mut errors = Vec::new();
        let terminal = loop {
            let WireFrame::Event { envelope, .. } = client.next().await else {
                continue;
            };
            let raw: serde_json::Value = envelope.payload.into();
            let text = raw.to_string();
            if text.contains("\"message\"") || text.contains("error") {
                errors.push(text.chars().take(800).collect::<String>());
            }
            match serde_json::from_value::<EventPayload>(raw) {
                Ok(EventPayload::Item(haider_protocol::item::ItemEvent::Completed {
                    item: TurnItem::Extension { kind, data, .. },
                    ..
                })) => {
                    if kind == COMPACTION_INTENT_EXTENSION_KIND {
                        intent = true;
                    } else if kind == "context_footprint_v1" {
                        footprints.push((
                            data["used_tokens"].as_u64(),
                            data["soft_threshold_tokens"].as_u64(),
                        ));
                    }
                }
                Ok(EventPayload::RunState(state)) if state.is_terminal() => break state,
                _ => {}
            }
        };
        eprintln!(
            "oversized-probe turn={turn} terminal={terminal:?} intent={intent} footprints={footprints:?} requests={} errors={errors:#?}",
            fake.requests().len()
        );
        outcomes.push((terminal, intent, footprints, errors));
    }
    assert_eq!(outcomes[0].0, haider_protocol::state::RunState::Done);
    let (terminal, intent, footprints, errors) = &outcomes[1];
    assert_eq!(*terminal, haider_protocol::state::RunState::Errored);
    assert!(
        !intent,
        "the planner refuses before any intent is committed"
    );
    assert!(
        footprints
            .iter()
            .any(|(used, threshold)| used.zip(*threshold).is_some_and(|(u, t)| u > t)),
        "the catalog window reached the worker and the soft line was crossed: {footprints:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("not enough older clean-turn history to compact")),
        "typed planner refusal: {errors:?}"
    );
    assert_eq!(
        fake.requests().len(),
        1,
        "the oversized turn never reached the provider"
    );
    drop(client);
    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R6/R10 next-turn pickup): make the accounts-backed factory
// resolve anything but the ACTIVE descriptor's vault secret (or stop
// stamping `account_alias`). Expected failure: the builder-observed
// alias/secret assertions or the Usage-envelope account assertion below.
#[tokio::test]
async fn fresh_login_survives_forbidden_catalog_and_runs_a_fake_turn() {
    use haider_protocol::EventPayload;
    use haider_provider::{FakeProvider, FakeStep};

    let root = test_root("hacE");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("workspace: {error}"));
    let config = DaemonConfig::new("profile-e2e", root.path().join("store"), root.path());

    let fake = Arc::new(FakeProvider::new(vec![
        FakeStep::EmitText {
            text: "hello from the account-backed turn".into(),
        },
        FakeStep::EmitUsage {
            usage: haider_protocol::provider::Usage {
                input: 3,
                output: 2,
                reasoning: 0,
                cached: 0,
                source: haider_protocol::provider::UsageSource::ProviderReported,
                account: None,
                accounts: Vec::new(),
                normalized: None,
                scope: None,
                cache_cost: None,
                request: None,
            },
        },
        FakeStep::Finish {
            reason: haider_protocol::provider::FinishReason::EndTurn,
        },
    ]));
    let builder = Arc::new(FakeAccountBuilder {
        provider_id: "haider-code",
        fake: fake.clone(),
        built: StdMutex::new(Vec::new()),
    });
    let catalog = Arc::new(ForbiddenCatalog::default());
    let vault = Arc::new(MemoryVault::default());
    let validator = ScriptedValidator::for_provider("haider-code", Vec::new());
    let dependencies = DaemonDependencies {
        provider_factory: haider_daemon::ProviderFactoryConfig::AccountsWith(builder.clone()),
        accounts: AccountsDependencies {
            vault: VaultProvision::Available(vault.clone() as Arc<dyn Vault>),
            validator: validator.clone(),
            descriptor_store: None,
            model_discoverer: Some(catalog.clone()),
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let task = ready_with_dependencies(&config, dependencies).await;
    let mut client = control_client(&config).await;

    // A fresh private profile receives an account before any model-list
    // result; the fake inference adapter records the next turn.
    let reference = stage_secret(&mut client, "stage-e2e", "sk-e2e-fake-key").await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-e2e-login",
            RequestBody::AccountLoginApi {
                command_id: CommandId::new("command-e2e-login"),
                provider: "haider-code".into(),
                alias: Some("e2e".into()),
                vault_reference: reference,
                validation_model: None,
                replace_existing: false,
            },
        )
        .await,
    );

    let listed = request(
        &mut client,
        "req-e2e-list",
        RequestBody::ProviderList {
            provider: Some("haider-code".into()),
        },
    )
    .await;
    let ResponseBody::ProviderList { providers, .. } = listed else {
        panic!("provider.list after login: {listed:?}");
    };
    let Some(provider) = providers
        .iter()
        .find(|provider| provider.provider == "haider-code")
    else {
        panic!("Haider Code row missing");
    };
    assert_eq!(
        provider.availability,
        haider_rpc::ProviderAvailabilityWire::Available
    );
    assert!(
        provider
            .models
            .iter()
            .any(|model| model == "deepseek-v4-flash")
    );
    assert!(
        provider
            .model_details
            .iter()
            .any(|row| row.name == "deepseek-v4-flash"
                && row.source == Some(haider_rpc::ModelDetailSourceWire::Static))
    );

    let refreshed = request(
        &mut client,
        "req-e2e-refresh",
        RequestBody::ProviderModelsRefresh {
            provider: "haider-code".into(),
        },
    )
    .await;
    let ResponseBody::ProviderModelsRefresh { provider, .. } = refreshed else {
        panic!("forbidden model list must be informational: {refreshed:?}");
    };
    assert_eq!(
        provider.availability,
        haider_rpc::ProviderAvailabilityWire::Available
    );
    assert!(
        matches!(provider.inventory, haider_rpc::ModelInventoryWire::Unavailable { ref reason } if reason.contains("(403)"))
    );
    assert!(
        provider
            .models
            .iter()
            .any(|model| model == "deepseek-v4-flash")
    );
    assert!(
        catalog
            .requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|source| source.endpoint().ends_with("/v1/models"))
    );

    // Next logical turn: create + attach + submit, then read the run to its
    // terminal and inspect the usage stamping.
    let workspace_text = workspace.display().to_string();
    let created = request(
        &mut client,
        "req-e2e-create",
        RequestBody::SessionCreate {
            command_id: CommandId::new("command-e2e-create"),
            cwd: workspace_text,
            provider: "haider-code".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: 64,
        },
    )
    .await;
    let (session_id, generation) = match created {
        ResponseBody::SessionCreate {
            session_id,
            worker_generation,
            ..
        } => (session_id, worker_generation),
        other => panic!("expected session.create response, got {other:?}"),
    };
    client
        .send(
            &WireFrame::Request {
                request_id: RequestId::new("req-e2e-attach"),
                body: RequestBody::SessionAttach {
                    session_id: session_id.clone(),
                    after_seq: 0,
                    mode: haider_rpc::AttachMode::Control,
                    sealed_replay: false,
                },
            },
            LIMIT,
        )
        .await;
    // Wait for the attach response (events may interleave afterwards).
    loop {
        if let WireFrame::Response { request_id, body } = client.next().await {
            assert_eq!(request_id.as_str(), "req-e2e-attach");
            assert!(matches!(body, ResponseBody::SessionAttach { .. }));
            break;
        }
    }
    client
        .send(
            &WireFrame::Request {
                request_id: RequestId::new("req-e2e-submit"),
                body: RequestBody::TurnSubmit {
                    command_id: CommandId::new("command-e2e-submit"),
                    session_id: session_id.clone(),
                    worker_generation: generation,
                    text: "use my logged-in account".into(),
                    attachments: Vec::new(),
                    mode: haider_protocol::DeliveryMode::Queue,
                },
            },
            LIMIT,
        )
        .await;
    // Drain frames until the run reaches a terminal state, collecting usage.
    let mut usage_accounts = Vec::new();
    loop {
        if let WireFrame::Event { envelope, .. } = client.next().await {
            match serde_json::from_value::<EventPayload>(envelope.payload.into()) {
                Ok(EventPayload::Usage(usage)) => {
                    usage_accounts.push(usage.account.clone());
                }
                Ok(EventPayload::RunState(state)) if state.is_terminal() => {
                    assert_eq!(
                        state,
                        haider_protocol::state::RunState::Done,
                        "the account-backed turn must complete"
                    );
                    break;
                }
                _ => {}
            }
        }
    }

    // The builder resolved the ACTIVE descriptor's vault secret.
    let built = builder
        .built
        .lock()
        .map(|built| built.clone())
        .unwrap_or_default();
    assert_eq!(built.len(), 1, "one logical turn resolves once");
    assert_eq!(built[0].0, descriptor.alias.as_str());
    assert_eq!(built[0].1, b"sk-e2e-fake-key");
    // The turn's usage is stamped with the selected account alias.
    assert!(
        usage_accounts
            .iter()
            .any(|account| account.as_ref().map(|alias| alias.as_str())
                == Some(descriptor.alias.as_str())),
        "the next fake turn must observe the selected alias in its usage: {usage_accounts:?}"
    );
    assert_eq!(fake.requests().len(), 1);

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}

// MUTATION CHECK (R10 step 9 compensation): remove the actor's
// `vault.delete` on a synchronous descriptor-save failure. Expected
// failure: the vault still holds the alias after the failed login below.
#[tokio::test]
async fn descriptor_save_failure_deletes_the_just_written_vault_alias_and_recovers() {
    let root = test_root("hacF");
    let config = DaemonConfig::new("profile-savefail", root.path().join("store"), root.path());
    let fixture = AccountFixture::new(Vec::new());
    fixture.descriptors.set_fail_saves(true);
    let task = ready_with_dependencies(&config, fixture.dependencies()).await;
    let mut client = control_client(&config).await;

    let reference = stage_secret(&mut client, "stage-sf", "sk-save-fail").await;
    let (code, retryable) = expect_error(
        request(
            &mut client,
            "req-sf-1",
            login_body("command-savefail", &reference, None),
        )
        .await,
    );
    assert_eq!(code, ERROR_CODE_PROVIDER_ERROR);
    assert!(
        retryable,
        "a save failure is a retryable infrastructure fault"
    );
    // The compensation ran: no orphaned vault alias, no descriptor.
    assert!(
        fixture
            .vault
            .list()
            .unwrap_or_else(|error| panic!("{error:?}"))
            .is_empty(),
        "the just-written vault alias must be deleted on descriptor-save failure"
    );
    assert!(fixture.descriptors.dump().is_empty());

    // The receipt stayed pending: once persistence heals, the SAME durable
    // command completes with a fresh stage.
    fixture.descriptors.set_fail_saves(false);
    let fresh = stage_secret(&mut client, "stage-sf-2", "sk-save-fail").await;
    let descriptor = expect_descriptor(
        request(
            &mut client,
            "req-sf-2",
            login_body("command-savefail", &fresh, None),
        )
        .await,
    );
    assert_eq!(descriptor.provider, "anthropic");
    assert_eq!(fixture.descriptors.dump().len(), 1);

    task.shutdown_handle().request("test complete");
    let _ = task.join().await;
}
