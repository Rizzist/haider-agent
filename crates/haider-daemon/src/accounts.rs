//! CHARTER — the daemon account seam (R7/R10): staged secrets, the
//! hand-off account actor, credential validation, recoverable
//! Keychain+descriptor commit, and the pending-login startup reconciliation.
//!
//! Laws owned here:
//!
//! - The connection HANDS LOGIN OFF and stays readable: `account.login_api`
//!   atomically claims the staged secret and `try_send`s it to the bounded
//!   account actor, which owns the long validation/commit and answers
//!   through the normal sink later. Nothing here is awaited inline on the
//!   connection task (R7).
//! - Once a login claims a stage, the COMMAND — not the connection — owns
//!   the secret for a bounded pending-command TTL; a retryable validation
//!   keeps it so the same command can retry without retyping; expiry or
//!   daemon restart wipes it and answers `restage_required`.
//! - Secrets live only in zeroizing memory, never in receipts, envelopes,
//!   logs, formatted errors, or descriptor JSON. Descriptor and vault calls
//!   use the same normalized public alias; physical vault-slot naming is not
//!   exposed on the wire.
//! - `accounts.json` and the Keychain cannot share one SQLite transaction:
//!   the pending receipt is the recovery protocol. Commit order is Keychain
//!   first, descriptor add/select + parent-fsynced save, then receipt
//!   finalization; a synchronous descriptor-save failure deletes the
//!   just-written vault alias. `reconcile_login_receipts` closes every
//!   crash boundary on the next start.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use haider_accounts::{
    AccountStore, CredentialSourceHealth, CredentialSourceKind, CredentialSourceRecord,
    CredentialSourceRegistry, JsonFileStore, MemoryVault, Resolver, RotationCallback,
    RotationDecision, RotationTrigger, SecretHandle, StoreLike, Vault, VaultRefreshLock,
};
use haider_core::{
    ACCOUNT_REMOVE_METHOD, ACCOUNT_SET_ACTIVE_METHOD, ACCOUNT_SET_DEFAULT_MODEL_METHOD,
    AccountAddClaim, AccountAddReceiptResponse, AccountAddReceiptRow, LoginClaim,
    LoginReceiptFailure, LoginReceiptResponse, LoginReceiptRow, ManagementClaim,
    ManagementReceiptRow, PROVIDER_CONFIGURE_METHOD, PROVIDER_REMOVE_METHOD,
    PROVIDER_SET_TRUST_METHOD,
};
use haider_core::{SqliteStoreHandle, StoreHandle};
use haider_protocol::EventPayload;
use haider_protocol::credential::{
    AccountIdentity, AccountPrincipal, AuthMethod, CredentialAttentionReason, CredentialDescriptor,
    CredentialStatus, RotationCause, RotationEvent,
};
use haider_protocol::envelope::{
    EventEnvelope, PromptRender, RawPayload, RenderTargets, SCHEMA_VERSION,
};
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::{CredentialAlias, DeviceId, EventId};
use haider_protocol::lockdown::{ProviderAuthChanged, ProviderTrustChanged};
use haider_provider::{
    ANTHROPIC_OAUTH_PROVIDER_NAME, ANTHROPIC_PROVIDER_NAME, AnthropicProvider,
    AnthropicTransportConfig, BEDROCK_PROVIDER_NAME, BUILTIN_PROVIDER_NAMES, CatalogError,
    CatalogSource, DEEPSEEK_BASE_URL, DEEPSEEK_PROVIDER_NAME, DiscoveredCatalog, DiscoveredModel,
    GEMINI_PROVIDER_NAME, GOOGLE_ANTIGRAVITY_PROVIDER_NAME, GROK_OAUTH_PROVIDER_NAME,
    GeminiProvider, HAIDER_CODE_BASE_URL, HAIDER_CODE_PROVIDER_NAME, KIMI_OAUTH_PROVIDER_NAME,
    Message, OPENAI_COMPATIBLE_PROVIDER_NAME, OPENAI_OAUTH_PROVIDER_NAME, OPENAI_PROVIDER_NAME,
    OpenAiCompatibleProvider, OpenAiProvider, OpenAiTransportConfig, PreparedTurn, Provider,
    ProviderError, ProviderErrorKind, ProviderStream, ToolDefinition, TurnRequest,
    VERTEX_PROVIDER_NAME, XAI_BASE_URL, XAI_PROVIDER_NAME, azure_openai_origin, discover_models,
};
use haider_rpc::{
    AccountSourceWire, ERROR_CODE_BUSY, ERROR_CODE_CREDENTIAL_MISSING, ERROR_CODE_INVALID_ARGUMENT,
    ERROR_CODE_PERMISSION_DENIED, ERROR_CODE_PROVIDER_ERROR, ERROR_CODE_PROVIDER_MODELS_UNKNOWN,
    ERROR_CODE_PROVIDER_REMOVE_REFUSED, ERROR_CODE_RESTAGE_REQUIRED, ERROR_CODE_REVISION_CONFLICT,
    ERROR_CODE_UNAUTHORIZED, ErrorData, ProviderApiFamilyWire, ProviderAuthRequirementWire,
    ProviderAvailabilityWire, ProviderProbeFailureWire, ProviderRemoveRefusalReasonWire,
    ProviderSummaryWire, ProviderTrustWire, RequestId, ResponseBody, StagePurpose, WireFrame,
};
use haider_store::ProviderModelCacheKey;
use subtle::ConstantTimeEq as _;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use zeroize::Zeroizing;

#[path = "accounts/catalog_accounts.rs"]
mod catalog_accounts;
#[path = "accounts/catalog_facts.rs"]
pub(crate) mod catalog_facts;
#[path = "accounts/lifecycle.rs"]
pub(crate) mod lifecycle;
use lifecycle::{
    AccountWrites, CatalogWrites, CredentialWrites, ModelWrites, ProviderWrites, SourceWrites,
};
#[path = "accounts/lifecycle_command.rs"]
mod lifecycle_command;
use catalog_accounts::{
    catalog_auth_failure_message, catalog_credential_failure_message,
    catalog_discovery_failure_message, discover_models_with_account, model_refresh_candidates,
    provider_has_other_usable_account,
};

#[cfg(test)]
use crate::oauth::PlatformClaudeNativeCredentialStore;
use crate::oauth::{
    ClaudeNativeCredentialAccess, ClaudeNativeCredentialFailure, ClaudeNativeCredentialStore,
    ClaudeNativeImportError, ClaudeNativeReadEvent, CredentialBroker, KIMI_DEVICE_ALIAS,
    OAuthCoordinator, OAuthCoordinatorConfig, OAuthImportMaterial, OAuthInferenceAuthMode,
    OAuthInferenceHeaderSet, OAuthProviderCatalog, OAuthReadyClaim, RefreshFenceRegistry,
    is_claude_native_owner_identity, load_claude_native_import_material,
    load_oauth_import_material_with_native, oauth_import_source_catalog, oauth_import_source_spec,
    sanctioned_inference,
};
use crate::provider_registry::{
    CachedProviderModelSource, JsonProviderRegistryStore, ProductionProviderEndpointValidator,
    ProviderConfigureInput, ProviderEndpointValidator, ProviderInventory, ProviderModelSourceLike,
    ProviderProfileV1, ProviderProvenance, ProviderRegistry, ProviderRegistryStoreLike,
    ProviderTargetV1, initial_provider_profiles,
};
use crate::session_hub::FrameSink;

/// Staged-secret and pending-login-command lifetime (R7/R10: five minutes).
pub(crate) const SECRET_TTL: Duration = Duration::from_secs(300);

/// Bounded account-actor admission; overflow answers typed `busy`.
const ACTOR_CAPACITY: usize = 8;
/// One catalog flight has a hard wall-clock bound even when an injected
/// discoverer or a future transport forgets to impose its own request limit.
const PROVIDER_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Outer bound for file-backed device discovery and its already-shorter native
/// credential lookup. This is one continuous worker deadline; timing out a
/// phase never grants the next phase a fresh budget.
const DEVICE_DISCOVERY_WORKER_TIMEOUT: Duration = Duration::from_secs(5);
/// Status reuses a completed metadata-only discovery briefly. Explicit
/// account discovery remains an immediate bounded refresh.
const STATUS_DEVICE_DISCOVERY_TTL: Duration = Duration::from_secs(30);
/// File notifications are bursty around atomic replacement. This bounded
/// delay folds the create/rename/write burst into one reconciliation.
const SOURCE_EVENT_COALESCE: Duration = Duration::from_millis(100);
const SOURCE_RECONCILE_BASE: Duration = Duration::from_secs(15);
const SOURCE_RECONCILE_JITTER_MAX_MS: u64 = 5_000;
const OAUTH_STAGE_MARKER: &[u8] = b"HAIDER_OAUTH_STAGE\x01";
const OAUTH_STAGE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn source_reconcile_period(profile_id: &str) -> Duration {
    let digest = blake3::hash(profile_id.as_bytes());
    let mut prefix = [0_u8; 8];
    prefix.copy_from_slice(&digest.as_bytes()[..8]);
    let jitter = u64::from_le_bytes(prefix) % (SOURCE_RECONCILE_JITTER_MAX_MS + 1);
    SOURCE_RECONCILE_BASE + Duration::from_millis(jitter)
}

struct CredentialSourceWatcher {
    task: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    initial_scan: watch::Receiver<bool>,
}

impl CredentialSourceWatcher {
    fn new(
        registry: &Arc<StdMutex<CredentialSourceRegistry>>,
        changed: watch::Sender<u64>,
    ) -> Self {
        let registry = Arc::clone(registry);
        #[cfg(test)]
        let (ready, initial_scan) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut observed = HashMap::new();
            let mut cadence = tokio::time::interval(Duration::from_millis(250));
            cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                cadence.tick().await;
                let records = registry
                    .lock()
                    .map(|registry| registry.records().to_vec())
                    .unwrap_or_default();
                let mut live = HashSet::new();
                for record in records.into_iter().filter(|record| record.enabled) {
                    live.insert(record.id.clone());
                    let fingerprint = source_file_fingerprint(&record);
                    if observed
                        .insert(record.id.clone(), fingerprint)
                        .is_some_and(|previous| previous != fingerprint)
                    {
                        changed.send_modify(|generation| {
                            *generation = generation.wrapping_add(1);
                        });
                    }
                }
                observed.retain(|source_id, _| live.contains(source_id));
                #[cfg(test)]
                ready.send_replace(true);
            }
        });
        Self {
            task,
            #[cfg(test)]
            initial_scan,
        }
    }
}

#[cfg(test)]
impl CredentialSourceWatcher {
    #[allow(clippy::expect_used)]
    async fn wait_for_initial_scan(&mut self) {
        while !*self.initial_scan.borrow_and_update() {
            self.initial_scan
                .changed()
                .await
                .expect("watcher remains live");
        }
    }
}

impl Drop for CredentialSourceWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceFileFingerprint {
    credential: Option<(u64, u128)>,
    config: Option<(u64, u128)>,
}

fn source_file_fingerprint(record: &CredentialSourceRecord) -> SourceFileFingerprint {
    fn stamp(path: &std::path::Path) -> Option<(u64, u128)> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some((metadata.len(), modified.as_nanos()))
    }
    SourceFileFingerprint {
        // The watcher and the reader resolve the SAME document, so a kind
        // whose credential does not live at the default relative path (a
        // Kimi Code endpoint slot) still wakes reconciliation on rotation.
        credential: crate::device_discovery::linked_credential_path(record)
            .ok()
            .as_deref()
            .and_then(stamp),
        config: stamp(&record.root.join("config.toml")),
    }
}

// ───────────────────────────── transport class ─────────────────────────────

/// Which transport a negotiated connection arrived over.
///
/// `Control` alone must never make raw-secret staging available to a future
/// remote transport (R7): `vault.stage`/`account.login_api` additionally
/// require [`ConnectionTransport::LocalSameUid`], which the UDS listener
/// grants only after its peer-UID gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTransport {
    /// Authenticated same-UID local UDS (peer UID verified before any byte).
    LocalSameUid,
    /// Any future remote transport (WebSocket): never secret-staging capable.
    Remote,
}

// ──────────────────────────── validator seam ───────────────────────────────

/// Identity facts a successful validation may report (display only).
#[derive(Debug, Clone)]
pub struct ValidatedIdentity {
    pub identity: String,
}

/// R10 step 8 taxonomy: 401 invalid key; 403 authenticated but not permitted
/// for the selected model/endpoint; everything else is "validation
/// unavailable" and retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationFailureKind {
    Unauthorized,
    PermissionDenied,
    Unavailable,
}

/// Typed validation failure; the message must never carry provider body or
/// key text into wire errors.
#[derive(Debug, Clone)]
pub struct ValidationError {
    pub kind: ValidationFailureKind,
    pub message: String,
}

/// Fake-injectable credential validator (tests never touch the network).
#[async_trait::async_trait]
pub trait CredentialValidator: Send + Sync {
    /// Whether this daemon can validate credentials for `provider`.
    fn supports(&self, provider: &str) -> bool;

    /// Proves the secret authenticates for `model` (a minimal, already-
    /// audited provider request), without persisting anything. `endpoint`
    /// carries the profile origin for endpoint-addressed providers (G4b:
    /// bedrock mantle, vertex); the fixed vendor endpoints ignore it.
    async fn validate(
        &self,
        provider: &str,
        model: &str,
        secret: &[u8],
        endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError>;
}

/// Anthropic-specific validator retained as a narrow injectable/live-smoke
/// seam. Production uses [`ProviderCredentialValidator`].
pub struct AnthropicValidator;

#[async_trait::async_trait]
impl CredentialValidator for AnthropicValidator {
    fn supports(&self, provider: &str) -> bool {
        provider == ANTHROPIC_PROVIDER_NAME
    }

    async fn validate(
        &self,
        provider: &str,
        model: &str,
        secret: &[u8],
        _endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        if provider != ANTHROPIC_PROVIDER_NAME {
            return Err(ValidationError {
                kind: ValidationFailureKind::Unavailable,
                message: format!("no validator for provider {provider}"),
            });
        }
        validate_provider_api_key(provider, model, secret, None).await
    }
}

/// Production API-key validator for provider-owned endpoints.
///
/// Endpoint-addressed compatible accounts join this dispatch when W5c carries
/// their `base_url` through the account-management command.
pub struct ProviderCredentialValidator;

#[async_trait::async_trait]
impl CredentialValidator for ProviderCredentialValidator {
    fn supports(&self, provider: &str) -> bool {
        matches!(
            provider,
            ANTHROPIC_PROVIDER_NAME
                | OPENAI_PROVIDER_NAME
                | GEMINI_PROVIDER_NAME
                | BEDROCK_PROVIDER_NAME
                | VERTEX_PROVIDER_NAME
                | DEEPSEEK_PROVIDER_NAME
                | HAIDER_CODE_PROVIDER_NAME
                | XAI_PROVIDER_NAME
        )
    }

    async fn validate(
        &self,
        provider: &str,
        model: &str,
        secret: &[u8],
        endpoint: Option<&str>,
    ) -> Result<ValidatedIdentity, ValidationError> {
        if !self.supports(provider) {
            return Err(ValidationError {
                kind: ValidationFailureKind::Unavailable,
                message: format!("no validator for provider {provider}"),
            });
        }
        if provider == DEEPSEEK_PROVIDER_NAME {
            validate_deepseek_api_key(secret).await
        } else if provider == HAIDER_CODE_PROVIDER_NAME {
            crate::haider_code_plan::validate_api_key(secret).await
        } else if provider == XAI_PROVIDER_NAME {
            validate_xai_api_key(secret).await
        } else {
            validate_provider_api_key(provider, model, secret, endpoint).await
        }
    }
}

async fn validate_xai_api_key(secret: &[u8]) -> Result<ValidatedIdentity, ValidationError> {
    validate_openai_compatible_catalog_key(secret, CatalogSource::XaiApi, "xAI", "xai api key")
        .await
}

async fn validate_openai_compatible_catalog_key(
    secret: &[u8],
    source: CatalogSource,
    display_name: &str,
    identity: &str,
) -> Result<ValidatedIdentity, ValidationError> {
    let secret = std::str::from_utf8(secret).map_err(|_| ValidationError {
        kind: ValidationFailureKind::Unauthorized,
        message: format!("{display_name} API key is not valid UTF-8"),
    })?;
    discover_models(source, Some(secret), None)
        .await
        .map_err(|error| {
            let kind = match &error {
                CatalogError::Unavailable { reason } if reason.contains("(401)") => {
                    ValidationFailureKind::Unauthorized
                }
                CatalogError::Unauthorized => ValidationFailureKind::Unauthorized,
                CatalogError::Unavailable { reason } if reason.contains("(403)") => {
                    ValidationFailureKind::PermissionDenied
                }
                CatalogError::NotModified
                | CatalogError::Unavailable { .. }
                | CatalogError::Unsupported { .. }
                | CatalogError::Transport { .. }
                | CatalogError::InvalidBody { .. }
                | CatalogError::Empty => ValidationFailureKind::Unavailable,
            };
            ValidationError {
                kind,
                message: format!("{display_name} credential validation could not read /models"),
            }
        })?;
    Ok(ValidatedIdentity {
        identity: identity.to_owned(),
    })
}

/// DeepSeek key validation uses the same fixed-origin catalog source as
/// model refresh. A successful authenticated `/models` response proves the
/// key without spending tokens on a synthetic chat turn.
async fn validate_deepseek_api_key(secret: &[u8]) -> Result<ValidatedIdentity, ValidationError> {
    let secret = std::str::from_utf8(secret).map_err(|_| ValidationError {
        kind: ValidationFailureKind::Unauthorized,
        message: "DeepSeek API key is not valid UTF-8".to_owned(),
    })?;
    discover_models(CatalogSource::DeepSeekApi, Some(secret), None)
        .await
        .map_err(|error| {
            let kind = match &error {
                CatalogError::Unavailable { reason } if reason.contains("(401)") => {
                    ValidationFailureKind::Unauthorized
                }
                CatalogError::Unauthorized => ValidationFailureKind::Unauthorized,
                CatalogError::Unavailable { reason } if reason.contains("(403)") => {
                    ValidationFailureKind::PermissionDenied
                }
                CatalogError::NotModified
                | CatalogError::Unavailable { .. }
                | CatalogError::Unsupported { .. }
                | CatalogError::Transport { .. }
                | CatalogError::InvalidBody { .. }
                | CatalogError::Empty => ValidationFailureKind::Unavailable,
            };
            ValidationError {
                kind,
                message: "DeepSeek credential validation could not read /models".to_owned(),
            }
        })?;
    Ok(ValidatedIdentity {
        identity: "deepseek api key".to_owned(),
    })
}

async fn validate_provider_api_key(
    provider: &str,
    model: &str,
    secret: &[u8],
    endpoint: Option<&str>,
) -> Result<ValidatedIdentity, ValidationError> {
    // Mint a SecretHandle through the vault seam (its constructor is
    // deliberately vault-only); the roundtrip vault is dropped and
    // zeroed immediately after.
    let staging = MemoryVault::default();
    let alias = CredentialAlias::new("login-validation");
    let handle = staging
        .lifecycle_put(&alias, secret)
        .and_then(|()| staging.resolve(&alias))
        .map_err(|error| ValidationError {
            kind: ValidationFailureKind::Unavailable,
            message: format!("validation staging failed: {}", error.message),
        })?;
    let missing_endpoint = || ValidationError {
        kind: ValidationFailureKind::Unavailable,
        message: format!("provider {provider} has no configured endpoint to validate against"),
    };
    let adapter: Arc<dyn Provider> = match provider {
        ANTHROPIC_PROVIDER_NAME => {
            Arc::new(AnthropicProvider::new(handle, model).map_err(map_provider_error)?)
        }
        OPENAI_PROVIDER_NAME => {
            Arc::new(OpenAiProvider::new(handle, model).map_err(map_provider_error)?)
        }
        GEMINI_PROVIDER_NAME => {
            Arc::new(GeminiProvider::new(handle, model).map_err(map_provider_error)?)
        }
        // G4b: the enterprise anthropic surfaces validate against the
        // PROFILE endpoint through the same shape-pinned constructors the
        // turn path uses (LB2/LV1 authority — never a second URL builder).
        BEDROCK_PROVIDER_NAME => Arc::new(
            AnthropicProvider::new_endpoint(handle, model, endpoint.ok_or_else(missing_endpoint)?)
                .map_err(map_provider_error)?,
        ),
        VERTEX_PROVIDER_NAME => Arc::new(
            AnthropicProvider::new_vertex(handle, model, endpoint.ok_or_else(missing_endpoint)?)
                .map_err(map_provider_error)?,
        ),
        _ => {
            return Err(ValidationError {
                kind: ValidationFailureKind::Unavailable,
                message: format!("no validator for provider {provider}"),
            });
        }
    };
    let request = TurnRequest {
        messages: vec![Message::user_text("ping")],
        model: model.to_owned(),
        max_tokens: 1,
        system_prompt: None,
        tools: Vec::new(),
        attachments: Vec::new(),
        cache_metadata: None,
        tool_result_image_projection: Default::default(),
    };
    let mut stream = adapter
        .stream_turn(request)
        .await
        .map_err(map_provider_error)?;
    match stream.recv().await {
        // Any event at all proves the request authenticated; the drop
        // below cancels/drains the stream safely.
        Some(Ok(_)) | None => Ok(ValidatedIdentity {
            identity: format!("{provider} api key"),
        }),
        Some(Err(error)) => Err(map_provider_error(error)),
    }
}

/// A custom OpenAI-compatible or Anthropic Messages profile's login target:
/// its stored origin, declared default model, and wire family. `None` for
/// fixed providers whose validator retains authority.
fn custom_login_target(
    management: Option<&ManagementSnapshot>,
    provider: &str,
) -> Option<(String, Option<String>, ProviderApiFamilyWire)> {
    if BUILTIN_PROVIDER_NAMES.contains(&provider) {
        return None;
    }
    let view = management?.read()?;
    let profile = view
        .providers
        .into_iter()
        .find(|profile| profile.provider == provider)?;
    if !matches!(
        profile.api_family,
        ProviderApiFamilyWire::OpenAiChatCompletions | ProviderApiFamilyWire::AnthropicMessages
    ) {
        return None;
    }
    // Fixed compatible builtins are excluded above. For the generic
    // compatible card, family + endpoint identifies custom rows without a
    // provenance field on the wire.
    let origin = profile.endpoint?;
    // A fresh credential must not inherit the previous account's fetched
    // default, even as a validation/receipt hint. Explicit deployments are
    // user configuration and can still supply their wire spelling.
    let configured_default = profile.default_model.filter(|model| {
        profile.model_details.iter().any(|row| {
            row.name == *model && row.source == Some(haider_rpc::ModelDetailSourceWire::Configured)
        })
    });
    Some((origin, configured_default, profile.api_family))
}

/// An enterprise builtin's login target (G4b): the bedrock/vertex profile's
/// STORED endpoint plus its declared default model, so the key validates
/// against the exact origin and model spelling it will serve
/// (`anthropic.claude-fable-5` on the mantle — never the global vendor
/// default). `None` for every other provider AND for a vertex profile whose
/// card has not yet supplied an endpoint.
fn enterprise_login_target(
    management: Option<&ManagementSnapshot>,
    provider: &str,
) -> Option<(String, Option<String>)> {
    if !matches!(provider, BEDROCK_PROVIDER_NAME | VERTEX_PROVIDER_NAME) {
        return None;
    }
    let view = management?.read()?;
    let profile = view
        .providers
        .into_iter()
        .find(|profile| profile.provider == provider)?;
    let origin = profile.endpoint?;
    Some((origin, profile.default_model))
}

fn accept_configured_custom_key(
    provider: &str,
    secret: &[u8],
) -> Result<ValidatedIdentity, ValidationError> {
    let key = std::str::from_utf8(secret).map_err(|_| ValidationError {
        kind: ValidationFailureKind::Unauthorized,
        message: "custom provider API key is not valid UTF-8".to_owned(),
    })?;
    if key.trim().is_empty() || key.chars().any(char::is_control) {
        return Err(ValidationError {
            kind: ValidationFailureKind::Unauthorized,
            message: "custom provider API key must be non-empty and contain no control characters"
                .to_owned(),
        });
    }
    Ok(ValidatedIdentity {
        identity: format!("{provider} api key"),
    })
}

/// Legacy validation seam retained for its transport-classification tests.
/// Credential mutations no longer call it: `/models` is post-commit work.
#[cfg(test)]
async fn validate_custom_provider_key(
    origin: &str,
    provider: &str,
    api_family: ProviderApiFamilyWire,
    secret: &[u8],
) -> Result<ValidatedIdentity, ValidationError> {
    let secret = std::str::from_utf8(secret).map_err(|_| ValidationError {
        kind: ValidationFailureKind::Unauthorized,
        message: "custom provider API key is not valid UTF-8".to_owned(),
    })?;
    let source = match api_family {
        ProviderApiFamilyWire::OpenAiChatCompletions => CatalogSource::OpenAiCompatible {
            origin: origin.to_owned(),
        },
        ProviderApiFamilyWire::AnthropicMessages => CatalogSource::AnthropicCompatible {
            origin: origin.to_owned(),
        },
        _ => {
            return Err(ValidationError {
                kind: ValidationFailureKind::Unavailable,
                message: "custom provider API family cannot validate an API key".to_owned(),
            });
        }
    };
    discover_models(source, Some(secret), None)
        .await
        .map_err(|error| ValidationError {
            kind: if matches!(error, CatalogError::Unauthorized) {
                ValidationFailureKind::Unauthorized
            } else {
                ValidationFailureKind::Unavailable
            },
            message: "custom provider credential validation could not read /v1/models".to_owned(),
        })?;
    Ok(ValidatedIdentity {
        identity: format!("{provider} api key"),
    })
}

fn map_provider_error(error: haider_provider::ProviderError) -> ValidationError {
    let kind = match error.kind {
        ProviderErrorKind::Authentication => ValidationFailureKind::Unauthorized,
        ProviderErrorKind::PermissionDenied => ValidationFailureKind::PermissionDenied,
        _ => ValidationFailureKind::Unavailable,
    };
    ValidationError {
        kind,
        // Deliberately the adapter's typed kind, not the provider body.
        message: format!("credential validation reported {:?}", error.kind),
    }
}

// ─────────────────────────── daemon dependencies ────────────────────────────

/// Whether this daemon has a working secret vault (R10: the W3c gate is
/// macOS; storing plaintext or silently falling back to an environment
/// variable is rejected).
#[derive(Clone)]
pub enum VaultProvision {
    Available(Arc<dyn Vault>),
    /// Resolve to the profile's file vault during `initialize` (it owns the
    /// store dir). The default on every platform since W5f-4.
    PlatformDefault,
    Unsupported,
}

impl VaultProvision {
    /// Platform default (W5f-4): the profile's on-disk [`FileVault`], on
    /// every platform. The macOS Keychain default was retired — every
    /// haider build is ad-hoc-signed, so the Keychain saw a fresh app each
    /// release and prompted for the login-keychain PASSWORD from a binary
    /// the user could not identify.
    #[must_use]
    pub fn platform_default() -> Self {
        Self::PlatformDefault
    }
}

/// Injectable account machinery (production defaults; tests swap pieces).
#[derive(Clone)]
pub struct AccountsDependencies {
    pub vault: VaultProvision,
    pub validator: Arc<dyn CredentialValidator>,
    /// Descriptor persistence override; `None` uses
    /// `<store_dir>/accounts.json` behind the profile lock.
    pub descriptor_store: Option<Arc<dyn StoreLike>>,
    /// Release-owned OAuth registrations. Production defaults to the
    /// intentionally empty sanctioned catalog; tests inject only loopback
    /// fake registrations.
    pub oauth_catalog: OAuthProviderCatalog,
    pub oauth_coordinator: OAuthCoordinatorConfig,
    /// Validates custom provider origins on the account actor's owned task.
    pub provider_endpoint_validator: Arc<dyn ProviderEndpointValidator>,
    /// Model-list transport seam. Production uses the provider's guarded
    /// HTTP client; tests can record a forbidden catalog independently of
    /// the inference adapter.
    pub model_discoverer: Option<Arc<dyn ProviderModelDiscoverer>>,
    /// G4b (LV2): the `gcloud auth print-access-token` shell-out behind the
    /// vertex gcloud device import and its auth-failure refresh. Tests
    /// inject scripted sources; production shells out.
    pub gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
}

impl Default for AccountsDependencies {
    fn default() -> Self {
        Self {
            vault: VaultProvision::platform_default(),
            validator: Arc::new(ProviderCredentialValidator),
            descriptor_store: None,
            oauth_catalog: OAuthProviderCatalog::default(),
            oauth_coordinator: OAuthCoordinatorConfig::default(),
            provider_endpoint_validator: Arc::new(ProductionProviderEndpointValidator),
            model_discoverer: None,
            gcloud: Arc::new(crate::gcloud::GcloudCli),
        }
    }
}

/// The one descriptor-store shape the daemon owns.
enum DescriptorStore {
    Json(JsonFileStore),
    Injected(Arc<dyn StoreLike>),
}

// ─────────────────────────── staged secrets ────────────────────────────────

/// One staged secret in connection-scoped memory (never durable).
struct StagedSecret {
    stage_id: String,
    digest: [u8; 32],
    purpose: StagePurpose,
    secret: Zeroizing<Vec<u8>>,
    staged_at: Instant,
    reference: String,
    expires_at_ms: u64,
}

/// Connection-scoped stage store: wiped on disconnect/close; entries expire
/// after [`SECRET_TTL`]; references are random, single-use, and scoped to
/// this connection and daemon instance.
#[derive(Default)]
pub(crate) struct StagedSecrets {
    entries: Arc<StdMutex<Vec<StagedSecret>>>,
}

/// Typed staging failure mapped by the rpc layer.
#[derive(Debug)]
pub(crate) enum StageError {
    /// Same `stage_id` with different bytes/purpose.
    Mismatch,
    /// Randomness failure.
    Mint(String),
}

impl StagedSecrets {
    /// Stages (or re-acknowledges) one secret; same id + same bytes returns
    /// the same reference (same-connection retry dedupe).
    pub(crate) fn stage(
        &mut self,
        stage_id: &str,
        purpose: StagePurpose,
        secret_bytes: &[u8],
    ) -> Result<(String, u64), StageError> {
        self.sweep_expired();
        let digest = *blake3::hash(secret_bytes).as_bytes();
        let mut entries = lock_staged_entries(&self.entries);
        if let Some(existing) = entries.iter().find(|entry| entry.stage_id == stage_id) {
            if existing.digest == digest && existing.purpose == purpose {
                return Ok((existing.reference.clone(), existing.expires_at_ms));
            }
            return Err(StageError::Mismatch);
        }
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|error| StageError::Mint(error.to_string()))?;
        let mut reference = String::with_capacity(42);
        reference.push_str("vaultref-");
        for byte in random {
            use std::fmt::Write as _;
            let _ = write!(&mut reference, "{byte:02x}");
        }
        let expires_at_ms = unix_ms_after(SECRET_TTL);
        let staged_at = Instant::now();
        entries.push(StagedSecret {
            stage_id: stage_id.to_owned(),
            digest,
            purpose,
            secret: Zeroizing::new(secret_bytes.to_vec()),
            staged_at,
            reference: reference.clone(),
            expires_at_ms,
        });
        drop(entries);
        self.schedule_expiry(staged_at);
        Ok((reference, expires_at_ms))
    }

    /// Atomically claims one reference: single-use, purpose-checked by the
    /// caller. `None` covers unknown, already-claimed, and expired alike.
    pub(crate) fn claim(&mut self, reference: &str) -> Option<(StagePurpose, Zeroizing<Vec<u8>>)> {
        self.sweep_expired();
        let mut entries = lock_staged_entries(&self.entries);
        let index = entries
            .iter()
            .position(|entry| entry.reference == reference)?;
        let entry = entries.swap_remove(index);
        Some((entry.purpose, entry.secret))
    }

    /// Borrows a zeroizing copy for a preflight while retaining the original
    /// stage for its single consuming operation. This is intentionally
    /// narrower than `claim`: only `provider.configure` model discovery uses
    /// it before `account.login_api` consumes the same reference.
    pub(crate) fn probe(&mut self, reference: &str) -> Option<(StagePurpose, Zeroizing<Vec<u8>>)> {
        self.sweep_expired();
        let entries = lock_staged_entries(&self.entries);
        let entry = entries.iter().find(|entry| entry.reference == reference)?;
        Some((entry.purpose, Zeroizing::new(entry.secret.to_vec())))
    }

    fn sweep_expired(&mut self) {
        lock_staged_entries(&self.entries).retain(|entry| entry.staged_at.elapsed() < SECRET_TTL);
    }

    /// Schedule the storage release itself. The weak reference makes
    /// disconnect/close authoritative: the timer cannot keep connection-owned
    /// secrets alive. Lazy sweeps remain a defense-in-depth clock check.
    fn schedule_expiry(&self, staged_at: Instant) {
        let entries = Arc::downgrade(&self.entries);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let _expiry_task = runtime.spawn(async move {
            tokio::time::sleep_until(staged_at + SECRET_TTL).await;
            let Some(entries) = entries.upgrade() else {
                return;
            };
            lock_staged_entries(&entries).retain(|entry| entry.staged_at.elapsed() < SECRET_TTL);
        });
    }

    #[cfg(test)]
    fn resident_entry_count(&self) -> usize {
        lock_staged_entries(&self.entries).len()
    }
}

fn lock_staged_entries(
    entries: &StdMutex<Vec<StagedSecret>>,
) -> std::sync::MutexGuard<'_, Vec<StagedSecret>> {
    entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_ms_after(delta: Duration) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .saturating_add(delta.as_millis())
        .try_into()
        .unwrap_or(u64::MAX)
}

// ───────────────────────── canonical login identity ─────────────────────────

/// Canonical `request_json` of the durable login command (R7): the semantic
/// provider/resolved-model/global-alias operation (the legacy field name
/// `physical_alias` now stores that logical alias for receipt compatibility)
/// and deliberately NOT the ephemeral vault reference or any secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LoginIdentity {
    pub provider: String,
    pub resolved_model: String,
    pub display_alias: Option<String>,
    pub physical_alias: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_existing: bool,
}

impl LoginIdentity {
    pub(crate) fn canonical_json(&self) -> Result<String, HaiderError> {
        serde_json::to_string(self).map_err(|error| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("cannot encode login coordinates: {error}"),
                false,
            )
        })
    }
}

/// Stable physical Keychain/vault alias: profile-namespaced (R10) and
/// command-derived, so identical display aliases in two profiles resolve
/// distinct secrets and a login retry recomputes the same alias.
#[cfg(test)]
pub(crate) fn physical_alias(profile_id: &str, provider: &str, command_id: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"haider-login-alias-v1\n");
    hasher.update(profile_id.as_bytes());
    hasher.update(b"\n");
    hasher.update(provider.as_bytes());
    hasher.update(b"\n");
    hasher.update(command_id.as_bytes());
    let digest = hasher.finalize().to_hex();
    format!("{provider}-{}", &digest.as_str()[..32])
}

fn canonical_api_alias(provider: &str, command_id: &str) -> String {
    let provider = provider
        .bytes()
        .map(|byte| {
            let byte = byte.to_ascii_lowercase();
            if byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte) {
                char::from(byte)
            } else {
                '-'
            }
        })
        .collect::<String>();
    let provider = provider.trim_matches(['.', '_', '-']);
    let provider = if provider.is_empty() {
        "provider"
    } else {
        provider
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"haider-account-api-alias-v1\n");
    hasher.update(command_id.as_bytes());
    let digest = hasher.finalize().to_hex();
    let prefix_len = provider.len().min(46);
    format!("{}-api-{}", &provider[..prefix_len], &digest.as_str()[..12])
}

fn normalize_account_alias(alias: &str) -> Result<String, HaiderError> {
    let alias = alias.trim().to_ascii_lowercase();
    let bytes = alias.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte))
    {
        return Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            "account alias must match [a-z0-9][a-z0-9._-]{0,63}",
            false,
        ));
    }
    Ok(alias)
}

// ─────────────────────────────── the actor ──────────────────────────────────

/// Shared, read-only descriptor view for `account.list` (updated by the
/// actor after every committed mutation; readers never touch the JSON store,
/// preserving its single-writer assumption).
pub(crate) type AccountsSnapshot = Arc<StdMutex<Vec<CredentialDescriptor>>>;
pub(crate) type AccountSourcesSnapshot = Arc<StdMutex<Vec<AccountSourceWire>>>;

/// One atomically published management read view. RPC reads take this single
/// lock so account/provider data can never be paired with another revision.
#[derive(Clone)]
pub(crate) struct ManagementSnapshot {
    inner: Arc<StdMutex<ManagementView>>,
    /// Latest published revision, for watchers. A change SIGNAL rather than a
    /// delta stream: the management view is small and already revision
    /// stamped, so a watcher re-reads `account.list` on notice instead of the
    /// daemon duplicating the snapshot onto the wire — which also sidesteps
    /// the removal-reconciliation problem that forces roster watchers to
    /// occasionally re-list.
    changes: watch::Sender<u64>,
    catalog_evidence: Arc<StdMutex<Option<CatalogEvidenceContext>>>,
    #[cfg(test)]
    catalog_models:
        Arc<StdMutex<Option<Arc<dyn crate::provider_registry::ProviderModelSourceLike>>>>,
}

#[derive(Clone)]
struct CatalogEvidenceContext {
    profile: String,
    cache: crate::provider_registry::CatalogEvidenceCache,
    lifecycle: Option<lifecycle::Authority>,
}

impl CatalogEvidenceContext {
    fn project(
        &self,
        descriptors: &[CredentialDescriptor],
        profiles: &HashMap<String, ProviderProfileV1>,
    ) -> HashMap<ProviderModelCacheKey, crate::provider_registry::CatalogEvidenceV1> {
        let evidence = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        descriptors
            .iter()
            .filter_map(|descriptor| {
                let profile = profiles.get(&descriptor.provider)?;
                let producer =
                    catalog_producer_for_profile(&self.profile, profile, Some(descriptor))?;
                producer.alias.as_ref()?;
                let row = evidence
                    .negative
                    .get(&catalog_evidence_scope(&producer))
                    .filter(|row| row.is_for_provider(&descriptor.provider))?
                    .clone();
                Some((producer.cache_key, row))
            })
            .collect()
    }
}

#[derive(Clone, Default)]
pub(crate) struct ManagementView {
    /// In-memory publication sequence, including changes at the same durable revision.
    publication: u64,
    pub revision: u64,
    pub descriptors: Vec<CredentialDescriptor>,
    pub providers: Vec<ProviderSummaryWire>,
    pub catalog_owners: HashMap<String, ProviderModelCacheKey>,
    /// Registry configuration rebuilds the entire summary after foreign
    /// catalog removal, including defaults, availability and configured rows.
    pub catalog_profiles: HashMap<String, ProviderProfileV1>,
    /// Exact-facts generation used by a quota read; absent on management reads.
    pub(crate) catalog_generation: Option<u64>,
    /// Exact producer's negative evidence, frozen at this revision.
    catalog_evidence: HashMap<ProviderModelCacheKey, crate::provider_registry::CatalogEvidenceV1>,
}

/// A catalog check can cross a later run-ownership read only while this
/// publication remains current. This witness is process-local, never saved.
#[derive(Clone, Default)]
pub(crate) struct ManagementPublication {
    snapshot: Option<ManagementSnapshot>,
    publication: u64,
    catalog_generation: Option<u64>,
}

impl std::fmt::Debug for ManagementPublication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManagementPublication")
            .field("publication", &self.publication)
            .finish_non_exhaustive()
    }
}

impl ManagementPublication {
    pub(crate) fn is_current(&self) -> bool {
        self.snapshot.as_ref().is_none_or(|snapshot| {
            snapshot.inspect(|view| view.publication == self.publication) == Some(true)
                && self
                    .catalog_generation
                    .is_none_or(|generation| snapshot.catalog_generation() == Some(generation))
        })
    }
}

impl ManagementView {
    /// Management inventories describe each provider's active account.
    pub(crate) fn scope_catalogs_for_active_accounts(&mut self) {
        self.scope_catalogs(None);
    }

    pub(crate) fn scope_catalogs_for_session(
        &mut self,
        provider: &str,
        account_alias: Option<&str>,
    ) {
        self.scope_catalogs(account_alias.map(|alias| (provider, alias)));
    }

    fn scope_catalogs(&mut self, pinned_account: Option<(&str, &str)>) {
        let providers = self
            .providers
            .iter()
            .map(|summary| summary.provider.clone())
            .collect::<Vec<_>>();
        for target in providers {
            let alias = pinned_account
                .filter(|(provider, _)| *provider == target)
                .map(|(_, alias)| alias);
            self.scope_catalog_for_account(&target, alias);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_negative_catalog_evidence(&self, key: &ProviderModelCacheKey) -> bool {
        self.catalog_evidence.contains_key(key)
    }

    /// Fact ownership comes from the configured catalog source. A shared
    /// catalog can still bind a serving incarnation in its admission scope.
    fn catalog_uses_account_facts(&self, provider: &str) -> Option<bool> {
        let summary = self
            .providers
            .iter()
            .find(|summary| summary.provider == provider)?;
        Some(self.catalog_profiles.get(provider).map_or_else(
            || summary.catalog_is_account_scoped(),
            |profile| {
                crate::provider_registry::catalog_source_for_profile(profile).is_some_and(
                    |(_, auth)| {
                        matches!(
                            auth,
                            ProviderAuthRequirementWire::ApiKey
                                | ProviderAuthRequirementWire::OAuth
                        )
                    },
                )
            },
        ))
    }

    pub(crate) fn catalog_key_for_account(
        &self,
        provider: &str,
        account_alias: Option<&str>,
    ) -> Option<ProviderModelCacheKey> {
        if !self.catalog_uses_account_facts(provider)? {
            return Some(ProviderModelCacheKey::public(provider));
        }
        self.descriptors
            .iter()
            .find(|descriptor| {
                descriptor.provider == provider
                    && account_alias.map_or(descriptor.active, |alias| {
                        descriptor.alias.as_str() == alias
                    })
            })
            .map(|descriptor| ProviderModelCacheKey::for_account(provider, descriptor))
    }

    /// Scope both admission rows and model metadata to the account that will
    /// serve the request. Public and maintained catalogs have no account owner.
    /// Returns the resolved alias for discovery only; this does not pin a session.
    pub(crate) fn scope_catalog_for_account(
        &mut self,
        provider: &str,
        account_alias: Option<&str>,
    ) -> Option<CredentialAlias> {
        let summary = self
            .providers
            .iter_mut()
            .find(|row| row.provider == provider)?;
        let account_scoped = summary.catalog_is_account_scoped()
            || summary.catalog_scope.as_ref().is_some_and(|scope| {
                scope.target_incarnation.is_some() || scope.account_incarnation.is_some()
            });
        if !account_scoped {
            return account_alias.map(CredentialAlias::new);
        }
        let descriptor = self.descriptors.iter().find(|descriptor| {
            descriptor.provider == provider
                && account_alias.map_or(descriptor.active, |alias| {
                    descriptor.alias.as_str() == alias
                })
        });
        if let Some(profile) = self.catalog_profiles.get(provider)
            && crate::provider_registry::catalog_source_for_profile(profile)
                .is_none_or(|(_, auth)| auth == ProviderAuthRequirementWire::None)
        {
            // Changing the serving account cannot relabel the shared facts'
            // source. Only the account-catalog writer publishes a new source.
            let source_key = summary
                .catalog_scope
                .as_ref()
                .and_then(|scope| scope.source_key.clone());
            summary.catalog_scope = catalog_scope_for_descriptor(profile, descriptor);
            if let Some(scope) = summary.catalog_scope.as_mut() {
                scope.source_key = source_key;
            }
            return descriptor.map(|row| row.alias.clone());
        }
        let expected =
            descriptor.map(|descriptor| ProviderModelCacheKey::for_account(provider, descriptor));
        let owned = expected.as_ref().is_some_and(|key| {
            self.catalog_owners.get(provider) == Some(key)
                || descriptor.is_some_and(|descriptor| {
                    summary.catalog_scope.as_ref().is_some_and(|scope| {
                        scope.account_alias.as_deref() == Some(descriptor.alias.as_str())
                            && scope.account_incarnation == Some(descriptor.incarnation)
                            && AccountsProviderFactory::descriptor_catalog_key(
                                summary,
                                Some(descriptor),
                            )
                            .as_ref()
                                == Some(&scope.key)
                    })
                })
        });
        let credential_ready = descriptor.is_some_and(|descriptor| {
            matches!(
                descriptor.status,
                CredentialStatus::Ok | CredentialStatus::Limited { .. }
            )
        });
        if let Some(evidence) = expected
            .as_ref()
            .and_then(|key| self.catalog_evidence.get(key))
            && let Some(profile) = self.catalog_profiles.get(provider)
        {
            *summary = crate::provider_registry::project_inventory_summary(
                profile,
                evidence.inventory(),
                credential_ready,
            );
            summary.catalog_scope = catalog_scope_for_descriptor(profile, descriptor);
            self.catalog_owners.remove(provider);
        } else if !owned
            && (matches!(
                summary.inventory,
                haider_rpc::ModelInventoryWire::Fetched { .. }
                    | haider_rpc::ModelInventoryWire::Stale { .. }
            ) || summary.catalog_scope.is_some())
        {
            if let Some(profile) = self.catalog_profiles.get(provider) {
                *summary =
                    crate::provider_registry::summary_without_discovery(profile, credential_ready);
                summary.catalog_scope = catalog_scope_for_descriptor(profile, descriptor);
                // An explicit unlisted wire ID does not borrow a fetched row.
                // Keep that advisory route usable for a credential-ready owner;
                // configured deployments still need their own catalog eligibility.
                if summary.inventory_authority == haider_rpc::ModelInventoryAuthorityWire::Advisory
                    && summary.configured_models.is_empty()
                    && summary.enabled
                    && summary.api_family != ProviderApiFamilyWire::Unknown
                    && summary.endpoint.is_some()
                    && credential_ready
                {
                    summary.availability = ProviderAvailabilityWire::Available;
                    summary.availability_reason = None;
                }
            } else {
                // Injected snapshots may omit registry configuration. They
                // can retain only independently maintained facts, never any
                // default, availability or detail derived from foreign rows.
                summary.model_details =
                    crate::provider_registry::maintained_model_details(provider);
                summary.models = summary
                    .model_details
                    .iter()
                    .map(|detail| detail.name.clone())
                    .collect();
                summary.default_model = summary.models.first().cloned();
                let available = summary.enabled
                    && summary.api_family != ProviderApiFamilyWire::Unknown
                    && (!summary.models.is_empty()
                        || summary.inventory_authority
                            == haider_rpc::ModelInventoryAuthorityWire::Advisory)
                    && summary.endpoint.is_some()
                    && credential_ready;
                summary.availability = if available {
                    ProviderAvailabilityWire::Available
                } else {
                    ProviderAvailabilityWire::Unavailable
                };
                summary.availability_reason = (!available)
                    .then(|| "model inventory needs a refresh for the selected account".to_owned());
            }
            self.catalog_owners.remove(provider);
            summary.inventory = haider_rpc::ModelInventoryWire::NeverFetched;
        }
        descriptor
            .map(|descriptor| descriptor.alias.clone())
            .or_else(|| account_alias.map(CredentialAlias::new))
    }
}

impl ManagementSnapshot {
    pub(crate) fn new(
        revision: u64,
        descriptors: Vec<CredentialDescriptor>,
        providers: Vec<ProviderSummaryWire>,
    ) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(ManagementView {
                publication: 0,
                revision,
                descriptors,
                providers,
                catalog_owners: HashMap::new(),
                catalog_profiles: HashMap::new(),
                catalog_evidence: HashMap::new(),
                catalog_generation: None,
            })),
            changes: watch::Sender::new(revision),
            catalog_evidence: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            catalog_models: Arc::new(StdMutex::new(None)),
        }
    }

    fn bind_catalog_evidence(&self, config: &AccountActorConfig) {
        #[cfg(test)]
        {
            *self
                .catalog_models
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(config.providers.catalog_model_source());
        }
        *self
            .catalog_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CatalogEvidenceContext {
            profile: config.profile_id.clone(),
            cache: config.providers.catalog_evidence_cache(),
            lifecycle: None,
        });
        if let Ok(mut view) = self.inner.lock() {
            view.publication = view.publication.wrapping_add(1);
            view.catalog_profiles = config.providers.catalog_profiles();
            view.catalog_evidence =
                self.project_catalog_evidence(&view.descriptors, &view.catalog_profiles);
        }
    }

    fn project_catalog_evidence(
        &self,
        descriptors: &[CredentialDescriptor],
        profiles: &HashMap<String, ProviderProfileV1>,
    ) -> HashMap<ProviderModelCacheKey, crate::provider_registry::CatalogEvidenceV1> {
        let context = self
            .catalog_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(context) = context else {
            return HashMap::new();
        };
        context.project(descriptors, profiles)
    }

    /// Observe published revisions. The current value is the revision at
    /// subscription time, so a watcher that races a mutation sees it as a
    /// change rather than missing it.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub(crate) fn read(&self) -> Option<ManagementView> {
        self.inner.lock().ok().map(|view| {
            let mut view = view.clone();
            let now = unix_ms_after(Duration::ZERO);
            for provider in &mut view.providers {
                provider.project_inventory_at_time(now, &view.descriptors);
            }
            view
        })
    }

    /// Raw catalog facts retain whether the account actually declared a limit;
    /// public management rows may fill missing values from maintained tables.
    #[cfg(test)]
    pub(crate) fn catalog_inventory(
        &self,
        provider: &str,
    ) -> Option<crate::provider_registry::ProviderInventory> {
        let source = { self.catalog_models.lock().ok()?.clone()? };
        Some(source.inventory(provider))
    }

    pub(crate) fn publication(&self, view: &ManagementView) -> ManagementPublication {
        ManagementPublication {
            snapshot: Some(self.clone()),
            publication: view.publication,
            catalog_generation: view
                .catalog_generation
                .or_else(|| self.catalog_generation()),
        }
    }

    pub(crate) fn is_current(&self, snapshot: &ManagementView) -> bool {
        self.inspect(|view| view.publication == snapshot.publication) == Some(true)
            && snapshot
                .catalog_generation
                .is_none_or(|generation| self.catalog_generation() == Some(generation))
    }

    pub(crate) fn inspect<T>(&self, read: impl FnOnce(&ManagementView) -> T) -> Option<T> {
        self.inner.lock().ok().map(|view| read(&view))
    }

    fn publish_accounts(&self, revision: u64, descriptors: Vec<CredentialDescriptor>) {
        if let Ok(mut view) = self.inner.lock() {
            view.publication = view.publication.wrapping_add(1);
            view.revision = revision;
            view.catalog_evidence =
                self.project_catalog_evidence(&descriptors, &view.catalog_profiles);
            view.descriptors = descriptors;
        }
        self.changes.send_replace(revision);
    }

    fn publish(
        &self,
        revision: u64,
        descriptors: Vec<CredentialDescriptor>,
        providers: Vec<ProviderSummaryWire>,
        catalog_owners: HashMap<String, ProviderModelCacheKey>,
        catalog_profiles: HashMap<String, ProviderProfileV1>,
    ) {
        let catalog_evidence = self.project_catalog_evidence(&descriptors, &catalog_profiles);
        if let Ok(mut view) = self.inner.lock() {
            *view = ManagementView {
                publication: view.publication.wrapping_add(1),
                revision,
                descriptors,
                providers,
                catalog_owners,
                catalog_profiles,
                catalog_evidence,
                catalog_generation: None,
            };
        }
        self.changes.send_replace(revision);
    }
}

/// Lazy status-only projection of the last completed device discovery.
#[derive(Clone)]
pub(crate) struct DeviceDiscoverySnapshot {
    inner: Arc<StdMutex<DeviceDiscoveryView>>,
    disabled: bool,
}

struct DeviceDiscoveryView {
    adoption_available: Vec<haider_rpc::AccountAdoptionAvailable>,
    completed_at: Option<Instant>,
    refreshing: bool,
}

impl DeviceDiscoverySnapshot {
    pub(crate) fn new(disabled: bool) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(DeviceDiscoveryView {
                adoption_available: Vec::new(),
                completed_at: None,
                refreshing: false,
            })),
            disabled,
        }
    }

    fn read_and_begin_refresh(&self) -> (Vec<haider_rpc::AccountAdoptionAvailable>, bool) {
        let Ok(mut view) = self.inner.lock() else {
            return (Vec::new(), false);
        };
        let stale = view
            .completed_at
            .is_none_or(|completed| completed.elapsed() >= STATUS_DEVICE_DISCOVERY_TTL);
        let refresh = !self.disabled && stale && !view.refreshing;
        if refresh {
            view.refreshing = true;
        }
        (view.adoption_available.clone(), refresh)
    }

    fn cancel_refresh(&self) {
        if let Ok(mut view) = self.inner.lock() {
            view.refreshing = false;
        }
    }

    fn publish(
        &self,
        result: Result<&[crate::device_discovery::DeviceCandidate], &HaiderError>,
        accounts: &[CredentialDescriptor],
    ) {
        if let Ok(mut view) = self.inner.lock() {
            if let Ok(discovered) = result {
                view.adoption_available = discovered
                    .iter()
                    .filter_map(|candidate| adoption_notice(&candidate.wire, accounts))
                    .collect();
            }
            view.completed_at = Some(Instant::now());
            view.refreshing = false;
        }
    }
}

/// The account-truth predicate for provider availability. Subscription
/// fallbacks require an active account whose credential is valid: `Ok`, or
/// `Limited` (a temporary quota window is not a broken credential, and the
/// rotation ladder may still serve the turn). Expired, revoked and
/// attention-needing credentials are not ready for any provider. Catalog
/// fetch health is separate.
pub(crate) fn provider_credential_ready_for_summary<'a>(
    accounts: &'a AccountStore<Box<dyn StoreLike>>,
) -> impl Fn(&str) -> bool + 'a {
    move |provider| provider_credential_ready_from_descriptors(provider, accounts.list())
}

fn provider_credential_ready_from_descriptors(
    provider: &str,
    descriptors: &[CredentialDescriptor],
) -> bool {
    descriptors.iter().any(|descriptor| {
        descriptor.provider == provider
            && descriptor.active
            && matches!(
                &descriptor.status,
                CredentialStatus::Ok | CredentialStatus::Limited { .. }
            )
    })
}

/// What the hub needs to route account traffic (installed like the worker
/// manager).
#[derive(Clone)]
pub(crate) struct AccountsFacade {
    /// `None` when the vault is unsupported (no actor runs).
    pub login: Option<mpsc::Sender<AccountCommand>>,
    pub oauth: Option<OAuthCoordinator>,
    pub snapshot: AccountsSnapshot,
    pub management: ManagementSnapshot,
    pub vault_supported: bool,
    pub discovery_disabled: bool,
    pub device_discovery: DeviceDiscoverySnapshot,
    pub sources: AccountSourcesSnapshot,
    /// The profile-scoped vault itself, for the SMALL bounded-secret
    /// surfaces the connection task serves inline (T1: the transcription
    /// secret — one ≤512-byte file read/write, comparable to one store
    /// transaction). `None` exactly when `vault_supported` is false.
    pub vault: Option<Arc<dyn Vault>>,
}

impl AccountsFacade {
    pub(crate) fn status_adoption_snapshot(&self) -> Vec<haider_rpc::AccountAdoptionAvailable> {
        let (cached, refresh) = self.device_discovery.read_and_begin_refresh();
        if refresh {
            let queued = self.login.as_ref().is_some_and(|commands| {
                commands
                    .try_send(AccountCommand::RefreshDeviceDiscovery {
                        discovery_disabled: self.discovery_disabled,
                    })
                    .is_ok()
            });
            if !queued {
                self.device_discovery.cancel_refresh();
            }
        }
        cached
    }

    pub(crate) async fn refresh_provider_models(
        &self,
        provider: String,
        account_alias: Option<CredentialAlias>,
    ) -> Result<ProviderSummaryWire, ProviderModelsRefreshFailure> {
        let commands = self
            .login
            .as_ref()
            .ok_or_else(|| ProviderModelsRefreshFailure {
                code: ERROR_CODE_PROVIDER_MODELS_UNKNOWN.to_owned(),
                message: "provider model refresh is unavailable".to_owned(),
                retryable: true,
                data: None,
            })?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        commands
            .send(AccountCommand::RefreshProviderModels {
                provider,
                account_alias,
                completed: ProviderModelsRefreshCompletion::internal(sender),
            })
            .await
            .map_err(|_| ProviderModelsRefreshFailure {
                code: ERROR_CODE_PROVIDER_MODELS_UNKNOWN.to_owned(),
                message: "provider model refresh actor is unavailable".to_owned(),
                retryable: true,
                data: None,
            })?;
        receiver.await.map_err(|_| ProviderModelsRefreshFailure {
            code: ERROR_CODE_PROVIDER_MODELS_UNKNOWN.to_owned(),
            message: "provider model refresh did not complete".to_owned(),
            retryable: true,
            data: None,
        })?
    }
}

/// Correlated response route back to the requesting connection. Disconnect
/// drops only this route, never the durable command.
#[derive(Clone)]
pub(crate) struct LoginRoute {
    pub request_id: RequestId,
    pub sink: Arc<dyn FrameSink>,
}

#[derive(Debug)]
pub(crate) struct ProviderModelsRefreshFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub data: Option<ErrorData>,
}

pub(crate) type InternalModelRefreshSender =
    tokio::sync::oneshot::Sender<Result<ProviderSummaryWire, ProviderModelsRefreshFailure>>;

#[derive(Clone)]
pub(crate) enum ProviderModelsRefreshCompletion {
    Wire(LoginRoute),
    Internal(Arc<StdMutex<Option<InternalModelRefreshSender>>>),
    /// Credential-triggered refreshes publish inventory but never answer the
    /// credential request that scheduled them.
    Automatic,
    /// Foreground callers that arrived during one automatic flight share its
    /// single result instead of starting a duplicate request or seeing busy.
    Coalesced(Vec<ProviderModelsRefreshCompletion>),
}

impl ProviderModelsRefreshCompletion {
    pub(crate) fn internal(sender: InternalModelRefreshSender) -> ProviderModelsRefreshCompletion {
        Self::Internal(Arc::new(StdMutex::new(Some(sender))))
    }

    fn with_followers(
        primary: ProviderModelsRefreshCompletion,
        mut followers: Vec<ProviderModelsRefreshCompletion>,
    ) -> ProviderModelsRefreshCompletion {
        if followers.is_empty() {
            return primary;
        }
        followers.insert(0, primary);
        Self::Coalesced(followers)
    }

    fn complete(&self, body: ResponseBody) {
        match self {
            Self::Wire(route) => respond(route, body),
            Self::Internal(sender) => {
                let result = match body {
                    ResponseBody::ProviderModelsRefresh { provider, .. } => Ok(provider),
                    ResponseBody::Error {
                        code,
                        message,
                        retryable,
                        data,
                    } => Err(ProviderModelsRefreshFailure {
                        code,
                        message,
                        retryable,
                        data,
                    }),
                    _ => Err(ProviderModelsRefreshFailure {
                        code: ERROR_CODE_PROVIDER_ERROR.to_owned(),
                        message: "provider model refresh produced a mismatched response".to_owned(),
                        retryable: false,
                        data: None,
                    }),
                };
                if let Ok(mut sender) = sender.lock()
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(result);
                }
            }
            Self::Automatic => {}
            Self::Coalesced(completions) => {
                for completion in completions {
                    completion.complete(body.clone());
                }
            }
        }
    }
}

/// One handed-off login command.
pub(crate) struct LoginJob {
    pub command_id: String,
    pub provider: String,
    pub display_alias: Option<String>,
    pub validation_model: Option<String>,
    /// Explicit key-rotation recovery intent from the wire request.
    pub replace_existing: bool,
    /// Freshly claimed staged secret; `None` on a retry whose stage is gone
    /// (the actor may still hold the pending command's secret).
    pub secret: Option<Zeroizing<Vec<u8>>>,
    pub route: LoginRoute,
}

pub(crate) struct OAuthAddJob {
    pub command_id: String,
    pub provider: String,
    pub display_alias: String,
    pub claim: Option<OAuthReadyClaim>,
    pub route: LoginRoute,
}

pub(crate) struct OAuthImportJob {
    pub command_id: String,
    pub source: String,
    pub route: LoginRoute,
}

pub(crate) struct DeviceImportJob {
    pub command_id: String,
    pub candidate: String,
    pub discovery_disabled: bool,
    pub route: LoginRoute,
}

pub(crate) struct SourceAddJob {
    pub kind: String,
    pub root: String,
    pub label: Option<String>,
    pub route: LoginRoute,
}

pub(crate) struct SourceRemoveJob {
    pub source_id: String,
    pub route: LoginRoute,
}

pub(crate) struct SetActiveJob {
    pub command_id: String,
    pub alias: String,
    pub route: LoginRoute,
}

/// Set or clear one account's operator-chosen display label (v0.0.938).
/// Display labels are bounded: long enough to be useful, short enough that
/// no surface has to decide how to truncate someone's chosen name.
pub(crate) const ACCOUNT_LABEL_MAX_CHARS: usize = 64;

pub(crate) struct SetLabelJob {
    pub alias: String,
    /// `None` clears the label back to the provider identity.
    pub label: Option<String>,
    pub route: LoginRoute,
}

pub(crate) struct RefreshIdentityJob {
    pub alias: String,
    pub route: LoginRoute,
}

pub(crate) struct RemoveAccountJob {
    pub command_id: String,
    pub alias: String,
    pub expected_revision: Option<u64>,
    pub route: LoginRoute,
}

pub(crate) struct SetDefaultModelJob {
    pub command_id: String,
    pub provider: String,
    pub model: String,
    pub expected_revision: u64,
    pub route: LoginRoute,
}

pub(crate) struct ProviderModelsProbeJob {
    pub provider: String,
    pub origin: String,
    pub api_family: ProviderApiFamilyWire,
    pub keyless: bool,
    pub probe_secret: Option<Zeroizing<Vec<u8>>>,
    pub route: LoginRoute,
}

pub(crate) struct ProviderConfigureJob {
    pub command_id: String,
    pub input: ProviderConfigureInput,
    /// Ephemeral model-probe credential. Excluded from every durable
    /// identity, receipt, and recovery coordinate.
    pub probe_secret: Option<Zeroizing<Vec<u8>>>,
    pub expected_revision: u64,
    pub route: LoginRoute,
}

pub(crate) struct ProviderRemoveJob {
    pub command_id: String,
    pub provider: String,
    pub expected_revision: u64,
    pub route: LoginRoute,
}

pub(crate) struct ProviderSetTrustJob {
    pub command_id: String,
    pub provider: String,
    pub trust: ProviderTrustWire,
    pub expected_revision: u64,
    pub route: LoginRoute,
}

/// Account actor mailbox items.
#[derive(Debug, Clone)]
pub(crate) struct OAuthRefreshFence {
    pub(crate) fence_epoch: u64,
    pub(crate) generation: u64,
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) resource: Option<String>,
    pub(crate) subject_hash: String,
}

#[derive(Debug, Clone)]
pub(crate) enum OAuthImportHealResult {
    NotImported,
    RefreshFallback {
        source: String,
    },
    /// A live external owner store exists. Haider may re-read it, but must
    /// never spend the independently snapshotted rotating refresh token.
    LiveOwnerStore {
        source: String,
    },
    LiveOwnerUnavailable {
        failure: ClaudeNativeCredentialFailure,
    },
    Committed {
        expected: OAuthRefreshFence,
    },
}

pub(crate) enum AccountCommand {
    Login(Box<LoginJob>),
    AddOAuth(Box<OAuthAddJob>),
    OAuthImportSources {
        completed: LoginRoute,
    },
    ImportOAuth(Box<OAuthImportJob>),
    DeviceCandidates {
        discovery_disabled: bool,
        completed: LoginRoute,
    },
    RefreshDeviceDiscovery {
        discovery_disabled: bool,
    },
    SourceList {
        completed: LoginRoute,
    },
    SourceAdd(Box<SourceAddJob>),
    SourceRemove(Box<SourceRemoveJob>),
    SourceScan {
        completed: LoginRoute,
    },
    ReconcileSources,
    RetryCatalogAfterSourceReconcile {
        provider: String,
    },
    ImportDevice(Box<DeviceImportJob>),
    SetActive(Box<SetActiveJob>),
    SetLabel(Box<SetLabelJob>),
    RefreshIdentity(Box<RefreshIdentityJob>),
    Remove(Box<RemoveAccountJob>),
    SetDefaultModel(Box<SetDefaultModelJob>),
    ConfigureProvider(Box<ProviderConfigureJob>),
    ProbeProviderModels(Box<ProviderModelsProbeJob>),
    RemoveProvider(Box<ProviderRemoveJob>),
    SetProviderTrust(Box<ProviderSetTrustJob>),
    RefreshProviderModels {
        provider: String,
        account_alias: Option<CredentialAlias>,
        completed: ProviderModelsRefreshCompletion,
    },
    ProviderModelsRefreshCompleted {
        provider: String,
        account_alias: Option<CredentialAlias>,
        explicit_account: bool,
        producer: CatalogProducer,
        cache_key: ProviderModelCacheKey,
        expected_active_cache_key: Option<ProviderModelCacheKey>,
        cached: Option<haider_core::CachedModels>,
        result: ProviderModelsRefreshResult,
        completed: ProviderModelsRefreshCompletion,
    },
    RefreshGcloud {
        source: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
        descriptor: CredentialDescriptor,
        completed: tokio::sync::oneshot::Sender<Result<SecretHandle, HaiderError>>,
    },
    BeginOAuthRefresh {
        descriptor: CredentialDescriptor,
        expected: OAuthRefreshFence,
        completed: tokio::sync::oneshot::Sender<Result<bool, HaiderError>>,
    },
    BeginOAuthImportHeal {
        descriptor: CredentialDescriptor,
        expected: OAuthRefreshFence,
        completed: tokio::sync::oneshot::Sender<Result<OAuthImportHealResult, HaiderError>>,
    },
    ApplyOAuthRefresh {
        descriptor: CredentialDescriptor,
        expected: OAuthRefreshFence,
        encoded_bundle: Zeroizing<Vec<u8>>,
        completed: tokio::sync::oneshot::Sender<Result<(), RefreshApplyError>>,
    },
    ExpireOAuthRefresh {
        descriptor: CredentialDescriptor,
        expected: OAuthRefreshFence,
        completed: tokio::sync::oneshot::Sender<Result<bool, HaiderError>>,
    },
    ResolveCredential {
        provider: String,
        model: Option<String>,
        failure: Option<(CredentialAlias, RotationTrigger)>,
        quota_account: Option<haider_core::UsageMeterAccount>,
        require_quota_match: bool,
        completed: tokio::sync::oneshot::Sender<Result<ResolvedAccount, HaiderError>>,
    },
    ResolveSelectedCredential {
        provider: String,
        alias: CredentialAlias,
        completed: tokio::sync::oneshot::Sender<Result<ResolvedAccount, HaiderError>>,
    },
    ResolveUsageAlternate {
        provider: String,
        model: String,
        account: CredentialAlias,
        limit: haider_provider::UsageLimitInfo,
        completed: tokio::sync::oneshot::Sender<Result<ResolvedAccount, HaiderError>>,
    },
    MarkLimited {
        alias: CredentialAlias,
        quota_account: Option<haider_core::UsageMeterAccount>,
        until_ms: u64,
        window: Option<String>,
        reset_unknown: bool,
        completed: tokio::sync::oneshot::Sender<Result<Option<CredentialStatus>, HaiderError>>,
    },
    Shutdown,
}

pub(crate) enum ProviderModelsRefreshResult {
    Discovery(Result<DiscoveredCatalog, CatalogError>),
    Credential(HaiderError),
}

#[derive(Debug)]
pub(crate) struct ResolvedAccount {
    pub descriptor: CredentialDescriptor,
    pub rotation: Option<RotationEvent>,
    pub quota_account: Option<haider_core::UsageMeterAccount>,
}

#[derive(Debug)]
pub(crate) enum RefreshApplyError {
    Stale,
    Persist,
}

/// Owned account actor task (single writer of the descriptor store).
pub(crate) struct AccountActorHandle {
    commands: mpsc::Sender<AccountCommand>,
    force_stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AccountActorHandle {
    pub(crate) fn commands(&self) -> mpsc::Sender<AccountCommand> {
        self.commands.clone()
    }

    /// Graceful drain: stop accepting, finish the in-flight command, join.
    /// Bounded by the caller's drain deadline (R10).
    pub(crate) async fn shutdown(&mut self) {
        let _ = self.commands.send(AccountCommand::Shutdown).await;
        if let Some(task) = self.task.as_mut() {
            let _ = task.await;
        }
        self.task.take();
    }

    /// Forced drain: wake an idle actor, fence a refresh that is inside its
    /// non-cancellable vault write, and join the actor transitively.
    ///
    /// The join is deliberately not replaced with `abort`: a
    /// `spawn_blocking` vault call ignores task abort. Once such a call has
    /// started, the actor must regain control, durably fail-close a rotated
    /// bundle, and drop its zeroizing command bytes before the runtime may
    /// publish `Stopped` or release the profile lock to a successor.
    pub(crate) async fn force_and_join(&mut self) {
        self.force_stop.send_replace(true);
        if let Some(task) = self.task.as_mut() {
            let _ = task.await;
        }
        self.task.take();
    }

    /// Abrupt teardown (crash seam): receipts + reconciliation carry truth.
    pub(crate) fn crash(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for AccountActorHandle {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub(crate) struct AccountActorConfig {
    pub store: SqliteStoreHandle,
    pub accounts: AccountStore<Box<dyn StoreLike>>,
    pub vault: Arc<dyn Vault>,
    pub validator: Arc<dyn CredentialValidator>,
    pub snapshot: AccountsSnapshot,
    pub management: Option<ManagementSnapshot>,
    pub device_discovery: DeviceDiscoverySnapshot,
    pub profile_id: String,
    pub default_model: String,
    pub providers: ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pub provider_endpoint_validator: Arc<dyn ProviderEndpointValidator>,
    pub reserved_aliases: HashSet<String>,
    pub refresh_fences: RefreshFenceRegistry,
    pub source_registry: Arc<StdMutex<CredentialSourceRegistry>>,
    pub source_snapshot: AccountSourcesSnapshot,
}

/// Where a model discoverer sends the catalog credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogDestination {
    /// Never leaves the process (in-process fakes).
    InProcess,
    /// The provider's real network endpoint.
    Remote,
    /// A numeric-loopback stand-in (the debug fake-OAuth data plane).
    #[cfg(debug_assertions)]
    Loopback(url::Url),
}

#[async_trait::async_trait]
/// Resolves a catalog with an explicit credential destination.
pub trait ProviderModelDiscoverer: Send + Sync {
    /// Where `discover` sends the credential for `source`. The default is
    /// in-process; a discoverer that performs network I/O must override it.
    fn destination(&self, _source: &CatalogSource) -> CatalogDestination {
        CatalogDestination::InProcess
    }

    async fn discover(
        &self,
        source: CatalogSource,
        destination: CatalogDestination,
        access_token: Option<&str>,
        etag: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError>;
}

struct ProductionProviderModelDiscoverer;

#[async_trait::async_trait]
impl ProviderModelDiscoverer for ProductionProviderModelDiscoverer {
    fn destination(&self, source: &CatalogSource) -> CatalogDestination {
        #[cfg(debug_assertions)]
        if let Some(url) = fake_catalog_url(source) {
            return CatalogDestination::Loopback(url);
        }
        let _ = source;
        CatalogDestination::Remote
    }

    async fn discover(
        &self,
        source: CatalogSource,
        destination: CatalogDestination,
        access_token: Option<&str>,
        etag: Option<&str>,
    ) -> Result<DiscoveredCatalog, CatalogError> {
        #[cfg(debug_assertions)]
        if let CatalogDestination::Loopback(url) = &destination {
            return discover_fake_catalog(url, source, access_token).await;
        }
        if destination != CatalogDestination::Remote {
            return Err(CatalogError::Unavailable {
                reason: "catalog destination is invalid".to_owned(),
            });
        }
        discover_models(source, access_token, etag).await
    }
}

/// DEBUG/TEST BUILDS ONLY: the debug fake-OAuth hook's loopback stand-in for
/// the Claude subscription catalog (`<origin>/v1/models`).
#[cfg(debug_assertions)]
fn fake_catalog_url(source: &CatalogSource) -> Option<url::Url> {
    matches!(source, CatalogSource::AnthropicSubscription)
        .then(|| crate::oauth::debug_fake_oauth::catalog_url(ANTHROPIC_OAUTH_PROVIDER_NAME))
        .flatten()
}

/// DEBUG/TEST BUILDS ONLY: fetches the fake catalog from a numeric-loopback
/// URL (no proxy, no redirects, bounded) and parses it with the production
/// parser.
#[cfg(debug_assertions)]
async fn discover_fake_catalog(
    url: &url::Url,
    source: CatalogSource,
    access_token: Option<&str>,
) -> Result<DiscoveredCatalog, CatalogError> {
    let unavailable = |reason: String| CatalogError::Unavailable { reason };
    let loopback = url.scheme() == "http"
        && matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback());
    if !loopback {
        return Err(unavailable(
            "fake catalog must be numeric loopback".to_owned(),
        ));
    }
    let client = haider_platform::native_http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| unavailable("fake catalog transport is unavailable".to_owned()))?;
    let mut request = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONNECTION, "close");
    if let Some(token) = access_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| CatalogError::Transport {
            reason: format!("fake catalog request failed: {error}"),
        })?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(CatalogError::Unauthorized);
    }
    if !response.status().is_success() {
        return Err(unavailable(format!(
            "fake catalog returned {}",
            response.status().as_u16()
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| CatalogError::Transport {
            reason: format!("fake catalog body failed: {error}"),
        })?;
    if bytes.len() > 1 << 20 {
        return Err(unavailable(
            "fake catalog response exceeded its bound".to_owned(),
        ));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| CatalogError::InvalidBody {
            reason: format!("fake catalog response is not JSON: {error}"),
        })?;
    let models = haider_provider::parse_catalog(source, &value)?;
    if models.is_empty() {
        return Err(CatalogError::Empty);
    }
    Ok(DiscoveredCatalog { models, etag: None })
}

pub(crate) fn start_account_actor(config: AccountActorConfig) -> AccountActorHandle {
    let (commands, receiver) = mpsc::channel(ACTOR_CAPACITY);
    let (force_stop, forced) = watch::channel(false);
    spawn_account_actor(
        config,
        commands,
        receiver,
        force_stop,
        forced,
        None,
        Arc::new(ProductionProviderModelDiscoverer),
        Arc::new(crate::gcloud::GcloudCli),
        Arc::new(StrictNoNativeCredentialStore),
    )
}

fn start_account_actor_with_services(
    config: AccountActorConfig,
    build_broker: impl FnOnce(mpsc::Sender<AccountCommand>) -> Result<CredentialBroker, HaiderError>,
    model_discoverer: Arc<dyn ProviderModelDiscoverer>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
) -> Result<(AccountActorHandle, CredentialBroker), HaiderError> {
    let (commands, receiver) = mpsc::channel(ACTOR_CAPACITY);
    let (force_stop, forced) = watch::channel(false);
    let broker = build_broker(commands.clone())?;
    let handle = spawn_account_actor(
        config,
        commands,
        receiver,
        force_stop,
        forced,
        Some(broker.clone()),
        model_discoverer,
        gcloud,
        claude_native,
    );
    Ok((handle, broker))
}

#[allow(clippy::too_many_arguments)]
fn spawn_account_actor(
    config: AccountActorConfig,
    commands: mpsc::Sender<AccountCommand>,
    receiver: mpsc::Receiver<AccountCommand>,
    force_stop: watch::Sender<bool>,
    forced: watch::Receiver<bool>,
    broker: Option<CredentialBroker>,
    model_discoverer: Arc<dyn ProviderModelDiscoverer>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
) -> AccountActorHandle {
    let (config, lifecycle) = lifecycle::install(config);
    if let Some(management) = &config.management {
        management.bind_catalog_evidence(&config);
        if let Some(context) = management
            .catalog_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            context.lifecycle = Some(lifecycle);
        }
    }
    let claude_native: Arc<dyn ClaudeNativeCredentialStore> =
        Arc::new(ClaudeNativeCredentialAccess::new(claude_native));
    let task = tokio::spawn(run_account_actor(
        config,
        commands.clone(),
        receiver,
        forced,
        broker,
        model_discoverer,
        gcloud,
        claude_native,
    ));
    AccountActorHandle {
        commands,
        force_stop,
        task: Some(task),
    }
}

struct PendingSecret {
    secret: Zeroizing<Vec<u8>>,
    claimed_at: Instant,
}

/// Credential-triggered catalog work is an optional daemon policy, unlike an
/// operator-requested refresh. Keeping the policy in the queue makes every
/// durable credential finalizer honor the same switch without duplicating a
/// fragile conditional at each enqueue edge.
struct AutomaticCatalogDiscoveryQueue {
    enabled: bool,
    providers: HashSet<String>,
}

impl AutomaticCatalogDiscoveryQueue {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            providers: HashSet::new(),
        }
    }

    fn enqueue(&mut self, provider: String) {
        if self.enabled {
            self.providers.insert(provider);
        }
    }

    fn next_ready(&self, refreshing: &HashSet<String>) -> Option<String> {
        self.providers
            .iter()
            .find(|provider| !refreshing.contains(*provider))
            .cloned()
    }

    fn remove(&mut self, provider: &str) {
        self.providers.remove(provider);
    }

    fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_account_actor(
    config: AccountActorConfig,
    commands: mpsc::Sender<AccountCommand>,
    mut receiver: mpsc::Receiver<AccountCommand>,
    mut force_stop: watch::Receiver<bool>,
    broker: Option<CredentialBroker>,
    model_discoverer: Arc<dyn ProviderModelDiscoverer>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
) {
    let AccountActorConfig {
        store,
        mut accounts,
        vault,
        validator,
        snapshot,
        management,
        device_discovery,
        profile_id,
        default_model,
        mut providers,
        provider_endpoint_validator,
        mut reserved_aliases,
        refresh_fences,
        source_registry,
        source_snapshot,
    } = config;
    // Command-owned secrets surviving a retryable validation, bounded by
    // SECRET_TTL; daemon restart wipes them by construction.
    let mut pending: HashMap<String, PendingSecret> = HashMap::new();
    let mut model_refreshes = JoinSet::new();
    let mut device_discovery_refreshes: JoinSet<
        Result<Vec<crate::device_discovery::DeviceCandidate>, HaiderError>,
    > = JoinSet::new();
    let mut model_refresh_routes = HashMap::new();
    let mut model_refresh_followers = HashMap::new();
    let mut refreshing_providers = HashSet::new();
    // Credential commits coalesce here before the actor starts network work.
    // The set is bounded by registered provider ids and deduplicates both
    // queued mutations and mutations that overlap an active flight.
    let mut pending_catalog_discoveries =
        AutomaticCatalogDiscoveryQueue::new(!device_discovery.disabled);
    let source_reconcile_period = source_reconcile_period(&profile_id);
    let mut source_reconcile = tokio::time::interval(source_reconcile_period);
    source_reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    source_reconcile.tick().await;
    let (source_event_tx, mut source_events) = watch::channel(0_u64);
    let _source_watcher = (!crate::android_policy::enabled())
        .then(|| CredentialSourceWatcher::new(&source_registry, source_event_tx.clone()));
    let _source_event_tx = source_event_tx;
    let mut catalog_refresh_tick = tokio::time::interval(Duration::from_secs(5));
    catalog_refresh_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    catalog_refresh_tick.tick().await;
    let mut catalog_retry = HashMap::<String, (Instant, Duration)>::new();
    let mut draining = false;
    sweep_abandoned_oauth_stages(vault.as_ref(), &accounts);
    let mut identities_changed = backfill_oauth_identities(&mut accounts, vault.as_ref()).await;
    identities_changed |= upgrade_legacy_openai_identities(
        &mut accounts,
        vault.as_ref(),
        &refresh_fences,
        &linked_account_aliases(&source_registry),
        IdentityUpgradeScope::Startup,
    );
    identities_changed |= upgrade_legacy_anthropic_identities(
        &mut accounts,
        vault.as_ref(),
        &refresh_fences,
        &ProductionLegacyAnthropicProfile,
        IdentityUpgradeScope::Startup,
    )
    .await;
    if identities_changed {
        refresh_resolver_snapshot(&snapshot, &accounts);
        let _ = publish_next_management_revision(&store, &snapshot, management.as_ref(), &accounts)
            .await;
    }
    if let Some(management) = &management
        && vault.list().is_ok_and(|aliases| {
            !aliases
                .iter()
                .any(|alias| alias.as_str().starts_with("__oauth_stage_"))
        })
        && let Err(error) =
            lifecycle::finish(&store, Some(management), &accounts, &providers, true).await
    {
        tracing::warn!(?error, "account lifecycle reconciliation remains pending");
    }
    loop {
        if draining
            && model_refreshes.is_empty()
            && refreshing_providers.is_empty()
            && pending_catalog_discoveries.is_empty()
            && device_discovery_refreshes.is_empty()
        {
            break;
        }
        let automatic_discovery = pending_catalog_discoveries.next_ready(&refreshing_providers);
        let command = tokio::select! {
            biased;
            changed = force_stop.changed() => {
                if changed.is_err() || *force_stop.borrow() {
                    break;
                }
                continue;
            }
            command = receiver.recv() => {
                let Some(command) = command else {
                    break;
                };
                command
            }
            _ = std::future::ready(()), if automatic_discovery.is_some() => {
                let Some(provider) = automatic_discovery else {
                    continue;
                };
                pending_catalog_discoveries.remove(&provider);
                begin_provider_models_refresh(
                    &store,
                    &accounts,
                    &providers,
                    &profile_id,
                    &source_registry,
                    broker.as_ref(),
                    &model_discoverer,
                    &commands,
                    &mut model_refreshes,
                    &mut model_refresh_routes,
                    &mut model_refresh_followers,
                    &mut refreshing_providers,
                    provider,
                    None,
                    ProviderModelsRefreshCompletion::Automatic,
                )
                .await;
                publish_inventory_states(&store, management.as_ref(), &accounts, &providers).await;
                continue;
            }
            completed = model_refreshes.join_next_with_id(), if !model_refreshes.is_empty() => {
                if let Some(completed) = completed {
                    match completed {
                        Ok((task_id, ())) => {
                            model_refresh_routes.remove(&task_id);
                        }
                        Err(error) => {
                            let task_id = error.id();
                            tracing::warn!(%task_id, "provider model refresh worker was lost");
                            if let Some((provider, route, refresh)) =
                                model_refresh_routes.remove(&task_id)
                            {
                                if refresh {
                                    refreshing_providers.remove(&provider);
                                    providers.lifecycle_models_unavailable(
                                        &provider,
                                        "provider model refresh worker failed".to_owned(),
                                    );
                                    publish_inventory_states(
                                        &store,
                                        management.as_ref(),
                                        &accounts,
                                        &providers,
                                    )
                                    .await;
                                }
                                let completion = ProviderModelsRefreshCompletion::with_followers(
                                    route,
                                    model_refresh_followers.remove(&provider).unwrap_or_default(),
                                );
                                respond_model_refresh_error(
                                    &completion,
                                    ERROR_CODE_PROVIDER_ERROR,
                                    "provider model refresh worker failed",
                                    true,
                                    None,
                                );
                            }
                        }
                    }
                }
                continue;
            }
            completed = device_discovery_refreshes.join_next(), if !device_discovery_refreshes.is_empty() => {
                match completed {
                    Some(Ok(result)) => {
                        device_discovery.publish(result.as_deref(), accounts.list());
                    }
                    Some(Err(_)) => {
                        let error = device_discovery_worker_error("background worker was lost");
                        device_discovery.publish(Err(&error), accounts.list());
                    }
                    None => {}
                }
                continue;
            }
            _ = catalog_refresh_tick.tick(), if !draining => {
                let now = Instant::now();
                for summary in catalog_summaries(&accounts, &providers) {
                    if !summary.enabled || !matches!(summary.inventory, haider_rpc::ModelInventoryWire::Stale { .. }) {
                        catalog_retry.remove(&summary.provider);
                        continue;
                    }
                    if !refreshing_providers.contains(&summary.provider)
                        && catalog_retry.get(&summary.provider).is_none_or(|(due, _)| now >= *due) {
                        let delay = catalog_retry.get(&summary.provider)
                            .map_or(Duration::from_secs(5), |(_, delay)| (*delay * 2).min(Duration::from_secs(300)));
                        catalog_retry.insert(summary.provider.clone(), (now + delay, delay));
                        pending_catalog_discoveries.enqueue(summary.provider);
                    }
                }
                publish_inventory_states(&store, management.as_ref(), &accounts, &providers).await;
                continue;
            }
            _ = source_reconcile.tick(), if !draining && !crate::android_policy::enabled() => AccountCommand::ReconcileSources,
            changed = source_events.changed(), if !draining && !crate::android_policy::enabled() => {
                if changed.is_err() {
                    continue;
                }
                tokio::time::sleep(SOURCE_EVENT_COALESCE).await;
                source_events.borrow_and_update();
                AccountCommand::ReconcileSources
            }
        };
        let (command, completion) = lifecycle_command::begin(command, management.as_ref());
        let outcome: Result<(), HaiderError> = 'operation: {
            match command {
                AccountCommand::Shutdown => {
                    draining = true;
                }
                AccountCommand::Login(job) => {
                    pending.retain(|_, entry| entry.claimed_at.elapsed() < SECRET_TTL);
                    handle_login(
                        &refresh_fences,
                        &store,
                        &mut accounts,
                        vault.as_ref(),
                        validator.as_ref(),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &profile_id,
                        &default_model,
                        &mut pending,
                        &mut pending_catalog_discoveries,
                        &reserved_aliases,
                        *job,
                    )
                    .await;
                }
                AccountCommand::AddOAuth(job) => {
                    handle_oauth_add(
                        &refresh_fences,
                        &store,
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        &source_registry,
                        &source_snapshot,
                        &profile_id,
                        &reserved_aliases,
                        *job,
                    )
                    .await;
                }
                AccountCommand::OAuthImportSources { completed } => {
                    let sources = oauth_import_source_catalog(&StrictNoNativeCredentialStore)
                        .into_iter()
                        .filter(|source| source.source != "claude-code")
                        .collect();
                    respond(
                        &completed,
                        ResponseBody::AccountOAuthImportSources { sources },
                    );
                }
                AccountCommand::ImportOAuth(job) => {
                    // Debug fake-OAuth test mode refuses every import for a faked
                    // provider first, with its own typed reason.
                    if let Err(error) = oauth_import_source_spec(&job.source)
                        .and_then(|spec| crate::oauth::require_live_oauth_provider(spec.provider))
                    {
                        respond_management_error(&job.route, &error);
                        break 'operation Ok(());
                    }
                    if job.source == "claude-code" {
                        respond_management_error(
                            &job.route,
                            &HaiderError::new(
                                ErrorCode::Unauthorized,
                                "Claude Code subscription credentials remain owned by the official client",
                                false,
                            ),
                        );
                        break 'operation Ok(());
                    }
                    handle_oauth_import(
                        &store,
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        &reserved_aliases,
                        &refresh_fences,
                        &linked_account_aliases(&source_registry),
                        *job,
                        None,
                        OAuthCommitResponse::ImportLegacy,
                        None,
                        None,
                        ClaudeNativeReadEvent::Ordinary,
                        Arc::clone(&claude_native),
                    )
                    .await;
                }
                AccountCommand::DeviceCandidates {
                    discovery_disabled,
                    completed,
                } => {
                    let discovered = discover_candidates(
                        Arc::clone(&claude_native),
                        discovery_disabled,
                        ClaudeNativeReadEvent::AdoptionDiscovery,
                    )
                    .await;
                    match discovered {
                        Ok(discovered) => {
                            device_discovery.publish(Ok(&discovered), accounts.list());
                            let adoption_available = discovered
                                .iter()
                                .filter_map(|candidate| {
                                    adoption_notice(&candidate.wire, accounts.list())
                                })
                                .collect();
                            let candidates = discovered
                                .into_iter()
                                .map(|candidate| candidate.wire)
                                .collect();
                            respond(
                                &completed,
                                ResponseBody::AccountDeviceCandidates {
                                    discovery_disabled:
                                        crate::device_discovery::discovery_is_disabled(
                                            discovery_disabled,
                                        ),
                                    candidates,
                                    adoption_available,
                                },
                            );
                        }
                        Err(error) => {
                            device_discovery.publish(Err(&error), accounts.list());
                            respond_management_error(&completed, &error);
                        }
                    }
                }
                AccountCommand::RefreshDeviceDiscovery { discovery_disabled } => {
                    if device_discovery_refreshes.is_empty() {
                        let claude_native = Arc::clone(&claude_native);
                        device_discovery_refreshes.spawn(async move {
                            discover_candidates(
                                claude_native,
                                discovery_disabled,
                                ClaudeNativeReadEvent::AdoptionDiscovery,
                            )
                            .await
                        });
                    }
                }
                AccountCommand::SourceList { completed } => {
                    let sources = source_snapshot
                        .lock()
                        .map(|sources| sources.clone())
                        .unwrap_or_default();
                    respond(&completed, ResponseBody::AccountSourceList { sources });
                }
                AccountCommand::SourceAdd(job) => {
                    let Some(kind) = parse_source_kind(job.kind.as_str()) else {
                        respond_management_error(
                            &job.route,
                            &HaiderError::new(
                                ErrorCode::InvalidArgument,
                                "credential source kind must be codex_home, claude_file, grok_home, or kimi_code_home",
                                false,
                            ),
                        );
                        break 'operation Ok(());
                    };
                    let before = accounts.list().to_vec();
                    let result = source_registry
                        .lock()
                        .map_err(|_| {
                            HaiderError::new(
                                ErrorCode::Internal,
                                "credential source registry is unavailable",
                                true,
                            )
                        })
                        .and_then(|mut registry| {
                            let enrolled =
                                registry.lifecycle_enroll(kind, &job.root, job.label.as_deref())?;
                            let reconciled =
                                reconcile_credential_sources(&mut registry, &mut accounts);
                            publish_source_snapshot(&source_snapshot, &registry, &accounts);
                            reconciled?;
                            Ok(enrolled.id)
                        });
                    // Descriptor writes can commit before a later source-metadata
                    // write fails. Retire their former catalogs on either outcome.
                    finish_catalog_account_mutation(
                        &store,
                        &before,
                        &accounts,
                        &mut providers,
                        &mut pending_catalog_discoveries,
                    )
                    .await;
                    refresh_resolver_snapshot(&snapshot, &accounts);
                    if result.is_err() && before != accounts.list() {
                        let _ = publish_next_management_revision_with_inventory(
                            &store,
                            &snapshot,
                            management.as_ref(),
                            &accounts,
                            &providers,
                        )
                        .await;
                    }
                    match result {
                        Ok(source_id) => {
                            if let Err(error) = publish_next_management_revision_with_inventory(
                                &store,
                                &snapshot,
                                management.as_ref(),
                                &accounts,
                                &providers,
                            )
                            .await
                            {
                                respond_management_error(&job.route, &error);
                                break 'operation Ok(());
                            }
                            let sources = source_snapshot
                                .lock()
                                .map(|sources| sources.clone())
                                .unwrap_or_default();
                            let source = sources
                                .iter()
                                .find(|source| source.source_id == source_id)
                                .cloned();
                            match source {
                                Some(source) => {
                                    if let Err(error) = lifecycle::finish(
                                        &store,
                                        management.as_ref(),
                                        &accounts,
                                        &providers,
                                        false,
                                    )
                                    .await
                                    {
                                        respond_management_error(&job.route, &error);
                                        break 'operation Ok(());
                                    }
                                    respond(
                                        &job.route,
                                        ResponseBody::AccountSourceAdd { source, sources },
                                    );
                                }
                                None => respond_management_error(
                                    &job.route,
                                    &HaiderError::new(
                                        ErrorCode::Internal,
                                        "enrolled credential source disappeared",
                                        true,
                                    ),
                                ),
                            }
                        }
                        Err(error) => respond_management_error(&job.route, &error),
                    }
                }
                AccountCommand::SourceRemove(job) => {
                    let before = accounts.list().to_vec();
                    let result = source_registry
                        .lock()
                        .map_err(|_| {
                            HaiderError::new(
                                ErrorCode::Internal,
                                "credential source registry is unavailable",
                                true,
                            )
                        })
                        .and_then(|mut registry| {
                            let mut removed = registry
                                .records()
                                .iter()
                                .find(|source| source.id == job.source_id)
                                .cloned()
                                .ok_or_else(|| {
                                    HaiderError::new(
                                        ErrorCode::CredentialMissing,
                                        format!(
                                            "credential source `{}` does not exist",
                                            job.source_id
                                        ),
                                        false,
                                    )
                                })?;
                            if let Some(alias) =
                                removed.account_alias.as_deref().map(CredentialAlias::new)
                                && accounts.get(&alias).is_some()
                            {
                                accounts.lifecycle_set_status(
                                    &alias,
                                    CredentialStatus::NeedsAttention {
                                        reason: CredentialAttentionReason::SourceGone,
                                    },
                                )?;
                                accounts.lifecycle_invalidate_incarnation(&alias)?;
                            }
                            removed.enabled = false;
                            removed.health = CredentialSourceHealth::SourceGone;
                            registry.lifecycle_update(removed)?;
                            publish_source_snapshot(&source_snapshot, &registry, &accounts);
                            Ok(())
                        });
                    // Descriptor writes can commit before a later source-metadata
                    // write fails. Retire their former catalogs on either outcome.
                    finish_catalog_account_mutation(
                        &store,
                        &before,
                        &accounts,
                        &mut providers,
                        &mut pending_catalog_discoveries,
                    )
                    .await;
                    refresh_resolver_snapshot(&snapshot, &accounts);
                    if result.is_err() && before != accounts.list() {
                        let _ = publish_next_management_revision_with_inventory(
                            &store,
                            &snapshot,
                            management.as_ref(),
                            &accounts,
                            &providers,
                        )
                        .await;
                    }
                    match result {
                        Ok(()) => {
                            if let Err(error) = publish_next_management_revision_with_inventory(
                                &store,
                                &snapshot,
                                management.as_ref(),
                                &accounts,
                                &providers,
                            )
                            .await
                            {
                                respond_management_error(&job.route, &error);
                                break 'operation Ok(());
                            }
                            let sources = source_snapshot
                                .lock()
                                .map(|sources| sources.clone())
                                .unwrap_or_default();
                            if let Err(error) = lifecycle::finish(
                                &store,
                                management.as_ref(),
                                &accounts,
                                &providers,
                                false,
                            )
                            .await
                            {
                                respond_management_error(&job.route, &error);
                                break 'operation Ok(());
                            }
                            respond(
                                &job.route,
                                ResponseBody::AccountSourceRemove {
                                    source_id: job.source_id,
                                    sources,
                                },
                            );
                        }
                        Err(error) => respond_management_error(&job.route, &error),
                    }
                }
                AccountCommand::SourceScan { completed } => {
                    let before = accounts.list().to_vec();
                    let result = source_registry
                        .lock()
                        .map_err(|_| {
                            HaiderError::new(
                                ErrorCode::Internal,
                                "credential source registry is unavailable",
                                true,
                            )
                        })
                        .and_then(|mut registry| {
                            let reconciled =
                                reconcile_credential_sources(&mut registry, &mut accounts);
                            publish_source_snapshot(&source_snapshot, &registry, &accounts);
                            reconciled?;
                            Ok(())
                        });
                    // Descriptor writes can commit before a later source-metadata
                    // write fails. Retire their former catalogs on either outcome.
                    finish_catalog_account_mutation(
                        &store,
                        &before,
                        &accounts,
                        &mut providers,
                        &mut pending_catalog_discoveries,
                    )
                    .await;
                    refresh_resolver_snapshot(&snapshot, &accounts);
                    if result.is_err() && before != accounts.list() {
                        let _ = publish_next_management_revision_with_inventory(
                            &store,
                            &snapshot,
                            management.as_ref(),
                            &accounts,
                            &providers,
                        )
                        .await;
                    }
                    match result {
                        Ok(()) => {
                            if let Err(error) = publish_next_management_revision_with_inventory(
                                &store,
                                &snapshot,
                                management.as_ref(),
                                &accounts,
                                &providers,
                            )
                            .await
                            {
                                respond_management_error(&completed, &error);
                                break 'operation Ok(());
                            }
                            let sources = source_snapshot
                                .lock()
                                .map(|sources| sources.clone())
                                .unwrap_or_default();
                            if let Err(error) = lifecycle::finish(
                                &store,
                                management.as_ref(),
                                &accounts,
                                &providers,
                                false,
                            )
                            .await
                            {
                                respond_management_error(&completed, &error);
                                break 'operation Ok(());
                            }
                            respond(&completed, ResponseBody::AccountSourceScan { sources });
                        }
                        Err(error) => respond_management_error(&completed, &error),
                    }
                }
                AccountCommand::ReconcileSources => {
                    let before = accounts.list().to_vec();
                    let before_sources = source_snapshot
                        .lock()
                        .map(|sources| sources.clone())
                        .unwrap_or_default();
                    let reconciled = source_registry
                        .lock()
                        .map_err(|_| {
                            HaiderError::new(
                                ErrorCode::Internal,
                                "credential source registry is unavailable",
                                true,
                            )
                        })
                        .and_then(|mut registry| {
                            let reconciled =
                                reconcile_credential_sources(&mut registry, &mut accounts);
                            publish_source_snapshot(&source_snapshot, &registry, &accounts);
                            reconciled?;
                            Ok(())
                        });
                    let sources_changed = source_snapshot
                        .lock()
                        .map(|sources| source_metadata_changed(&before_sources, &sources))
                        .unwrap_or(false);
                    let result = if before != accounts.list()
                        || sources_changed
                        || lifecycle::has_command_changes(management.as_ref())
                    {
                        finish_catalog_account_mutation(
                            &store,
                            &before,
                            &accounts,
                            &mut providers,
                            &mut pending_catalog_discoveries,
                        )
                        .await;
                        refresh_resolver_snapshot(&snapshot, &accounts);
                        let publication = publish_next_management_revision_with_inventory(
                            &store,
                            &snapshot,
                            management.as_ref(),
                            &accounts,
                            &providers,
                        )
                        .await;
                        reconciled.and(publication.map(|_| ()))
                    } else {
                        reconciled
                    };
                    break 'operation result;
                }
                AccountCommand::RetryCatalogAfterSourceReconcile { provider } => {
                    retry_catalog_after_source_reconcile(
                        &provider,
                        &accounts,
                        &providers,
                        &source_registry,
                        &mut pending_catalog_discoveries,
                    );
                }
                AccountCommand::ImportDevice(job) => {
                    handle_device_import(
                        &store,
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        &reserved_aliases,
                        &refresh_fences,
                        &linked_account_aliases(&source_registry),
                        Arc::clone(&gcloud),
                        Arc::clone(&claude_native),
                        *job,
                    )
                    .await;
                }
                AccountCommand::SetLabel(job) => {
                    handle_set_label(&store, &mut accounts, &snapshot, management.as_ref(), *job)
                        .await;
                }
                AccountCommand::RefreshIdentity(job) => {
                    handle_refresh_identity(
                        &store,
                        &mut accounts,
                        vault.as_ref(),
                        &refresh_fences,
                        &ProductionLegacyAnthropicProfile,
                        &snapshot,
                        management.as_ref(),
                        RefreshIdentityCatalogContext {
                            providers: &mut providers,
                            pending: &mut pending_catalog_discoveries,
                            source_registry: &source_registry,
                        },
                        *job,
                    )
                    .await;
                }
                AccountCommand::SetActive(job) => {
                    handle_set_active(
                        &store,
                        &mut accounts,
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        *job,
                    )
                    .await;
                }
                AccountCommand::Remove(job) => {
                    handle_remove_account(
                        &store,
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        &mut reserved_aliases,
                        &refresh_fences,
                        *job,
                    )
                    .await;
                }
                AccountCommand::SetDefaultModel(job) => {
                    handle_set_default_model(
                        &profile_id,
                        &store,
                        &accounts,
                        management.as_ref(),
                        &mut providers,
                        *job,
                    )
                    .await;
                }
                AccountCommand::ConfigureProvider(job) => {
                    handle_provider_configure(
                        ProviderConfigureContext {
                            profile_id: &profile_id,
                            store: &store,
                            accounts: &mut accounts,
                            snapshot: &snapshot,
                            vault: vault.as_ref(),
                            management: management.as_ref(),
                            providers: &mut providers,
                            pending_catalog_discoveries: &mut pending_catalog_discoveries,
                            endpoint_validator: Arc::clone(&provider_endpoint_validator),
                            model_discoverer: model_discoverer.as_ref(),
                        },
                        *job,
                    )
                    .await;
                }
                AccountCommand::RemoveProvider(job) => {
                    let refresh_in_progress = refreshing_providers.contains(&job.provider);
                    handle_provider_remove(
                        &store,
                        &accounts,
                        management.as_ref(),
                        &mut providers,
                        refresh_in_progress,
                        *job,
                    )
                    .await;
                }
                AccountCommand::SetProviderTrust(job) => {
                    handle_provider_set_trust(
                        &profile_id,
                        &store,
                        &accounts,
                        management.as_ref(),
                        &mut providers,
                        *job,
                    )
                    .await;
                }
                AccountCommand::ProbeProviderModels(job) => {
                    if draining {
                        respond_error(
                            &job.route,
                            ERROR_CODE_BUSY,
                            "account actor is shutting down",
                            true,
                        );
                        break 'operation Ok(());
                    }
                    begin_provider_models_probe(
                        &accounts,
                        vault.as_ref(),
                        &providers,
                        &model_discoverer,
                        &mut model_refreshes,
                        &mut model_refresh_routes,
                        *job,
                    );
                }
                AccountCommand::RefreshProviderModels {
                    provider,
                    account_alias,
                    completed,
                } => {
                    if draining {
                        respond_model_refresh_error(
                            &completed,
                            ERROR_CODE_BUSY,
                            "account actor is shutting down",
                            true,
                            None,
                        );
                        break 'operation Ok(());
                    }
                    begin_provider_models_refresh(
                        &store,
                        &accounts,
                        &providers,
                        &profile_id,
                        &source_registry,
                        broker.as_ref(),
                        &model_discoverer,
                        &commands,
                        &mut model_refreshes,
                        &mut model_refresh_routes,
                        &mut model_refresh_followers,
                        &mut refreshing_providers,
                        provider,
                        account_alias,
                        completed,
                    )
                    .await;
                    publish_inventory_states(&store, management.as_ref(), &accounts, &providers)
                        .await;
                }
                AccountCommand::ProviderModelsRefreshCompleted {
                    provider,
                    account_alias,
                    explicit_account,
                    producer,
                    cache_key,
                    expected_active_cache_key,
                    cached,
                    result,
                    completed,
                } => {
                    refreshing_providers.remove(&provider);
                    if producer.alias.as_ref() != account_alias.as_ref()
                        || producer.cache_key != cache_key
                        || !refresh_completion_is_current(
                            &producer,
                            &profile_id,
                            &accounts,
                            &providers,
                        )
                        || active_catalog_cache_key(&provider, &accounts, &providers).as_ref()
                            != expected_active_cache_key.as_ref()
                    {
                        // A switch happened during the network flight. Its new
                        // discovery remains queued; never publish the old rows.
                        let completed = ProviderModelsRefreshCompletion::with_followers(
                            completed,
                            model_refresh_followers
                                .remove(&provider)
                                .unwrap_or_default(),
                        );
                        respond_model_refresh_error(
                            &completed,
                            ERROR_CODE_BUSY,
                            "catalog credential changed during model refresh",
                            true,
                            None,
                        );
                        break 'operation Ok(());
                    }
                    // A credential committed while this provider was refreshing
                    // shares that bounded flight instead of opening a follower.
                    pending_catalog_discoveries.remove(&provider);
                    let completed = ProviderModelsRefreshCompletion::with_followers(
                        completed,
                        model_refresh_followers
                            .remove(&provider)
                            .unwrap_or_default(),
                    );
                    reconcile_catalog_selection_scope(&provider, &accounts, &mut providers);
                    finish_provider_models_refresh(
                        ProviderModelsRefreshContext {
                            profile_id: &profile_id,
                            store: &store,
                            accounts: &accounts,
                            management: management.as_ref(),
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
                    publish_inventory_states(&store, management.as_ref(), &accounts, &providers)
                        .await;
                }
                AccountCommand::RefreshGcloud {
                    source,
                    descriptor,
                    completed,
                } => {
                    let result = async {
                        let current = accounts
                            .get(&descriptor.alias)
                            .ok_or_else(lifecycle::pending_error)?;
                        let expected =
                            ProviderModelCacheKey::for_account(&descriptor.provider, &descriptor);
                        if ProviderModelCacheKey::for_account(&current.provider, current)
                            != expected
                        {
                            return Err(lifecycle::pending_error());
                        }
                        let (updated, _) = refresh_gcloud_account(
                            &store,
                            &mut accounts,
                            vault.clone(),
                            &snapshot,
                            management.as_ref(),
                            &mut providers,
                            source,
                        )
                        .await?;
                        if ProviderModelCacheKey::for_account(&updated.provider, &updated)
                            != expected
                        {
                            return Err(lifecycle::pending_error());
                        }
                        vault.resolve(&updated.alias)
                    }
                    .await;
                    let _ = completed.send(result);
                }
                AccountCommand::BeginOAuthRefresh {
                    descriptor,
                    expected,
                    completed,
                } => {
                    let result = begin_oauth_refresh(
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &store,
                        &descriptor,
                        &expected,
                        &refresh_fences,
                    )
                    .await;
                    let _ = completed.send(result);
                }
                AccountCommand::BeginOAuthImportHeal {
                    descriptor,
                    expected,
                    completed,
                } => {
                    let linked_source = source_registry.lock().ok().and_then(|registry| {
                        registry.find_by_alias(descriptor.alias.as_str()).cloned()
                    });
                    let result = if crate::android_policy::enabled() && linked_source.is_some() {
                        crate::oauth::require_credential_import_available()
                            .map(|()| OAuthImportHealResult::NotImported)
                    } else if let Some(linked_source) = linked_source.filter(|source| {
                        crate::device_discovery::linked_kind_yields_access(source.kind)
                    }) {
                        let source_id = linked_source.id;
                        let before = accounts.list().to_vec();
                        let mut reconciled = source_registry
                            .lock()
                            .map_err(|_| {
                                HaiderError::new(
                                    ErrorCode::Internal,
                                    "credential source registry is unavailable",
                                    true,
                                )
                            })
                            .and_then(|mut registry| {
                                let reconciled =
                                    reconcile_credential_sources(&mut registry, &mut accounts);
                                publish_source_snapshot(&source_snapshot, &registry, &accounts);
                                reconciled?;
                                refresh_resolver_snapshot(&snapshot, &accounts);
                                Ok(OAuthImportHealResult::LiveOwnerStore { source: source_id })
                            });
                        if before != accounts.list() {
                            refresh_resolver_snapshot(&snapshot, &accounts);
                            finish_catalog_account_mutation(
                                &store,
                                &before,
                                &accounts,
                                &mut providers,
                                &mut pending_catalog_discoveries,
                            )
                            .await;
                            if let Err(error) = publish_next_management_revision_with_inventory(
                                &store,
                                &snapshot,
                                management.as_ref(),
                                &accounts,
                                &providers,
                            )
                            .await
                            {
                                reconciled = Err(error);
                            }
                        }
                        reconciled
                    } else {
                        handle_oauth_import_heal(
                            &store,
                            &mut accounts,
                            Arc::clone(&vault),
                            &snapshot,
                            management.as_ref(),
                            &mut providers,
                            &mut pending_catalog_discoveries,
                            &reserved_aliases,
                            &refresh_fences,
                            &linked_account_aliases(&source_registry),
                            &descriptor,
                            &expected,
                            Arc::clone(&claude_native),
                        )
                        .await
                    };
                    let _ = completed.send(result);
                }
                AccountCommand::ExpireOAuthRefresh {
                    descriptor,
                    expected,
                    completed,
                } => {
                    let result = expire_oauth_refresh(
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &store,
                        &descriptor,
                        &expected,
                        &refresh_fences,
                    )
                    .await;
                    let _ = completed.send(result);
                }
                AccountCommand::ApplyOAuthRefresh {
                    descriptor,
                    expected,
                    encoded_bundle,
                    completed,
                } => {
                    let result = apply_oauth_refresh(
                        &mut accounts,
                        Arc::clone(&vault),
                        &snapshot,
                        management.as_ref(),
                        &store,
                        &descriptor,
                        &expected,
                        encoded_bundle,
                        &refresh_fences,
                        &force_stop,
                    )
                    .await;
                    let result = if result.is_ok() {
                        lifecycle::finish(&store, management.as_ref(), &accounts, &providers, false)
                            .await
                            .map_err(|_| RefreshApplyError::Persist)
                    } else {
                        result
                    };
                    let _ = completed.send(result);
                }
                AccountCommand::ResolveUsageAlternate {
                    provider,
                    model,
                    account,
                    limit,
                    completed,
                } => {
                    let result = if accounts
                        .active_for_provider(&provider)
                        .is_some_and(|active| active.alias == account)
                    {
                        // The original request already recorded its health at
                        // park time. Select a confirmed alternate atomically with
                        // the current selection check, without replaying that
                        // request's limit against a later saved account context.
                        resolve_account_with_health(
                            &store,
                            &mut accounts,
                            vault.as_ref(),
                            &snapshot,
                            management.as_ref(),
                            &mut providers,
                            &mut pending_catalog_discoveries,
                            &provider,
                            Some(&model),
                            Some((
                                account,
                                RotationTrigger::RateLimit {
                                    until_ms: limit
                                        .resets_at_ms
                                        .unwrap_or_else(|| unix_ms_after(Duration::from_secs(60))),
                                    window: Some(limit.window),
                                    reset_unknown: limit.resets_at_ms.is_none(),
                                },
                            )),
                            false,
                        )
                        .await
                    } else {
                        Err(unconfirmed_alternate_resume())
                    };
                    let _ = completed.send(result);
                }
                AccountCommand::ResolveCredential {
                    provider,
                    model,
                    failure,
                    quota_account,
                    require_quota_match,
                    completed,
                } => {
                    if require_quota_match
                        && let Some((from, _)) = &failure
                        && let Some(descriptor) = accounts.get(from).cloned()
                    {
                        if descriptor.provider != provider {
                            let _ = completed.send(Err(HaiderError::new(
                                ErrorCode::InvalidArgument,
                                "account does not belong to the request provider",
                                false,
                            )));
                            break 'operation Ok(());
                        }
                        // A pending replacement may retain its prior publication.
                        // A successful resolution follows the saved descriptor.
                        refresh_resolver_snapshot(&snapshot, &accounts);
                        let current = resolved_quota_account(&store, &descriptor).await;
                        if quota_account.is_none()
                            || !haider_core::UsageMeterAccount::same_context(
                                quota_account.as_ref(),
                                current.as_ref(),
                            )
                        {
                            // Repeated missing authority cannot authorize a health
                            // write. It may still route to a healthy alternate,
                            // without assigning this failure to the saved account.
                            if quota_account.is_none()
                                && current.is_none()
                                && failure.as_ref().is_some_and(|(_, trigger)| {
                                    matches!(trigger, RotationTrigger::RateLimit { .. })
                                })
                            {
                                let alternate = resolve_account_with_health(
                                    &store,
                                    &mut accounts,
                                    vault.as_ref(),
                                    &snapshot,
                                    management.as_ref(),
                                    &mut providers,
                                    &mut pending_catalog_discoveries,
                                    &provider,
                                    model.as_deref(),
                                    failure.clone(),
                                    false,
                                )
                                .await;
                                match alternate {
                                    Ok(alternate) => {
                                        let _ = completed.send(Ok(alternate));
                                        break 'operation Ok(());
                                    }
                                    Err(error) if error.code == ErrorCode::CredentialLimited => {}
                                    Err(error) => {
                                        let _ = completed.send(Err(error));
                                        break 'operation Ok(());
                                    }
                                }
                            }
                            // The failure belongs to an earlier key/account. Resolve
                            // its successor without applying the old failure to it.
                            let _ = completed.send(Ok(ResolvedAccount {
                                descriptor,
                                quota_account: current,
                                rotation: None,
                            }));
                            break 'operation Ok(());
                        }
                    }
                    let result = resolve_account(
                        &store,
                        &mut accounts,
                        vault.as_ref(),
                        &snapshot,
                        management.as_ref(),
                        &mut providers,
                        &mut pending_catalog_discoveries,
                        &provider,
                        model.as_deref(),
                        failure,
                    )
                    .await;
                    let _ = completed.send(result);
                }
                AccountCommand::ResolveSelectedCredential {
                    provider,
                    alias,
                    completed,
                } => {
                    let result = match accounts.get(&alias).cloned() {
                        Some(descriptor) if descriptor.provider == provider => {
                            refresh_resolver_snapshot(&snapshot, &accounts);
                            Ok(ResolvedAccount {
                                quota_account: resolved_quota_account(&store, &descriptor).await,
                                descriptor,
                                rotation: None,
                            })
                        }
                        Some(_) => Err(HaiderError::new(
                            ErrorCode::InvalidArgument,
                            "selected account does not belong to the session provider",
                            false,
                        )),
                        None => Err(HaiderError::new(
                            ErrorCode::CredentialMissing,
                            "selected account is unavailable",
                            false,
                        )),
                    };
                    let _ = completed.send(result);
                }
                AccountCommand::MarkLimited {
                    alias,
                    quota_account,
                    until_ms,
                    window,
                    reset_unknown,
                    completed,
                } => {
                    let current = match accounts.get(&alias) {
                        Some(descriptor) => resolved_quota_account(&store, descriptor).await,
                        None => None,
                    };
                    if quota_account.is_none()
                        || !haider_core::UsageMeterAccount::same_context(
                            quota_account.as_ref(),
                            current.as_ref(),
                        )
                    {
                        let _ =
                            completed.send(Ok(accounts.get(&alias).map(|row| row.status.clone())));
                        break 'operation Ok(());
                    }
                    let status = merged_limited_status(
                        accounts.get(&alias).map(|descriptor| &descriptor.status),
                        until_ms,
                        window,
                        reset_unknown,
                        unix_ms_after(Duration::ZERO),
                    );
                    let result = accounts.lifecycle_set_status(&alias, status.clone());
                    let result = match result {
                        Ok(()) => {
                            refresh_resolver_snapshot(&snapshot, &accounts);
                            publish_next_management_revision(
                                &store,
                                &snapshot,
                                management.as_ref(),
                                &accounts,
                            )
                            .await
                            .map(|_| Some(status))
                        }
                        Err(error) => Err(error),
                    };
                    let _ = completed.send(result);
                }
            }
            Ok(())
        };
        completion
            .complete(outcome, &store, management.as_ref(), &accounts, &providers)
            .await;
        if *force_stop.borrow() {
            break;
        }
    }
}

async fn backfill_oauth_identities(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
) -> bool {
    let targets = accounts
        .list()
        .iter()
        .filter(|descriptor| {
            descriptor.auth_method == AuthMethod::OAuth && descriptor.account_identity.is_none()
        })
        .map(|descriptor| (descriptor.alias.clone(), descriptor.provider.clone()))
        .collect::<Vec<_>>();
    let mut changed = false;
    for (alias, provider) in targets {
        let stored = match vault.resolve(&alias) {
            Ok(stored) => stored,
            Err(error) => {
                let reason = if error.code == ErrorCode::CredentialMissing {
                    CredentialAttentionReason::SourceGone
                } else {
                    CredentialAttentionReason::SourceUnreadable
                };
                if accounts.get(&alias).is_some_and(|descriptor| {
                    descriptor.status != CredentialStatus::NeedsAttention { reason }
                }) && accounts
                    .lifecycle_set_status(&alias, CredentialStatus::NeedsAttention { reason })
                    .is_ok()
                {
                    changed = true;
                }
                continue;
            }
        };
        let bundle = match haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()) {
            Ok(bundle) => bundle,
            Err(_) => {
                let status = CredentialStatus::NeedsAttention {
                    reason: CredentialAttentionReason::SourceUnreadable,
                };
                if accounts
                    .get(&alias)
                    .is_some_and(|descriptor| descriptor.status != status)
                    && accounts.lifecycle_set_status(&alias, status).is_ok()
                {
                    changed = true;
                }
                continue;
            }
        };
        let identity = bundle
            .account_identity
            .clone()
            .or_else(|| {
                let source = haider_provider::oauth_identity_source(&provider)?;
                source
                    .identity_from_tokens(&haider_provider::OAuthTokens {
                        access_token: bundle.access_token(),
                        refresh_token: bundle.refresh_token(),
                        id_token: bundle.id_token(),
                        captured_at: unix_ms_after(Duration::ZERO),
                    })
                    .ok()
                    .flatten()
            })
            .or_else(|| {
                // Same rule as a fresh login without an account coordinate:
                // the grant identity is the account boundary.
                grant_identity_backfill(&provider).then(|| {
                    crate::oauth::grant_account_identity(
                        &provider,
                        &bundle.issuer,
                        &bundle.identity,
                        unix_ms_after(Duration::ZERO),
                    )
                })
            });
        if let Some(identity) = identity
            && accounts
                .lifecycle_backfill_identity(&alias, identity)
                .unwrap_or(false)
        {
            changed = true;
        }
    }
    changed
}

/// A pre-973 Claude row carries a synthetic token hash rather than an account
/// coordinate. Probe only that row's own unexpired access token and retain all
/// rows and vault slots; duplicate hints provide the explicit merge path.
#[async_trait::async_trait]
trait LegacyAnthropicProfileSource: Send + Sync {
    async fn identity(&self, access_token: &[u8], issuer: &str) -> Option<AccountIdentity>;
}

struct ProductionLegacyAnthropicProfile;

#[async_trait::async_trait]
impl LegacyAnthropicProfileSource for ProductionLegacyAnthropicProfile {
    async fn identity(&self, access_token: &[u8], issuer: &str) -> Option<AccountIdentity> {
        crate::oauth::legacy_anthropic_profile_identity(access_token, issuer).await
    }
}

/// When a legacy identity upgrade runs. An upgrade rewrites the vaulted
/// bundle with a higher generation and advances the refresh fence. While the
/// daemon runs, a row whose refresh is in flight is durably `Expired`
/// (`begin_oauth_refresh`); upgrading it then would make that refresh's
/// commit stale and strand a rotated token, so live upgrades skip `Expired`
/// rows. At actor startup no refresh can be in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityUpgradeScope {
    Startup,
    Live,
}

fn identity_upgrade_permitted(row: &CredentialDescriptor, scope: IdentityUpgradeScope) -> bool {
    match row.status {
        CredentialStatus::Revoked => false,
        CredentialStatus::Expired => scope == IdentityUpgradeScope::Startup,
        CredentialStatus::Ok
        | CredentialStatus::Limited { .. }
        | CredentialStatus::NeedsAttention { .. } => true,
    }
}

/// Wall-clock budget for each legacy Claude profile probe. A pass probes its
/// rows concurrently, so a slow or offline profile endpoint delays the
/// account actor by at most this much; unfinished rows retry next time.
const LEGACY_PROFILE_PROBE_BUDGET: Duration = Duration::from_secs(5);

async fn upgrade_legacy_anthropic_identities(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    refresh_fences: &RefreshFenceRegistry,
    profile: &dyn LegacyAnthropicProfileSource,
    scope: IdentityUpgradeScope,
) -> bool {
    let probes = accounts
        .list()
        .iter()
        .filter(|row| is_legacy_anthropic_row(row, scope))
        .filter_map(|row| {
            legacy_anthropic_access_token(vault, &row.alias).map(|token| (row.alias.clone(), token))
        })
        .collect::<Vec<_>>();
    if probes.is_empty() {
        return false;
    }
    // Concurrent probes, each bounded: a pass takes at most one budget and
    // keeps every probe that finished in time.
    let identities =
        futures_util::future::join_all(probes.iter().map(|(alias, token)| async move {
            let identity = tokio::time::timeout(
                LEGACY_PROFILE_PROBE_BUDGET,
                profile.identity(&token.0, &token.1),
            )
            .await
            .ok()
            .flatten();
            (alias.clone(), identity)
        }))
        .await;
    let mut changed = false;
    for (alias, identity) in identities {
        if let Some(identity) = identity {
            changed |= apply_legacy_anthropic_identity(
                accounts,
                vault,
                refresh_fences,
                &alias,
                identity,
                scope,
            );
        }
    }
    changed
}

fn is_legacy_anthropic_row(row: &CredentialDescriptor, scope: IdentityUpgradeScope) -> bool {
    row.provider == ANTHROPIC_OAUTH_PROVIDER_NAME
        && row.auth_method == AuthMethod::OAuth
        && identity_upgrade_permitted(row, scope)
        && row
            .principal()
            .is_some_and(AccountPrincipal::identity_unverified)
}

/// The row's own still-valid access token, the only credential its profile
/// probe may use.
fn legacy_anthropic_access_token(
    vault: &dyn Vault,
    alias: &CredentialAlias,
) -> Option<(Zeroizing<Vec<u8>>, String)> {
    let secret = vault.resolve(alias).ok()?;
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(secret.expose_secret()).ok()?;
    // The probe goes to the catalog's profile endpoint: only a token that
    // catalog's issuer minted may be sent there (a live token never reaches a
    // debug fake server, nor a fake token the live endpoint).
    (bundle.expires_at_unix_ms > unix_ms_after(Duration::ZERO)
        && crate::oauth::catalog_issuer(ANTHROPIC_OAUTH_PROVIDER_NAME).as_deref()
            == Some(bundle.issuer.as_str()))
    .then(|| {
        (
            Zeroizing::new(bundle.access_token().to_vec()),
            bundle.issuer,
        )
    })
}

async fn upgrade_legacy_anthropic_alias(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    refresh_fences: &RefreshFenceRegistry,
    profile: &dyn LegacyAnthropicProfileSource,
    alias: &CredentialAlias,
    scope: IdentityUpgradeScope,
) -> bool {
    if !accounts
        .get(alias)
        .is_some_and(|row| is_legacy_anthropic_row(row, scope))
    {
        return false;
    }
    let Some(token) = legacy_anthropic_access_token(vault, alias) else {
        return false;
    };
    let Ok(Some(identity)) = tokio::time::timeout(
        LEGACY_PROFILE_PROBE_BUDGET,
        profile.identity(&token.0, &token.1),
    )
    .await
    else {
        return false;
    };
    apply_legacy_anthropic_identity(accounts, vault, refresh_fences, alias, identity, scope)
}

/// Record a verified profile identity in the row's vaulted bundle (so a later
/// refresh keeps it) and in its descriptor. Credentials are never removed;
/// duplicates this reveals are flagged for explicit removal.
fn apply_legacy_anthropic_identity(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    refresh_fences: &RefreshFenceRegistry,
    alias: &CredentialAlias,
    identity: AccountIdentity,
    scope: IdentityUpgradeScope,
) -> bool {
    if !accounts
        .get(alias)
        .is_some_and(|row| is_legacy_anthropic_row(row, scope))
    {
        return false;
    }
    let Ok(secret) = vault.resolve(alias) else {
        return false;
    };
    let Ok(mut bundle) = haider_accounts::OAuthTokenBundleV1::decode(secret.expose_secret()) else {
        return false;
    };
    let Some(generation) = bundle.generation.checked_add(1) else {
        return false;
    };
    bundle.account_identity = Some(identity.clone());
    bundle.generation = generation;
    let Ok(encoded) = bundle.encode() else {
        return false;
    };
    let Some(mut proposed) = accounts.get(alias).cloned() else {
        return false;
    };
    proposed.account_identity = Some(identity.clone());
    if accounts.prepare_replacement(&proposed).is_err() {
        return false;
    }
    if vault.lifecycle_put(alias, &encoded).is_err() {
        return false;
    }
    refresh_fences.invalidate(alias);
    accounts
        .lifecycle_set_identity(alias, Some(identity))
        .is_ok()
}

/// Linked aliases (`linked_aliases`, from the credential source registry)
/// are skipped: their source file owns the token and startup reconciliation
/// rewrites the row from it, so the upgrade would only write a short-lived
/// Haider vault copy of a source-owned credential.
fn upgrade_legacy_openai_identities(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    refresh_fences: &RefreshFenceRegistry,
    linked_aliases: &HashSet<String>,
    scope: IdentityUpgradeScope,
) -> bool {
    let aliases = accounts
        .list()
        .iter()
        .filter(|row| {
            !linked_aliases.contains(row.alias.as_str())
                && row.provider == OPENAI_OAUTH_PROVIDER_NAME
                && row.auth_method == AuthMethod::OAuth
                && identity_upgrade_permitted(row, scope)
                && !row
                    .account_identity
                    .as_ref()
                    .and_then(|identity| identity.account_id.as_deref())
                    .is_some_and(|id| id.starts_with("user:"))
        })
        .map(|row| row.alias.clone())
        .collect::<Vec<_>>();
    let Some(source) = haider_provider::oauth_identity_source(OPENAI_OAUTH_PROVIDER_NAME) else {
        return false;
    };
    let mut changed = false;
    for alias in aliases {
        let Ok(secret) = vault.resolve(&alias) else {
            continue;
        };
        let Ok(mut bundle) = haider_accounts::OAuthTokenBundleV1::decode(secret.expose_secret())
        else {
            continue;
        };
        let Ok(Some(identity)) = source.identity_from_tokens(&haider_provider::OAuthTokens {
            access_token: bundle.access_token(),
            refresh_token: bundle.refresh_token(),
            id_token: bundle.id_token(),
            captured_at: unix_ms_after(Duration::ZERO),
        }) else {
            continue;
        };
        if !identity
            .account_id
            .as_deref()
            .is_some_and(|id| id.starts_with("user:"))
        {
            continue;
        }
        bundle.account_identity = Some(identity.clone());
        let Some(generation) = bundle.generation.checked_add(1) else {
            continue;
        };
        bundle.generation = generation;
        let Some(mut proposed) = accounts.get(&alias).cloned() else {
            continue;
        };
        proposed.account_identity = Some(identity.clone());
        if let Ok(encoded) = bundle.encode()
            && accounts.prepare_replacement(&proposed).is_ok()
            && vault.lifecycle_put(&alias, &encoded).is_ok()
        {
            refresh_fences.invalidate(&alias);
            if accounts
                .lifecycle_set_identity(&alias, Some(identity))
                .is_ok()
            {
                changed = true;
            }
        }
    }
    changed
}

/// Account aliases currently linked to an enrolled credential source.
fn linked_account_aliases(
    source_registry: &Arc<StdMutex<CredentialSourceRegistry>>,
) -> HashSet<String> {
    source_registry
        .lock()
        .map(|registry| {
            registry
                .records()
                .iter()
                .filter_map(|record| record.account_alias.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Registered token-endpoint-grant providers whose logins carry no account
/// coordinate of their own.
fn grant_identity_backfill(provider: &str) -> bool {
    matches!(
        provider,
        ANTHROPIC_OAUTH_PROVIDER_NAME
            | haider_provider::KIMI_OAUTH_PROVIDER_NAME
            | haider_provider::GROK_OAUTH_PROVIDER_NAME
    )
}

fn adoption_notice(
    candidate: &haider_rpc::DeviceCredentialCandidateWire,
    accounts: &[CredentialDescriptor],
) -> Option<haider_rpc::AccountAdoptionAvailable> {
    if !candidate.import_supported || !matches!(candidate.source.as_str(), "codex" | "claude-code")
    {
        return None;
    }
    let identity = candidate.identity.as_ref();
    let email = identity.and_then(|identity| identity.email.clone());
    let already_present = accounts.iter().any(|descriptor| {
        descriptor.provider == candidate.provider
            && descriptor
                .account_identity
                .as_ref()
                .zip(identity)
                .is_some_and(|(existing, identity)| {
                    if candidate.provider == OPENAI_OAUTH_PROVIDER_NAME {
                        descriptor
                            .principal()
                            .zip(AccountPrincipal::new(&candidate.provider, Some(identity)))
                            .is_some_and(|(left, right)| left.same_account(right))
                    } else {
                        account_identities_match(identity, existing)
                    }
                })
    });
    (!already_present).then(|| haider_rpc::AccountAdoptionAvailable {
        source: candidate.source.clone(),
        email,
    })
}

fn account_identities_match(candidate: &AccountIdentity, existing: &AccountIdentity) -> bool {
    if let Some((candidate, existing)) = candidate
        .account_id
        .as_deref()
        .zip(existing.account_id.as_deref())
    {
        return candidate == existing;
    }
    if let Some((candidate, existing)) = candidate.email.as_deref().zip(existing.email.as_deref()) {
        return AccountIdentity::emails_match(candidate, existing);
    }
    // Claude Code currently exposes only a provider-normalized subscription
    // identity. Match that complete available tuple, but never let it
    // override a disagreeing stable email/account id.
    if candidate.account_id.is_some()
        || candidate.email.is_some()
        || existing.account_id.is_some()
        || existing.email.is_some()
    {
        return false;
    }
    (candidate.display_name.is_some() || candidate.plan.is_some())
        && candidate.display_name == existing.display_name
        && candidate.plan == existing.plan
        && candidate.issuer == existing.issuer
}

/// A probe lives in the same bounded catalog transport as a refresh, but
/// publishes only its reply. The actor and connection keepalive keep running
/// while the network worker waits; cancellation drops its zeroizing key copy.
fn begin_provider_models_probe(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    discoverer: &Arc<dyn ProviderModelDiscoverer>,
    tasks: &mut JoinSet<()>,
    routes: &mut HashMap<tokio::task::Id, (String, ProviderModelsRefreshCompletion, bool)>,
    mut job: ProviderModelsProbeJob,
) {
    job.origin = job.origin.trim().trim_end_matches('/').to_owned();
    if let Some(profile) = providers.get(&job.provider)
        && matches!(profile.provenance, ProviderProvenance::Custom)
        && profile.base_url.as_deref() != Some(job.origin.as_str())
        && let Err(error) = providers.validate_repoint_origin_claim(&job.provider, &job.origin)
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let source = match job.api_family {
        ProviderApiFamilyWire::OpenAiChatCompletions => CatalogSource::OpenAiCompatible {
            origin: job.origin.clone(),
        },
        ProviderApiFamilyWire::AnthropicMessages => CatalogSource::AnthropicCompatible {
            origin: job.origin.clone(),
        },
        _ => {
            respond_error(
                &job.route,
                ERROR_CODE_INVALID_ARGUMENT,
                "custom provider model discovery requires the openai or anthropic API family",
                false,
            );
            return;
        }
    };
    if let Some(profile) = providers.get(&job.provider)
        && !matches!(profile.provenance, ProviderProvenance::Custom)
    {
        respond_error(
            &job.route,
            ERROR_CODE_INVALID_ARGUMENT,
            "model probes cannot override release-owned provider origins",
            false,
        );
        return;
    }
    if job.keyless && job.probe_secret.is_some() {
        respond_error(
            &job.route,
            ERROR_CODE_INVALID_ARGUMENT,
            "a no-auth provider must not carry a probe credential",
            false,
        );
        return;
    }
    if !job.keyless && job.probe_secret.is_none() {
        let Some(descriptor) = accounts.active_for_provider(&job.provider) else {
            respond_provider_probe_error(&job.route, &job.provider, CatalogError::Unauthorized);
            return;
        };
        if descriptor.auth_method != AuthMethod::ApiKey {
            respond_provider_probe_error(&job.route, &job.provider, CatalogError::Unauthorized);
            return;
        }
        match vault.resolve(&descriptor.alias) {
            Ok(credential) => {
                job.probe_secret = Some(Zeroizing::new(credential.expose_secret().to_vec()));
            }
            Err(_) => {
                respond_provider_probe_error(&job.route, &job.provider, CatalogError::Unauthorized);
                return;
            }
        }
    }
    let route = ProviderModelsRefreshCompletion::Wire(job.route.clone());
    let provider = job.provider.clone();
    let discoverer = Arc::clone(discoverer);
    let task = tasks.spawn(async move {
        let secret = match job
            .probe_secret
            .as_deref()
            .map(|secret| std::str::from_utf8(secret))
            .transpose()
        {
            Ok(secret) => secret,
            Err(_) => {
                respond_provider_probe_error(&job.route, &job.provider, CatalogError::Unauthorized);
                return;
            }
        };
        let destination = discoverer.destination(&source);
        match discoverer.discover(source, destination, secret, None).await {
            Ok(catalog) => {
                let models = catalog
                    .models
                    .into_iter()
                    .map(|model| model.slug)
                    .collect::<Vec<_>>();
                if models
                    .iter()
                    .any(|model| !haider_provider::compatible_model_id_is_display_safe(model))
                {
                    respond_provider_probe_error(
                        &job.route,
                        &job.provider,
                        CatalogError::InvalidBody {
                            reason: "model catalog id contains characters that cannot be displayed safely".to_owned(),
                        },
                    );
                    return;
                }
                if secret
                    .filter(|key| !key.is_empty())
                    .is_some_and(|key| models.iter().any(|model| model.contains(key)))
                {
                    respond_provider_probe_error(
                        &job.route,
                        &job.provider,
                        CatalogError::InvalidBody {
                            reason: "model catalog response contains credential material"
                                .to_owned(),
                        },
                    );
                    return;
                }
                if models.is_empty() {
                    respond_provider_probe_error(&job.route, &job.provider, CatalogError::Empty);
                    return;
                }
                let default_model = models.first().cloned();
                respond(
                    &job.route,
                    ResponseBody::ProviderModelsProbe {
                        provider: job.provider,
                        models,
                        default_model,
                    },
                );
            }
            Err(error) => respond_provider_probe_error(
                &job.route,
                &job.provider,
                redact_probe_error(error, secret),
            ),
        }
    });
    routes.insert(task.id(), (provider, route, false));
}

fn redact_probe_error(error: CatalogError, secret: Option<&str>) -> CatalogError {
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        return error;
    };
    match error {
        CatalogError::Transport { reason } => CatalogError::Transport {
            reason: reason.replace(secret, "<redacted>"),
        },
        CatalogError::Unsupported { reason } => CatalogError::Unsupported {
            reason: reason.replace(secret, "<redacted>"),
        },
        CatalogError::Unavailable { reason } => CatalogError::Unavailable {
            reason: reason.replace(secret, "<redacted>"),
        },
        CatalogError::InvalidBody { reason } => CatalogError::InvalidBody {
            reason: reason.replace(secret, "<redacted>"),
        },
        other => other,
    }
}

fn linked_catalog_credential(
    source: &CredentialSourceRecord,
    descriptor: &CredentialDescriptor,
) -> Result<[u8; 32], HaiderError> {
    let material = crate::device_discovery::read_linked_source(source).map_err(|_| {
        HaiderError::new(
            ErrorCode::CredentialMissing,
            "linked credential changed before catalog discovery",
            true,
        )
    })?;
    if material.credential_digest != descriptor.credential_digest {
        return Err(HaiderError::new(
            ErrorCode::CredentialMissing,
            "linked credential changed before catalog discovery",
            true,
        ));
    }
    let encoded = material.encoded_bundle.ok_or_else(|| {
        HaiderError::new(
            ErrorCode::CredentialMissing,
            "linked credential has no usable access bundle",
            false,
        )
    })?;
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(&encoded)?;
    Ok(*blake3::hash(bundle.access_token()).as_bytes())
}

fn linked_source_for_catalog(
    source_registry: &Arc<StdMutex<CredentialSourceRegistry>>,
    descriptor: Option<&CredentialDescriptor>,
) -> Result<Option<CredentialSourceRecord>, HaiderError> {
    let Some(descriptor) = descriptor else {
        return Ok(None);
    };
    let registry = source_registry.lock().map_err(|_| {
        HaiderError::new(
            ErrorCode::CredentialMissing,
            "linked credential source registry is unavailable",
            true,
        )
    })?;
    Ok(registry
        .records()
        .iter()
        .find(|source| {
            source.enabled && source.account_alias.as_deref() == Some(descriptor.alias.as_str())
        })
        .cloned())
}

#[allow(clippy::too_many_arguments)]
async fn begin_provider_models_refresh(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    profile_id: &str,
    source_registry: &Arc<StdMutex<CredentialSourceRegistry>>,
    broker: Option<&CredentialBroker>,
    model_discoverer: &Arc<dyn ProviderModelDiscoverer>,
    commands: &mpsc::Sender<AccountCommand>,
    refresh_tasks: &mut JoinSet<()>,
    refresh_routes: &mut HashMap<tokio::task::Id, (String, ProviderModelsRefreshCompletion, bool)>,
    refresh_followers: &mut HashMap<String, Vec<ProviderModelsRefreshCompletion>>,
    refreshing_providers: &mut HashSet<String>,
    provider: String,
    account_alias: Option<CredentialAlias>,
    completed: ProviderModelsRefreshCompletion,
) {
    let explicit_account = account_alias.is_some();
    let Some((source, auth_requirement)) = catalog_source(&provider, providers) else {
        respond_provider_models_unavailable(
            &completed,
            &provider,
            "provider does not expose a subscription model catalog",
        );
        return;
    };
    if refreshing_providers.contains(&provider) {
        let active_is_automatic =
            refresh_routes
                .values()
                .any(|(active_provider, active_completion, refresh)| {
                    *refresh
                        && active_provider == &provider
                        && matches!(
                            active_completion,
                            ProviderModelsRefreshCompletion::Automatic
                        )
                });
        if account_alias.is_none()
            && active_is_automatic
            && !matches!(completed, ProviderModelsRefreshCompletion::Automatic)
        {
            refresh_followers
                .entry(provider)
                .or_default()
                .push(completed);
            return;
        }
        respond_model_refresh_error(
            &completed,
            ERROR_CODE_BUSY,
            "a model refresh is already running for this provider",
            true,
            None,
        );
        return;
    }
    let expected_auth = match auth_requirement {
        ProviderAuthRequirementWire::OAuth => Some(AuthMethod::OAuth),
        ProviderAuthRequirementWire::ApiKey => Some(AuthMethod::ApiKey),
        ProviderAuthRequirementWire::None => None,
        _ => {
            let reason = "provider model discovery has an unsupported authentication requirement";
            providers.lifecycle_models_unavailable(&provider, reason.to_owned());
            respond_provider_models_unavailable(&completed, &provider, reason);
            return;
        }
    };
    let descriptors = if let Some(expected_auth) = expected_auth {
        match model_refresh_candidates(accounts, &provider, expected_auth, account_alias.as_ref()) {
            Ok(descriptors) => descriptors,
            Err(error) => {
                if account_alias.is_none() {
                    providers.lifecycle_models_unavailable(&provider, error.message.clone());
                }
                let code = if error.code == ErrorCode::InvalidArgument {
                    ERROR_CODE_INVALID_ARGUMENT
                } else {
                    ERROR_CODE_CREDENTIAL_MISSING
                };
                respond_model_refresh_error(
                    &completed,
                    code,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
        }
    } else {
        Vec::new()
    };
    let broker = if !descriptors.is_empty() {
        let Some(broker) = broker.cloned() else {
            let message = if expected_auth == Some(AuthMethod::OAuth) {
                "OAuth credential broker is unavailable"
            } else {
                "credential broker is unavailable"
            };
            providers.lifecycle_models_unavailable(&provider, message.to_owned());
            respond_model_refresh_error(
                &completed,
                ERROR_CODE_CREDENTIAL_MISSING,
                message,
                true,
                None,
            );
            return;
        };
        Some(broker)
    } else {
        None
    };
    let expected_active_cache_key = active_catalog_cache_key(&provider, accounts, providers);
    let cache_key = descriptors.first().map_or_else(
        || ProviderModelCacheKey::public(&provider),
        |descriptor| ProviderModelCacheKey::for_account(&provider, descriptor),
    );
    let mut task_producer = CatalogProducer {
        profile: profile_id.to_owned(),
        provider: provider.clone(),
        source: source.clone(),
        origin: providers
            .get(&provider)
            .and_then(|profile| profile.base_url.clone()),
        auth: auth_requirement,
        alias: descriptors.first().map(|row| row.alias.clone()),
        incarnation: descriptors.first().map(|row| row.incarnation),
        cache_key: cache_key.clone(),
    };
    let mut linked_sources = HashMap::new();
    for descriptor in &descriptors {
        match linked_source_for_catalog(source_registry, Some(descriptor)) {
            Ok(source) => {
                linked_sources.insert(descriptor.alias.clone(), source);
            }
            Err(error) => {
                respond_model_refresh_error(
                    &completed,
                    ERROR_CODE_CREDENTIAL_MISSING,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
        }
    }
    let catalog_evidence = providers.catalog_evidence_cache();
    let can_revalidate = {
        let evidence = catalog_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        evidence.can_revalidate(&catalog_evidence_scope(&task_producer))
    };
    let cached_read = if can_revalidate {
        store.provider_models(cache_key.clone().into()).await
    } else {
        Ok(None)
    };
    let mut cached = match cached_read {
        Ok(cached) => cached,
        Err(error) => {
            providers.lifecycle_models_unavailable(&provider, error.message.clone());
            respond_model_refresh_error(
                &completed,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
                None,
            );
            return;
        }
    };
    let etag = catalog_refresh_etag(&provider, cached.as_ref());
    refreshing_providers.insert(provider.clone());
    let store = store.clone();
    let commands = commands.clone();
    let model_discoverer = Arc::clone(model_discoverer);
    let task_provider = provider.clone();
    let mut task_cache_key = cache_key;
    let task_completed = completed.clone();
    let refresh_task = refresh_tasks.spawn(async move {
        let mut source_mismatch = false;
        let (task_account_alias, result) = if let Some(broker) = broker {
            let mut attempts = descriptors.into_iter().peekable();
            let mut final_alias = None;
            let mut final_result = ProviderModelsRefreshResult::Credential(HaiderError::new(
                ErrorCode::Internal,
                "model discovery credential state is inconsistent",
                false,
            ));
            while let Some(descriptor) = attempts.next() {
                final_alias = Some(descriptor.alias.clone());
                let attempt_key = ProviderModelCacheKey::for_account(&task_provider, &descriptor);
                task_producer.alias = Some(descriptor.alias.clone());
                task_producer.incarnation = Some(descriptor.incarnation);
                task_producer.cache_key = attempt_key.clone();
                if attempt_key != task_cache_key {
                    let can_revalidate = {
                        let evidence = catalog_evidence
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        evidence.can_revalidate(&catalog_evidence_scope(&task_producer))
                    };
                    let cached_read = if can_revalidate {
                        store.provider_models(attempt_key.clone().into()).await
                    } else {
                        Ok(None)
                    };
                    cached = match cached_read {
                        Ok(cached) => cached,
                        Err(error) => {
                            final_result = ProviderModelsRefreshResult::Credential(error);
                            break;
                        }
                    };
                    task_cache_key = attempt_key;
                }
                let etag = catalog_refresh_etag(&task_provider, cached.as_ref());
                let (result, mismatch) = discover_models_with_account(
                    &broker,
                    &descriptor,
                    model_discoverer.as_ref(),
                    source.clone(),
                    etag.as_deref(),
                    linked_sources.remove(&descriptor.alias).flatten().as_ref(),
                )
                .await;
                final_result = result;
                source_mismatch |= mismatch;
                if mismatch
                    || !final_result.is_account_specific_failure()
                    || attempts.peek().is_none()
                {
                    break;
                }
            }
            (final_alias, final_result)
        } else if descriptors.is_empty() {
            let destination = model_discoverer.destination(&source);
            (
                None,
                ProviderModelsRefreshResult::Discovery(
                    discover_provider_models_bounded(
                        model_discoverer.as_ref(),
                        source,
                        destination,
                        None,
                        etag.as_deref(),
                    )
                    .await,
                ),
            )
        } else {
            (
                None,
                ProviderModelsRefreshResult::Credential(HaiderError::new(
                    ErrorCode::Internal,
                    "model discovery credential state is inconsistent",
                    false,
                )),
            )
        };
        let _ = commands
            .send(AccountCommand::ProviderModelsRefreshCompleted {
                provider: task_provider.clone(),
                account_alias: task_account_alias,
                explicit_account,
                producer: task_producer,
                cache_key: task_cache_key,
                expected_active_cache_key,
                cached,
                result,
                completed: task_completed,
            })
            .await;
        if source_mismatch {
            tokio::time::sleep(SOURCE_EVENT_COALESCE).await;
            let _ = commands.send(AccountCommand::ReconcileSources).await;
            let _ = commands
                .send(AccountCommand::RetryCatalogAfterSourceReconcile {
                    provider: task_provider,
                })
                .await;
        }
    });
    refresh_routes.insert(refresh_task.id(), (provider, completed, true));
}

fn catalog_refresh_etag(
    provider: &str,
    cached: Option<&haider_core::CachedModels>,
) -> Option<String> {
    let cached = cached?;
    // Pre-973 Codex cache rows lack the Lite routing declaration. Refetch
    // their full body once rather than accepting a 304 that would preserve
    // the old, now unselectable inventory indefinitely.
    if provider == OPENAI_OAUTH_PROVIDER_NAME
        && serde_json::from_str::<Vec<DiscoveredModel>>(&cached.models_json)
            .map(|models| {
                models
                    .iter()
                    .any(|model| model.use_responses_lite.is_none())
            })
            .unwrap_or(true)
    {
        return None;
    }
    cached.etag.clone()
}

struct ProviderModelsRefreshContext<'a> {
    profile_id: &'a str,
    store: &'a SqliteStoreHandle,
    accounts: &'a AccountStore<Box<dyn StoreLike>>,
    management: Option<&'a ManagementSnapshot>,
    providers: &'a ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    completed: &'a ProviderModelsRefreshCompletion,
}

async fn finish_provider_models_refresh(
    context: ProviderModelsRefreshContext<'_>,
    provider: String,
    account_alias: Option<&CredentialAlias>,
    explicit_account: bool,
    cache_key: ProviderModelCacheKey,
    cached: Option<haider_core::CachedModels>,
    result: ProviderModelsRefreshResult,
) {
    let ProviderModelsRefreshContext {
        profile_id,
        store,
        accounts,
        management,
        providers,
        completed,
    } = context;
    let descriptor = account_alias.map_or_else(
        || accounts.active_for_provider(&provider),
        |alias| accounts.get(alias),
    );
    let evidence_scope = catalog_producer_for_account(profile_id, &provider, descriptor, providers)
        .map(|producer| catalog_evidence_scope(&producer));
    let failure_reason = match &result {
        ProviderModelsRefreshResult::Discovery(Ok(_))
        | ProviderModelsRefreshResult::Discovery(Err(CatalogError::NotModified)) => None,
        ProviderModelsRefreshResult::Discovery(Err(error)) => {
            Some(catalog_discovery_failure_message(account_alias, error))
        }
        ProviderModelsRefreshResult::Credential(error) => Some(catalog_credential_failure_message(
            account_alias,
            &error.message,
        )),
    };
    // Fence current facts before the first durable await. Transient failures
    // retain their prior catalog, but every definitive catalog result replaces it.
    let catalog_update = matches!(
        &result,
        ProviderModelsRefreshResult::Discovery(Ok(_))
            | ProviderModelsRefreshResult::Discovery(Err(CatalogError::NotModified
                | CatalogError::Unsupported { .. }
                | CatalogError::Unauthorized))
    ) || matches!(&result, ProviderModelsRefreshResult::Discovery(Err(CatalogError::Empty)) if !haider_provider::has_subscription_static_catalog(&provider))
        || matches!(&result, ProviderModelsRefreshResult::Credential(error) if !error.retryable);
    if catalog_update
        && let Some(scope) = evidence_scope.as_deref()
        && let Err(error) = catalog_facts::begin_update(store, providers, scope).await
    {
        respond_model_refresh_error(
            completed,
            ERROR_CODE_PROVIDER_ERROR,
            &error.message,
            error.retryable,
            None,
        );
        return;
    }
    #[cfg(test)]
    if catalog_update
        && evidence_scope.is_some()
        && let Some(management) = management
    {
        catalog_facts::pause_catalog_update(management).await;
    }
    // An explicit account's own credential failure is reported to its caller
    // but must not mark the provider unavailable while another account works.
    let live_owner = providers.catalog_owners().get(&provider).cloned();
    let owns_live_catalog = live_owner.as_ref() == Some(&cache_key);
    let foreign_live_owner = live_owner.as_ref().is_some_and(|owner| owner != &cache_key);
    let foreign_active_owner = active_catalog_cache_key(&provider, accounts, providers)
        .is_some_and(|owner| owner != cache_key);
    let preserve_global_inventory = explicit_account
        && (foreign_live_owner
            || foreign_active_owner
            || (result.is_account_specific_failure()
                && account_alias.is_some_and(|selected| {
                    providers.get(&provider).is_some_and(|profile| {
                        provider_has_other_usable_account(
                            accounts,
                            &provider,
                            selected,
                            &profile.auth_requirement,
                        )
                    })
                })));
    // Account selection can retire the live slot. Restore this exact owner's
    // evidence before uncertainty is applied, so reactivation cannot turn a
    // known rejection into configured-unverified availability.
    if !preserve_global_inventory
        && let Some(scope) = evidence_scope.as_deref()
        && let Err(error) = providers.lifecycle_restore_catalog_evidence(&provider, scope)
    {
        respond_model_refresh_error(
            completed,
            ERROR_CODE_PROVIDER_ERROR,
            &error.message,
            error.retryable,
            None,
        );
        return;
    }
    if let Some(reason) = failure_reason {
        let unsupported = matches!(
            &result,
            ProviderModelsRefreshResult::Discovery(Err(CatalogError::Unsupported { .. }))
        );
        let rejected = matches!(
            &result,
            ProviderModelsRefreshResult::Discovery(Err(CatalogError::Unauthorized))
        ) || (matches!(
            &result,
            ProviderModelsRefreshResult::Discovery(Err(CatalogError::Empty))
        ) && !haider_provider::has_subscription_static_catalog(&provider))
            || matches!(&result, ProviderModelsRefreshResult::Credential(error) if !error.retryable);
        // Write exact-account negative evidence first, including when a foreign
        // account owns the shared raw inventory. It outranks every positive row.
        let evidence_result = if (unsupported || rejected)
            && let Some(scope) = evidence_scope.as_deref()
        {
            providers.lifecycle_persist_catalog_evidence(
                &provider,
                scope,
                reason.clone(),
                unsupported,
            )
        } else {
            Ok(())
        };
        let deletion_result = if rejected {
            delete_rejected_catalog(store, cache_key.clone()).await
        } else {
            Ok(())
        };
        if preserve_global_inventory {
            if owns_live_catalog && !unsupported && !rejected {
                providers.lifecycle_models_unavailable(&provider, reason);
            }
        } else if unsupported {
            providers.lifecycle_models_unsupported(&provider, reason);
        } else if rejected {
            providers.lifecycle_models_rejected(&provider, reason);
        } else {
            providers.lifecycle_models_unavailable(&provider, reason);
        }
        let published = publish_inventory_states(store, management, accounts, providers).await;
        if catalog_update
            && published
            && evidence_result.is_ok()
            && deletion_result.is_ok()
            && let Some(scope) = evidence_scope.as_deref()
            && let Err(error) = catalog_facts::complete_update(
                store,
                providers,
                scope,
                management,
                providers.catalog_model_source().inventory(&provider),
            )
            .await
        {
            respond_model_refresh_error(
                completed,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
                None,
            );
            return;
        }
        if let Err(error) = deletion_result {
            respond_model_refresh_error(
                completed,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
                None,
            );
            return;
        }
        if let Err(error) = evidence_result {
            respond_model_refresh_error(
                completed,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
                None,
            );
            return;
        }
    }
    match result {
        ProviderModelsRefreshResult::Discovery(Ok(catalog)) => {
            let models_json = match serde_json::to_string(&catalog.models) {
                Ok(models_json) => models_json,
                Err(error) => {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        &format!("could not encode provider model catalog: {error}"),
                        false,
                        None,
                    );
                    return;
                }
            };
            let fetched_at_ms = unix_ms_after(Duration::ZERO);
            let revision = match store
                .lifecycle_put_provider_models_and_advance_management_revision(
                    cache_key.clone().into(),
                    models_json,
                    catalog.etag,
                    fetched_at_ms,
                )
                .await
            {
                Ok(revision) => revision,
                Err(error) => {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        &error.message,
                        error.retryable,
                        None,
                    );
                    return;
                }
            };
            // Commit fresh positive evidence before retiring its durable negative
            // marker. A failed cache write or interrupted clear remains fenced.
            if let Some(scope) = evidence_scope.as_deref()
                && let Err(error) = providers.lifecycle_clear_catalog_evidence(scope)
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
            providers.lifecycle_replace_owned_discovered_models(
                provider.clone(),
                catalog.models,
                fetched_at_ms,
                Some(cache_key.clone()),
            );
            let summaries = catalog_summaries(accounts, providers);
            let Some(summary) = catalog_summary_for_account(
                profile_id,
                &provider,
                account_alias,
                accounts,
                providers,
            ) else {
                respond_provider_models_unavailable(
                    completed,
                    &provider,
                    "provider is not registered",
                );
                return;
            };
            if let Some(management) = management {
                #[cfg(test)]
                if !catalog_facts::pause_catalog_publication(management).await {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        "synthetic catalog publication failure",
                        false,
                        None,
                    );
                    return;
                }
                management.publish(
                    revision,
                    accounts.list().to_vec(),
                    summaries,
                    providers.catalog_owners(),
                    providers.catalog_profiles(),
                );
            }
            if let Some(scope) = evidence_scope.as_deref()
                && let Err(error) = catalog_facts::complete_update(
                    store,
                    providers,
                    scope,
                    management,
                    providers.catalog_model_source().inventory(&provider),
                )
                .await
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
            completed.complete(ResponseBody::ProviderModelsRefresh {
                provider: summary,
                revision,
            });
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::NotModified)) => {
            let Some(cached) = cached else {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    "provider returned not-modified without a cached catalog",
                    true,
                    None,
                );
                return;
            };
            let fetched_at_ms = unix_ms_after(Duration::ZERO);
            if let Err(error) = store
                .lifecycle_put_provider_models(
                    cache_key.clone().into(),
                    cached.models_json.clone(),
                    cached.etag,
                    fetched_at_ms,
                )
                .await
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
            let models = match serde_json::from_str(&cached.models_json) {
                Ok(models) => models,
                Err(error) => {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        &format!("cached model catalog is invalid: {error}"),
                        false,
                        None,
                    );
                    return;
                }
            };
            if let Some(scope) = evidence_scope.as_deref()
                && let Err(error) = providers.lifecycle_clear_catalog_evidence(scope)
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
            providers.lifecycle_replace_owned_discovered_models(
                provider.clone(),
                models,
                fetched_at_ms,
                Some(cache_key.clone()),
            );
            let revision = match store.management_revision().await {
                Ok(revision) => revision,
                Err(error) => {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        &error.message,
                        error.retryable,
                        None,
                    );
                    return;
                }
            };
            let summaries = catalog_summaries(accounts, providers);
            let Some(summary) = catalog_summary_for_account(
                profile_id,
                &provider,
                account_alias,
                accounts,
                providers,
            ) else {
                respond_provider_models_unavailable(
                    completed,
                    &provider,
                    "provider is not registered",
                );
                return;
            };
            if let Some(management) = management {
                #[cfg(test)]
                if !catalog_facts::pause_catalog_publication(management).await {
                    respond_model_refresh_error(
                        completed,
                        ERROR_CODE_PROVIDER_ERROR,
                        "synthetic catalog publication failure",
                        false,
                        None,
                    );
                    return;
                }
                management.publish(
                    revision,
                    accounts.list().to_vec(),
                    summaries,
                    providers.catalog_owners(),
                    providers.catalog_profiles(),
                );
            }
            if let Some(scope) = evidence_scope.as_deref()
                && let Err(error) = catalog_facts::complete_update(
                    store,
                    providers,
                    scope,
                    management,
                    providers.catalog_model_source().inventory(&provider),
                )
                .await
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                    None,
                );
                return;
            }
            completed.complete(ResponseBody::ProviderModelsRefresh {
                provider: summary,
                revision,
            });
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::Unsupported { reason })) => {
            if let Some(summary) = catalog_summary_for_account(
                profile_id,
                &provider,
                account_alias,
                accounts,
                providers,
            ) && matches!(summary.availability, ProviderAvailabilityWire::Available)
                && let Ok(revision) = store.management_revision().await
            {
                completed.complete(ResponseBody::ProviderModelsRefresh {
                    provider: summary,
                    revision,
                });
            } else {
                respond_provider_models_unavailable(completed, &provider, &reason);
            }
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::Unavailable { reason })) => {
            let message = catalog_discovery_failure_message(
                account_alias,
                &CatalogError::Unavailable {
                    reason: reason.clone(),
                },
            );
            // A subscription may authorize inference while refusing model
            // enumeration. The fallback remains selectable and the failed
            // fetch is retained in inventory as informational provenance.
            if haider_provider::model_list_forbidden(&reason)
                && haider_provider::has_subscription_static_catalog(&provider)
                && let Some(summary) = catalog_summary_for_account(
                    profile_id,
                    &provider,
                    account_alias,
                    accounts,
                    providers,
                )
                && let Ok(revision) = store.management_revision().await
            {
                completed.complete(ResponseBody::ProviderModelsRefresh {
                    provider: summary,
                    revision,
                });
                return;
            }
            if let Some(data) =
                custom_probe_error_data(providers, &provider, ProviderProbeFailureWire::Unavailable)
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &message,
                    false,
                    Some(data),
                );
            } else {
                respond_provider_models_unavailable(completed, &provider, &message);
            }
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::Transport { reason })) => {
            respond_model_refresh_error(
                completed,
                ERROR_CODE_PROVIDER_ERROR,
                &reason,
                true,
                custom_probe_error_data(
                    providers,
                    &provider,
                    ProviderProbeFailureWire::Unreachable,
                ),
            );
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::Unauthorized)) => {
            let message = catalog_auth_failure_message(account_alias);
            respond_model_refresh_error(
                completed,
                ERROR_CODE_UNAUTHORIZED,
                &message,
                false,
                custom_probe_error_data(
                    providers,
                    &provider,
                    ProviderProbeFailureWire::Unauthorized,
                ),
            );
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::InvalidBody { reason })) => {
            if let Some(data) = custom_probe_error_data(
                providers,
                &provider,
                ProviderProbeFailureWire::NonOpenAiCompatibleBody,
            ) {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    &reason,
                    false,
                    Some(data),
                );
            } else {
                respond_provider_models_unavailable(completed, &provider, &reason);
            }
        }
        ProviderModelsRefreshResult::Discovery(Err(CatalogError::Empty)) => {
            let reason = "provider returned an empty model list";
            if let Some(data) =
                custom_probe_error_data(providers, &provider, ProviderProbeFailureWire::EmptyList)
            {
                respond_model_refresh_error(
                    completed,
                    ERROR_CODE_PROVIDER_ERROR,
                    reason,
                    false,
                    Some(data),
                );
            } else {
                respond_provider_models_unavailable(completed, &provider, reason);
            }
        }
        ProviderModelsRefreshResult::Credential(error) => {
            let message = catalog_credential_failure_message(account_alias, &error.message);
            respond_model_refresh_error(
                completed,
                ERROR_CODE_PROVIDER_ERROR,
                &message,
                error.retryable,
                None,
            );
        }
    }
}

async fn delete_rejected_catalog(
    store: &SqliteStoreHandle,
    key: ProviderModelCacheKey,
) -> Result<(), HaiderError> {
    #[cfg(test)]
    if catalog_facts::fail_catalog_deletion(&key) {
        return Err(HaiderError::new(
            ErrorCode::Internal,
            "synthetic catalog deletion failure",
            false,
        ));
    }
    store.lifecycle_delete_provider_models(key.into()).await
}

/// Publish failed discovery independently of credential status. Successful
/// fetches already published their durable revision; avoid another write.
async fn publish_inventory_states(
    store: &SqliteStoreHandle,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> bool {
    let Some(management) = management else {
        return true;
    };
    let summaries = catalog_summaries(accounts, providers);
    let profiles = providers.catalog_profiles();
    let evidence = management.project_catalog_evidence(accounts.list(), &profiles);
    if management.inspect(|view| {
        view.providers == summaries
            && view.catalog_owners == providers.catalog_owners()
            && view.catalog_profiles == profiles
            && view.catalog_evidence == evidence
    }) == Some(true)
    {
        return true;
    }
    if let Ok(revision) = store.lifecycle_advance_management_revision().await {
        #[cfg(test)]
        if !catalog_facts::pause_catalog_publication(management).await {
            return false;
        }
        management.publish(
            revision,
            accounts.list().to_vec(),
            summaries,
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
        return true;
    }
    false
}

fn custom_probe_error_data(
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    provider: &str,
    failure: ProviderProbeFailureWire,
) -> Option<ErrorData> {
    providers
        .get(provider)
        .is_some_and(|profile| matches!(profile.provenance, ProviderProvenance::Custom))
        .then(|| ErrorData::ProviderProbeFailed {
            provider: provider.to_owned(),
            failure,
        })
}

fn catalog_source(
    provider: &str,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<(CatalogSource, ProviderAuthRequirementWire)> {
    providers
        .get(provider)
        .and_then(crate::provider_registry::catalog_source_for_profile)
}

/// The single daemon-side rule mapping a provider's catalog authentication
/// to its durable cache key. Authenticated inventories are durable only for
/// the account that fetched them (legacy provider-only rows are ignored on
/// upgrade); credential-free catalogs keep the bare provider key. `None`
/// means the catalog has no durable key (no active account, or an
/// unsupported authentication requirement).
fn catalog_cache_key(
    provider: &str,
    auth: ProviderAuthRequirementWire,
    active: Option<&CredentialDescriptor>,
) -> Option<ProviderModelCacheKey> {
    match auth {
        ProviderAuthRequirementWire::OAuth | ProviderAuthRequirementWire::ApiKey => {
            active.map(|account| ProviderModelCacheKey::for_account(provider, account))
        }
        ProviderAuthRequirementWire::None => Some(ProviderModelCacheKey::public(provider)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogProducer {
    profile: String,
    provider: String,
    source: CatalogSource,
    origin: Option<String>,
    auth: ProviderAuthRequirementWire,
    alias: Option<CredentialAlias>,
    incarnation: Option<u64>,
    cache_key: ProviderModelCacheKey,
}

fn catalog_evidence_scope(producer: &CatalogProducer) -> String {
    let identity = serde_json::json!({
        "v": 1,
        "profile": &producer.profile,
        "provider": &producer.provider,
        "source": format!("{:?}", producer.source),
        "origin": &producer.origin,
        "auth": producer.auth,
        "alias": &producer.alias,
        "incarnation": producer.incarnation,
        "cache_key": String::from(producer.cache_key.clone()),
    });
    blake3::hash(identity.to_string().as_bytes())
        .to_hex()
        .to_string()
}

fn catalog_producer(
    profile: &str,
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<CatalogProducer> {
    let (_, auth) = catalog_source(provider, providers)?;
    let descriptor = match auth {
        ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth => {
            Some(accounts.active_for_provider(provider)?)
        }
        ProviderAuthRequirementWire::None => None,
        _ => return None,
    };
    catalog_producer_for_account(profile, provider, descriptor, providers)
}

/// A discovery attempt names its account explicitly. Publication remains
/// gated by `refresh_completion_is_current`, including for inactive accounts.
fn catalog_producer_for_account(
    profile: &str,
    provider: &str,
    descriptor: Option<&CredentialDescriptor>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<CatalogProducer> {
    catalog_producer_for_profile(profile, providers.get(provider)?, descriptor)
}

fn catalog_producer_for_profile(
    profile: &str,
    provider_profile: &ProviderProfileV1,
    descriptor: Option<&CredentialDescriptor>,
) -> Option<CatalogProducer> {
    let provider = provider_profile.provider_id.as_str();
    let (source, auth) = crate::provider_registry::catalog_source_for_profile(provider_profile)?;
    let descriptor = match auth {
        ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth => {
            Some(descriptor.filter(|row| row.provider == provider)?)
        }
        ProviderAuthRequirementWire::None => None,
        _ => return None,
    };
    let cache_key = catalog_cache_key(provider, auth, descriptor)?;
    Some(CatalogProducer {
        profile: profile.to_owned(),
        provider: provider.to_owned(),
        source,
        origin: provider_profile.base_url.clone(),
        auth,
        alias: descriptor.map(|row| row.alias.clone()),
        incarnation: descriptor.map(|row| row.incarnation),
        cache_key,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ConfigureCatalogProducer {
    profile: String,
    provider: String,
    origin: Option<String>,
    auth: ProviderAuthRequirementWire,
    alias: Option<CredentialAlias>,
    incarnation: Option<u64>,
    cache_key: String,
}

fn configure_catalog_producer(
    profile: &str,
    provider: &str,
    origin: Option<&str>,
    auth: ProviderAuthRequirementWire,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) -> Option<ConfigureCatalogProducer> {
    let descriptor = match auth {
        ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth => {
            Some(accounts.active_for_provider(provider)?)
        }
        ProviderAuthRequirementWire::None => None,
        _ => return None,
    };
    let key = catalog_cache_key(provider, auth, descriptor)?;
    Some(ConfigureCatalogProducer {
        profile: profile.to_owned(),
        provider: provider.to_owned(),
        origin: origin.map(str::to_owned),
        auth,
        alias: descriptor.map(|row| row.alias.clone()),
        incarnation: descriptor.map(|row| row.incarnation),
        cache_key: key.into(),
    })
}

/// Late-refresh fence: a completed catalog flight may publish only when the
/// producer it was started under is still the serving account and endpoint.
/// A switch, re-login, repoint or same-source replacement rejects the flight.
fn refresh_completion_is_current(
    started_under: &CatalogProducer,
    profile: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> bool {
    let descriptor = started_under
        .alias
        .as_ref()
        .and_then(|alias| accounts.get(alias));
    catalog_producer_for_account(profile, &started_under.provider, descriptor, providers).as_ref()
        == Some(started_under)
}

/// Whether `provider`'s catalog rows are keyed by account (never by the
/// bare provider id). Offline catalogs and Public catalogs are not.
fn catalog_is_account_scoped(
    provider: &str,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> bool {
    matches!(
        catalog_source(provider, providers),
        Some((
            _,
            ProviderAuthRequirementWire::OAuth | ProviderAuthRequirementWire::ApiKey
        ))
    )
}

fn active_catalog_cache_key(
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<ProviderModelCacheKey> {
    let (_, auth) = catalog_source(provider, providers)?;
    catalog_cache_key(provider, auth, accounts.active_for_provider(provider))
}

/// Global provider mutations use the active account, never an inactive pin's
/// most recently published remote inventory. Durable replay runs before this.
fn scope_registry_catalog_to_active_account(
    profile_id: &str,
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Result<(), HaiderError> {
    if !catalog_is_account_scoped(provider, providers) {
        return Ok(());
    }
    if active_catalog_cache_key(provider, accounts, providers)
        .is_none_or(|expected| providers.catalog_owners().get(provider) != Some(&expected))
    {
        providers.lifecycle_clear_discovered_models(provider);
    }
    // Retire foreign rows without losing the active account's own rejection
    // or unsupported-listing proof when a global mutation reads its summary.
    if let Some(producer) = catalog_producer(profile_id, provider, accounts, providers) {
        providers
            .lifecycle_restore_catalog_evidence(provider, &catalog_evidence_scope(&producer))?;
    }
    Ok(())
}

/// Single-provider variant for imports whose catalog is offline/seeded.
/// Compare active identities: changing an inactive alias cannot invalidate
/// the active account's live inventory.
fn clear_catalog_if_active_identity_changed(
    provider: &str,
    previous: Option<ProviderModelCacheKey>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) {
    if active_catalog_cache_key(provider, accounts, providers) != previous {
        providers.lifecycle_clear_discovered_models(provider);
        reconcile_catalog_selection_scope(provider, accounts, providers);
    }
}

fn catalog_selection_scope(
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<String> {
    let profile = providers.get(provider)?;
    let (_, auth) = crate::provider_registry::catalog_source_for_profile(profile)?;
    let descriptor = accounts.active_for_provider(provider).filter(|_| {
        matches!(
            auth,
            ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth
        )
    });
    // Provider defaults borrow catalog facts. Shared discovery must not retire
    // those defaults merely because the serving account changed.
    catalog_selection_material(
        provider,
        auth,
        auth,
        profile.api_family,
        profile.base_url.as_deref(),
        descriptor,
    )
}

fn catalog_selection_material(
    provider: &str,
    catalog_auth: ProviderAuthRequirementWire,
    serving_auth: ProviderAuthRequirementWire,
    api_family: ProviderApiFamilyWire,
    origin: Option<&str>,
    descriptor: Option<&CredentialDescriptor>,
) -> Option<String> {
    let cache_key = catalog_cache_key(provider, catalog_auth, descriptor)?;
    let target = if catalog_auth == ProviderAuthRequirementWire::None
        && (matches!(
            serving_auth,
            ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth
        ) || descriptor.is_some_and(|row| row.incarnation != 0))
    {
        Some(String::from(ProviderModelCacheKey::for_account(
            provider,
            descriptor?,
        )))
    } else {
        None
    };
    Some(
        serde_json::json!({
            "v": 2, "provider": provider, "catalog_auth": catalog_auth,
            "serving_auth": serving_auth, "api_family": api_family,
            "origin": origin, "catalog_cache_key": String::from(cache_key), "target": target,
        })
        .to_string(),
    )
}

fn catalog_selection_key_for_descriptor(
    profile: &ProviderProfileV1,
    descriptor: Option<&CredentialDescriptor>,
) -> Option<String> {
    let auth = crate::provider_registry::catalog_source_for_profile(profile)
        .map_or(profile.auth_requirement, |(_, auth)| auth);
    catalog_selection_material(
        &profile.provider_id,
        auth,
        profile.auth_requirement,
        profile.api_family,
        profile.base_url.as_deref(),
        descriptor,
    )
}

pub(crate) fn catalog_scope_for_descriptor(
    profile: &ProviderProfileV1,
    descriptor: Option<&CredentialDescriptor>,
) -> Option<haider_rpc::ProviderCatalogScopeWire> {
    let key = catalog_selection_key_for_descriptor(profile, descriptor)?;
    let auth = crate::provider_registry::catalog_source_for_profile(profile)
        .map_or(profile.auth_requirement, |(_, auth)| auth);
    let account = (matches!(
        auth,
        ProviderAuthRequirementWire::OAuth | ProviderAuthRequirementWire::ApiKey
    ) || matches!(
        profile.auth_requirement,
        ProviderAuthRequirementWire::OAuth | ProviderAuthRequirementWire::ApiKey
    ) || descriptor.is_some_and(|row| row.incarnation != 0))
    .then_some(descriptor)
    .flatten();
    let source_auth = crate::provider_registry::catalog_source_for_profile(profile)
        .map_or(ProviderAuthRequirementWire::None, |(_, auth)| auth);
    let source_descriptor = matches!(
        source_auth,
        ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth
    )
    .then_some(descriptor)
    .flatten();
    let source = catalog_selection_material(
        &profile.provider_id,
        source_auth,
        source_auth,
        profile.api_family,
        profile.base_url.as_deref(),
        source_descriptor,
    )?;
    Some(haider_rpc::ProviderCatalogScopeWire {
        key: blake3::hash(key.as_bytes()).to_hex().to_string(),
        source_key: Some(blake3::hash(source.as_bytes()).to_hex().to_string()),
        // Fact ownership stays independent of the serving account.
        account_alias: source_descriptor.map(|row| row.alias.as_str().to_owned()),
        account_incarnation: source_descriptor.map(|row| row.incarnation),
        target_incarnation: account.map(|row| row.incarnation),
    })
}

/// Project the producing account, even when a fallback or inactive pin fetched
/// the rows. An active account cannot relabel another owner's remote facts.
fn catalog_summary(
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<ProviderSummaryWire> {
    let summary = providers.summary(provider, &provider_credential_ready_for_summary(accounts))?;
    Some(with_catalog_scope(summary, accounts, providers))
}

/// A refresh reply describes its producing account even when a different
/// account's positive inventory remains in the shared live slot.
fn catalog_summary_for_account(
    profile_id: &str,
    provider: &str,
    account_alias: Option<&CredentialAlias>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Option<ProviderSummaryWire> {
    let catalog_profiles = providers.catalog_profiles();
    let descriptors = accounts.list().to_vec();
    let catalog_evidence = CatalogEvidenceContext {
        profile: profile_id.to_owned(),
        cache: providers.catalog_evidence_cache(),
        lifecycle: None,
    }
    .project(&descriptors, &catalog_profiles);
    let mut view = ManagementView {
        descriptors,
        providers: vec![catalog_summary(provider, accounts, providers)?],
        catalog_owners: providers.catalog_owners(),
        catalog_profiles,
        catalog_evidence,
        ..ManagementView::default()
    };
    view.scope_catalog_for_account(provider, account_alias.map(CredentialAlias::as_str));
    view.providers.into_iter().next()
}

fn with_catalog_scope(
    mut summary: ProviderSummaryWire,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> ProviderSummaryWire {
    let Some(profile) = providers.get(&summary.provider) else {
        return summary;
    };
    let descriptor = if catalog_is_account_scoped(&summary.provider, providers)
        && matches!(
            summary.inventory,
            haider_rpc::ModelInventoryWire::Fetched { .. }
                | haider_rpc::ModelInventoryWire::Stale { .. }
        ) {
        let owner = providers.catalog_owners().remove(&summary.provider);
        let descriptor = accounts.list().iter().find(|row| {
            owner.as_ref() == Some(&ProviderModelCacheKey::for_account(&summary.provider, row))
        });
        if descriptor.is_none() {
            summary.retire_fetched_catalog();
        } else if let Some(producing) = descriptor {
            let credential_ready = matches!(
                producing.status,
                CredentialStatus::Ok | CredentialStatus::Limited { .. }
            );
            if let Some(projection) = providers.summary(&summary.provider, &|_| credential_ready) {
                summary = projection;
            }
        }
        descriptor.or_else(|| accounts.active_for_provider(&summary.provider))
    } else {
        accounts.active_for_provider(&summary.provider)
    };
    summary.catalog_scope = catalog_scope_for_descriptor(profile, descriptor);
    summary
}

fn catalog_summaries(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Vec<ProviderSummaryWire> {
    providers
        .summaries(&provider_credential_ready_for_summary(accounts))
        .into_iter()
        .map(|summary| with_catalog_scope(summary, accounts, providers))
        .collect()
}

fn reconcile_catalog_selection_scope(
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) {
    let key = catalog_selection_scope(provider, accounts, providers);
    if let Err(error) = providers.lifecycle_reconcile_catalog_scope(provider, key) {
        tracing::warn!(
            ?error,
            "catalog selection persistence failed; scope is fenced in memory and on restart"
        );
    }
}

fn mint_provider_incarnations(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    provider: &str,
) -> Result<(), HaiderError> {
    // An endpoint/auth-mode edit applies to inactive aliases too. Their old
    // rows must stay unreadable when one is selected later.
    let aliases = accounts
        .list()
        .iter()
        .filter(|row| row.provider == provider)
        .map(|row| row.alias.clone())
        .collect::<Vec<_>>();
    for alias in aliases {
        accounts.lifecycle_mint_incarnation(&alias)?;
    }
    Ok(())
}

/// Remove durable catalogs whose account identity no longer exists, plus
/// legacy keys that no reader uses after account-v2. All aliases (including
/// inactive ones) remain in the keep set for a later switch back.
///
/// Best-effort garbage collection: every pruned row is already unreadable
/// (reads are keyed by the active descriptor), so a failed sweep is logged
/// and retried on the next mutation or startup instead of failing an
/// account change whose vault/descriptor commit already happened.
async fn prune_catalog_cache(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) {
    let keep = accounts
        .list()
        .iter()
        .filter(|descriptor| catalog_is_account_scoped(&descriptor.provider, providers))
        .map(|descriptor| {
            ProviderModelCacheKey::for_account(&descriptor.provider, descriptor).into()
        })
        .collect();
    // A bare provider key is unread exactly when the provider's CATALOG is
    // account-scoped: the same auth `catalog_cache_key` maps to
    // `for_account`. The profile's inference auth is not that fact: Haider
    // Code runs turns with an API key but reads a Public catalog under its
    // bare key, which must survive every sweep.
    let authenticated = providers
        .summaries(&|_| false)
        .into_iter()
        .map(|summary| summary.provider)
        .filter(|provider| catalog_is_account_scoped(provider, providers))
        .collect();
    if let Err(error) = store
        .lifecycle_prune_provider_model_caches(keep, authenticated)
        .await
    {
        tracing::warn!(
            ?error,
            "catalog cache pruning failed; retrying on the next mutation"
        );
    }
}

/// Source-reconciliation rule: compares every provider's active catalog key
/// before and after a bulk account change; each changed provider drops its
/// live rows and queues discovery for the new active account.
fn clear_catalogs_after_account_change(
    before: &[CredentialDescriptor],
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending: &mut AutomaticCatalogDiscoveryQueue,
) {
    let provider_ids = before
        .iter()
        .chain(accounts.list())
        .map(|descriptor| descriptor.provider.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for provider in provider_ids {
        let Some((_, auth)) = catalog_source(provider, providers) else {
            continue;
        };
        let previous_active = before
            .iter()
            .find(|descriptor| descriptor.provider == provider && descriptor.active);
        let previous = catalog_cache_key(provider, auth, previous_active);
        let current = catalog_cache_key(provider, auth, accounts.active_for_provider(provider));
        if previous != current {
            providers.lifecycle_clear_discovered_models(provider);
            reconcile_catalog_selection_scope(provider, accounts, providers);
            enqueue_catalog_discovery(provider, providers, pending);
        } else if previous_active
            .zip(accounts.active_for_provider(provider))
            .is_some_and(|(old, new)| {
                old.credential_digest != new.credential_digest || old.status != new.status
            })
            && accounts
                .active_for_provider(provider)
                .is_some_and(|row| matches!(row.status, CredentialStatus::Ok))
        {
            enqueue_catalog_discovery(provider, providers, pending);
        }
    }
}

async fn finish_catalog_account_mutation(
    store: &SqliteStoreHandle,
    before: &[CredentialDescriptor],
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending: &mut AutomaticCatalogDiscoveryQueue,
) {
    clear_catalogs_after_account_change(before, accounts, providers, pending);
    prune_catalog_cache(store, accounts, providers).await;
}

fn enqueue_catalog_discovery(
    provider: &str,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending: &mut AutomaticCatalogDiscoveryQueue,
) {
    if catalog_source(provider, providers).is_some() {
        pending.enqueue(provider.to_owned());
    }
}

/// A raced read must retry after the old completion has been retired, even
/// when reconciliation proved the same account and kept its incarnation.
fn retry_catalog_after_source_reconcile(
    provider: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    sources: &Arc<StdMutex<CredentialSourceRegistry>>,
    pending: &mut AutomaticCatalogDiscoveryQueue,
) {
    let readable = accounts
        .active_for_provider(provider)
        .is_some_and(|descriptor| {
            matches!(descriptor.status, CredentialStatus::Ok)
                && linked_source_for_catalog(sources, Some(descriptor))
                    .ok()
                    .flatten()
                    .is_some_and(|source| linked_catalog_credential(&source, descriptor).is_ok())
        });
    if readable {
        enqueue_catalog_discovery(provider, providers, pending);
    }
}

async fn discover_provider_models_bounded(
    discoverer: &dyn ProviderModelDiscoverer,
    source: CatalogSource,
    destination: CatalogDestination,
    access_token: Option<&str>,
    etag: Option<&str>,
) -> Result<DiscoveredCatalog, CatalogError> {
    tokio::time::timeout(
        PROVIDER_MODEL_DISCOVERY_TIMEOUT,
        discoverer.discover(source, destination, access_token, etag),
    )
    .await
    .unwrap_or_else(|_| {
        Err(CatalogError::Transport {
            reason: format!(
                "model catalog discovery timed out after {} seconds",
                PROVIDER_MODEL_DISCOVERY_TIMEOUT.as_secs()
            ),
        })
    })
}

fn respond_provider_models_unavailable(
    completed: &ProviderModelsRefreshCompletion,
    provider: &str,
    reason: &str,
) {
    respond_model_refresh_error(
        completed,
        ERROR_CODE_PROVIDER_ERROR,
        reason,
        false,
        Some(ErrorData::ProviderModelsUnavailable {
            provider: provider.to_owned(),
            reason: reason.to_owned(),
        }),
    );
}

fn respond_model_refresh_error(
    completed: &ProviderModelsRefreshCompletion,
    code: &str,
    message: &str,
    retryable: bool,
    data: Option<ErrorData>,
) {
    completed.complete(ResponseBody::Error {
        code: code.to_owned(),
        message: message.to_owned(),
        retryable,
        data,
    });
}

fn merged_limited_status(
    current: Option<&CredentialStatus>,
    until_ms: u64,
    window: Option<String>,
    reset_unknown: bool,
    now_ms: u64,
) -> CredentialStatus {
    let mut additional_windows = Vec::new();
    if let Some(CredentialStatus::Limited {
        until_ms: old_until,
        window: old_window,
        reset_unknown: old_unknown,
        additional_windows: old_additional,
    }) = current
    {
        let previous = std::iter::once(haider_protocol::credential::LimitedWindowV1 {
            until_ms: *old_until,
            window: old_window.clone(),
            reset_unknown: *old_unknown,
        })
        .chain(old_additional.iter().cloned());
        for previous in previous {
            if previous.until_ms > now_ms
                && previous.window != window
                && !additional_windows.iter().any(
                    |saved: &haider_protocol::credential::LimitedWindowV1| {
                        saved.window == previous.window
                    },
                )
            {
                additional_windows.push(previous);
            }
        }
    }
    CredentialStatus::Limited {
        until_ms,
        window,
        reset_unknown,
        additional_windows,
    }
}

struct AutomaticAlternate<'a> {
    descriptors: &'a [CredentialDescriptor],
    provider: &'a str,
    model: Option<&'a str>,
}

impl AutomaticAlternate<'_> {
    fn decide(&self, active: &CredentialAlias, trigger: RotationTrigger) -> RotationDecision {
        let now_ms = unix_ms_after(Duration::ZERO);
        if let Some(alternate) = self.descriptors.iter().find(|descriptor| {
            descriptor.provider == self.provider
                && descriptor.alias != *active
                && match &descriptor.status {
                    CredentialStatus::Ok => true,
                    CredentialStatus::Limited { .. } => haider_accounts::limited_status_for_model(
                        &descriptor.status,
                        self.model,
                        now_ms,
                    )
                    .is_none(),
                    CredentialStatus::Expired
                    | CredentialStatus::Revoked
                    | CredentialStatus::NeedsAttention { .. } => false,
                }
        }) {
            RotationDecision::RotateTo(alternate.alias.clone())
        } else if matches!(trigger, RotationTrigger::RateLimit { .. }) {
            RotationDecision::Wait
        } else {
            RotationDecision::Stop
        }
    }
}

impl RotationCallback for AutomaticAlternate<'_> {
    fn on_limited(&self, alias: &CredentialAlias, until_ms: u64) -> RotationDecision {
        self.decide(
            alias,
            RotationTrigger::RateLimit {
                until_ms,
                window: None,
                reset_unknown: false,
            },
        )
    }

    fn on_rotation(&self, alias: &CredentialAlias, trigger: RotationTrigger) -> RotationDecision {
        self.decide(alias, trigger)
    }
}

async fn resolved_quota_account(
    store: &SqliteStoreHandle,
    descriptor: &CredentialDescriptor,
) -> Option<haider_core::UsageMeterAccount> {
    let intake = store
        .account_meter_incarnation(&descriptor.alias)
        .await
        .ok()??;
    Some(haider_core::UsageMeterAccount {
        descriptor: descriptor.clone(),
        revision: intake.revision,
    })
}

fn unconfirmed_alternate_resume() -> HaiderError {
    HaiderError::new(
        ErrorCode::CredentialLimited,
        "No confirmed alternate is available for this usage wait",
        true,
    )
}

async fn confirmed_alternate_descriptors(
    store: &SqliteStoreHandle,
    descriptors: &[CredentialDescriptor],
    provider: &str,
) -> Vec<CredentialDescriptor> {
    let mut confirmed = Vec::new();
    for descriptor in descriptors.iter().filter(|row| row.provider == provider) {
        if resolved_quota_account(store, descriptor).await.is_some() {
            confirmed.push(descriptor.clone());
        }
    }
    confirmed
}

#[allow(clippy::too_many_arguments)]
async fn resolve_account(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    provider: &str,
    model: Option<&str>,
    failure: Option<(CredentialAlias, RotationTrigger)>,
) -> Result<ResolvedAccount, HaiderError> {
    resolve_account_with_health(
        store,
        accounts,
        vault,
        snapshot,
        management,
        providers,
        pending_catalog_discoveries,
        provider,
        model,
        failure,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_account_with_health(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    provider: &str,
    model: Option<&str>,
    failure: Option<(CredentialAlias, RotationTrigger)>,
    apply_failure: bool,
) -> Result<ResolvedAccount, HaiderError> {
    let (from, trigger, selected) = if let Some((from, trigger)) = failure {
        let current = accounts.get(&from).cloned().ok_or_else(|| {
            HaiderError::new(
                ErrorCode::CredentialMissing,
                format!("credential alias `{from}` does not exist"),
                false,
            )
        })?;
        if current.provider != provider {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "credential alias `{from}` belongs to provider `{}`, not `{provider}`",
                    current.provider
                ),
                false,
            ));
        }
        let status = match trigger {
            RotationTrigger::RateLimit {
                until_ms,
                ref window,
                reset_unknown,
            } => merged_limited_status(
                Some(&current.status),
                until_ms,
                window.clone(),
                reset_unknown,
                unix_ms_after(Duration::ZERO),
            ),
            RotationTrigger::AuthExpired | RotationTrigger::RefreshFailed => {
                CredentialStatus::Expired
            }
        };
        let status_changed = apply_failure && current.status != status;
        if status_changed {
            accounts.lifecycle_set_status(&from, status)?;
        }
        let confirmed = confirmed_alternate_descriptors(store, accounts.list(), provider).await;
        let policy = AutomaticAlternate {
            descriptors: &confirmed,
            provider,
            model,
        };
        let resolver = Resolver::new(accounts, vault, &policy);
        let selected = match resolver.resolve_alternate_descriptor_for_model(
            provider,
            &from,
            trigger.clone(),
            model,
        ) {
            Ok(selected) => selected,
            Err(error) => {
                if status_changed {
                    refresh_resolver_snapshot(snapshot, accounts);
                    publish_next_management_revision(store, snapshot, management, accounts).await?;
                }
                return Err(error);
            }
        };
        (from, trigger, selected)
    } else {
        let active = accounts
            .active_for_provider(provider)
            .cloned()
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::CredentialMissing,
                    format!("provider `{provider}` has no active credential"),
                    false,
                )
            })?;
        let trigger = match &active.status {
            CredentialStatus::Limited { .. } => haider_accounts::limited_status_for_model(
                &active.status,
                model,
                unix_ms_after(Duration::ZERO),
            )
            .map(
                |(until_ms, window, reset_unknown)| RotationTrigger::RateLimit {
                    until_ms,
                    window: window.map(str::to_owned),
                    reset_unknown,
                },
            ),
            CredentialStatus::Expired | CredentialStatus::NeedsAttention { .. } => {
                Some(RotationTrigger::AuthExpired)
            }
            CredentialStatus::Ok | CredentialStatus::Revoked => None,
        };
        let confirmed = if active.status == CredentialStatus::Ok {
            Vec::new()
        } else {
            confirmed_alternate_descriptors(store, accounts.list(), provider).await
        };
        let policy = AutomaticAlternate {
            descriptors: &confirmed,
            provider,
            model,
        };
        let resolver = Resolver::new(accounts, vault, &policy);
        let selected = resolver.resolve_descriptor_for_provider_model(provider, model)?;
        let Some(trigger) = trigger.filter(|_| selected.alias != active.alias) else {
            // Resolution can follow a saved replacement whose receipt failed.
            refresh_resolver_snapshot(snapshot, accounts);
            return Ok(ResolvedAccount {
                quota_account: resolved_quota_account(store, &selected).await,
                descriptor: selected,
                rotation: None,
            });
        };
        (active.alias, trigger, selected)
    };

    providers.lifecycle_clear_discovered_models(provider);
    accounts.lifecycle_select(&selected.alias)?;
    reconcile_catalog_selection_scope(provider, accounts, providers);
    enqueue_catalog_discovery(provider, providers, pending_catalog_discoveries);
    refresh_resolver_snapshot(snapshot, accounts);
    let revision = store.lifecycle_advance_management_revision().await?;
    if let Some(management) = management {
        let descriptors = if apply_failure {
            accounts.list().to_vec()
        } else {
            // Selecting an alternate commits the selection, not the pending
            // save of its predecessor. Keep that account's last committed
            // management record (or its absence on first admission).
            let mut committed = management
                .read()
                .map(|view| view.descriptors)
                .unwrap_or_default();
            committed.retain(|descriptor| descriptor.alias != selected.alias);
            for descriptor in &mut committed {
                if descriptor.provider == provider {
                    descriptor.active = false;
                }
            }
            let mut selected = selected.clone();
            selected.active = true;
            committed.push(selected);
            committed
        };
        management.publish(
            revision,
            descriptors,
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    Ok(ResolvedAccount {
        quota_account: resolved_quota_account(store, &selected).await,
        rotation: Some(RotationEvent {
            provider: provider.to_owned(),
            from,
            to: selected.alias.clone(),
            cause: trigger.cause(),
        }),
        descriptor: selected,
    })
}

#[allow(clippy::too_many_arguments)]
async fn apply_oauth_refresh(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    store: &SqliteStoreHandle,
    descriptor: &CredentialDescriptor,
    expected: &OAuthRefreshFence,
    encoded_bundle: Zeroizing<Vec<u8>>,
    refresh_fences: &RefreshFenceRegistry,
    force_stop: &watch::Receiver<bool>,
) -> Result<(), RefreshApplyError> {
    if refresh_fences.current(&descriptor.alias) != expected.fence_epoch {
        return Err(RefreshApplyError::Stale);
    }
    if !accounts
        .get(&descriptor.alias)
        .is_some_and(|current| same_credential_identity(current, descriptor))
    {
        return Err(RefreshApplyError::Stale);
    }
    let alias = descriptor.alias.clone();
    let vault_for_read = Arc::clone(&vault);
    let alias_for_read = alias.clone();
    let current =
        match tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read)).await {
            Ok(Ok(current)) => current,
            Ok(Err(_)) | Err(_) => {
                fail_closed_after_refresh_persist(
                    store,
                    accounts,
                    Arc::clone(&vault),
                    snapshot,
                    management,
                    &alias,
                )
                .await;
                return Err(RefreshApplyError::Persist);
            }
        };
    let current = haider_accounts::OAuthTokenBundleV1::decode(current.expose_secret())
        .map_err(|_| RefreshApplyError::Stale)?;
    if current.generation != expected.generation
        || current.issuer != expected.issuer
        || current.audience != expected.audience
        || current.resource != expected.resource
        || current.identity.subject_hash != expected.subject_hash
    {
        return Err(RefreshApplyError::Stale);
    }
    accounts
        .prepare_identity_refresh(descriptor)
        .map_err(|_| RefreshApplyError::Persist)?;
    let vault_for_put = Arc::clone(&vault);
    let alias_for_put = alias.clone();
    let persisted = tokio::task::spawn_blocking(move || {
        vault_for_put.lifecycle_put(&alias_for_put, &encoded_bundle)
    })
    .await;
    if !matches!(persisted, Ok(Ok(()))) {
        fail_closed_after_refresh_persist(store, accounts, vault, snapshot, management, &alias)
            .await;
        return Err(RefreshApplyError::Persist);
    }
    if *force_stop.borrow() {
        // The blocking write began under a daemon that has crossed its drain
        // boundary. It may have published bytes into the physical vault, but
        // it may not restore the descriptor or survive into a successor:
        // join the fail-closed tombstone before the actor owner can finish.
        fail_closed_after_refresh_persist(store, accounts, vault, snapshot, management, &alias)
            .await;
        return Err(RefreshApplyError::Persist);
    }
    if accounts.get(&alias).is_some_and(|current| {
        matches!(
            &current.status,
            CredentialStatus::Expired | CredentialStatus::NeedsAttention { .. }
        )
    }) && !matches!(
        &descriptor.status,
        CredentialStatus::Expired | CredentialStatus::NeedsAttention { .. }
    ) {
        if accounts
            .lifecycle_set_status(&alias, descriptor.status.clone())
            .is_err()
        {
            fail_closed_after_refresh_persist(store, accounts, vault, snapshot, management, &alias)
                .await;
            return Err(RefreshApplyError::Persist);
        }
        refresh_resolver_snapshot(snapshot, accounts);
        if publish_next_management_revision(store, snapshot, management, accounts)
            .await
            .is_err()
        {
            return Err(RefreshApplyError::Persist);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn begin_oauth_refresh(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    store: &SqliteStoreHandle,
    descriptor: &CredentialDescriptor,
    expected: &OAuthRefreshFence,
    refresh_fences: &RefreshFenceRegistry,
) -> Result<bool, HaiderError> {
    if refresh_fences.current(&descriptor.alias) != expected.fence_epoch {
        return Ok(false);
    }
    if !accounts
        .get(&descriptor.alias)
        .is_some_and(|current| same_credential_identity(current, descriptor))
    {
        return Ok(false);
    }
    let vault_for_read = Arc::clone(&vault);
    let alias_for_read = descriptor.alias.clone();
    let current =
        match tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read)).await {
            Ok(Ok(current)) => current,
            Ok(Err(_)) | Err(_) => return Ok(false),
        };
    let Ok(current) = haider_accounts::OAuthTokenBundleV1::decode(current.expose_secret()) else {
        return Ok(false);
    };
    if current.generation != expected.generation
        || current.provider_id != descriptor.provider
        || current.issuer != expected.issuer
        || current.audience != expected.audience
        || current.resource != expected.resource
        || current.identity.subject_hash != expected.subject_hash
        || current.identity.display_identity != descriptor.identity
    {
        return Ok(false);
    }
    // Durable uncertainty marker before the request can rotate server state.
    // On ordinary storage this retains the original bundle (for audit and
    // issuer-mismatch evidence) while Expired prevents any restart from
    // resolving/retrying it. If descriptor persistence itself fails, the
    // vault tombstone is the fail-closed fallback.
    accounts.prepare_identity_update(descriptor)?;
    persist_refresh_expired_or_tombstone(
        store,
        accounts,
        vault,
        snapshot,
        management,
        &descriptor.alias,
    )
    .await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn expire_oauth_refresh(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    store: &SqliteStoreHandle,
    descriptor: &CredentialDescriptor,
    expected: &OAuthRefreshFence,
    refresh_fences: &RefreshFenceRegistry,
) -> Result<bool, HaiderError> {
    if refresh_fences.current(&descriptor.alias) != expected.fence_epoch {
        return Ok(false);
    }
    if !accounts
        .get(&descriptor.alias)
        .is_some_and(|current| same_credential_identity(current, descriptor))
    {
        return Ok(false);
    }
    let vault_for_read = Arc::clone(&vault);
    let alias_for_read = descriptor.alias.clone();
    let current =
        match tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read)).await {
            Ok(Ok(current)) => current,
            Ok(Err(_)) | Err(_) => return Ok(false),
        };
    let Ok(current) = haider_accounts::OAuthTokenBundleV1::decode(current.expose_secret()) else {
        return Ok(false);
    };
    if current.generation != expected.generation
        || current.provider_id != descriptor.provider
        || current.issuer != expected.issuer
        || current.audience != expected.audience
        || current.resource != expected.resource
        || current.identity.subject_hash != expected.subject_hash
        || current.identity.display_identity != descriptor.identity
    {
        return Ok(false);
    }
    persist_refresh_expired_or_tombstone(
        store,
        accounts,
        vault,
        snapshot,
        management,
        &descriptor.alias,
    )
    .await?;
    Ok(true)
}

fn same_credential_identity(
    current: &CredentialDescriptor,
    expected: &CredentialDescriptor,
) -> bool {
    current.alias == expected.alias
        && current.provider == expected.provider
        && current.base_url == expected.base_url
        && current.auth_method == expected.auth_method
        && current.identity == expected.identity
}

async fn fail_closed_after_refresh_persist(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    alias: &CredentialAlias,
) {
    // Once the server has rotated the refresh token, a failed local write
    // makes the old vault value unsafe to retry. Persist both fail-closed
    // barriers independently: Expired keeps normal account resolution out,
    // while deletion makes even a stale descriptor unable to recover the
    // server-invalidated token after restart.
    let status_persisted = accounts
        .lifecycle_set_status(alias, CredentialStatus::Expired)
        .is_ok();
    if status_persisted {
        refresh_resolver_snapshot(snapshot, accounts);
        let _ = publish_next_management_revision(store, snapshot, management, accounts).await;
    } else {
        mark_snapshot_expired(snapshot, alias);
    }
    let vault_for_delete = vault;
    let alias_for_delete = alias.clone();
    let tombstoned =
        tokio::task::spawn_blocking(move || vault_for_delete.lifecycle_delete(&alias_for_delete))
            .await;
    if matches!(tombstoned, Ok(Ok(()))) && !status_persisted {
        let _ = publish_marked_management_revision(store, snapshot, management).await;
    } else if !status_persisted {
        // Both durable barriers failed. The actor's public snapshot remains
        // closed for this process; the command still reports Persist to its
        // caller, and a production test pins the recoverable single-failure
        // boundary (descriptor failure + durable vault tombstone).
        mark_snapshot_expired(snapshot, alias);
    }
}

async fn persist_refresh_expired_or_tombstone(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    match accounts.lifecycle_set_status(alias, CredentialStatus::Expired) {
        Ok(()) => {
            refresh_resolver_snapshot(snapshot, accounts);
            publish_next_management_revision(store, snapshot, management, accounts).await?;
            Ok(())
        }
        Err(status_error) => {
            // A rotating server may already have invalidated the stored
            // refresh token. If the descriptor snapshot cannot durably record
            // Expired, deleting the vault value is the durable fail-closed
            // tombstone: restart can no longer resolve and retry the dead
            // token.
            let vault_for_delete = vault;
            let alias_for_delete = alias.clone();
            match tokio::task::spawn_blocking(move || {
                vault_for_delete.lifecycle_delete(&alias_for_delete)
            })
            .await
            {
                Ok(Ok(())) => {
                    mark_snapshot_expired(snapshot, alias);
                    publish_marked_management_revision(store, snapshot, management).await?;
                    Ok(())
                }
                Ok(Err(delete_error)) => Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    format!(
                        "OAuth refresh expiration and vault tombstone both failed: {}; {}",
                        status_error.message, delete_error.message
                    ),
                    false,
                )),
                Err(_) => Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "OAuth refresh expiration failed and vault tombstone worker was lost",
                    false,
                )),
            }
        }
    }
}

fn mark_snapshot_expired(snapshot: &AccountsSnapshot, alias: &CredentialAlias) {
    if let Ok(mut descriptors) = snapshot.lock()
        && let Some(descriptor) = descriptors
            .iter_mut()
            .find(|descriptor| descriptor.alias == *alias)
    {
        descriptor.status = CredentialStatus::Expired;
    }
}

fn respond(route: &LoginRoute, body: ResponseBody) {
    let _ = route.sink.try_send(WireFrame::Response {
        request_id: route.request_id.clone(),
        body,
    });
}

fn respond_error(route: &LoginRoute, code: &str, message: &str, retryable: bool) {
    respond(
        route,
        ResponseBody::Error {
            code: code.into(),
            message: message.into(),
            retryable,
            data: None,
        },
    );
}

fn refresh_resolver_snapshot(
    snapshot: &AccountsSnapshot,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) {
    if let Ok(mut view) = snapshot.lock() {
        *view = accounts.list().to_vec();
    }
}

/// Keep a replacement's previous publication until its receipt commits.
/// First admission has no predecessor to retain: its saved execution identity
/// stays visible, while pending intake metadata still prevents quota use.
struct AccountReceiptPublication<'a> {
    snapshot: &'a AccountsSnapshot,
    previous: Option<Vec<CredentialDescriptor>>,
}

impl<'a> AccountReceiptPublication<'a> {
    fn begin(
        snapshot: &'a AccountsSnapshot,
        accounts: &AccountStore<Box<dyn StoreLike>>,
        alias: &CredentialAlias,
    ) -> Self {
        let previous = snapshot.lock().ok().and_then(|mut view| {
            let previous = view
                .iter()
                .any(|descriptor| &descriptor.alias == alias)
                .then(|| view.clone());
            *view = accounts.list().to_vec();
            previous
        });
        Self { snapshot, previous }
    }

    fn commit(mut self) {
        self.previous = None;
    }
}

impl Drop for AccountReceiptPublication<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take()
            && let Ok(mut view) = self.snapshot.lock()
        {
            *view = previous;
        }
    }
}

fn try_refresh_resolver_snapshot(
    snapshot: &AccountsSnapshot,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) -> Result<(), HaiderError> {
    let mut view = snapshot.lock().map_err(|_| {
        HaiderError::new(
            ErrorCode::Internal,
            "account resolver snapshot is unavailable",
            true,
        )
    })?;
    *view = accounts.list().to_vec();
    Ok(())
}

/// The display-label mutation. Deliberately NOT receipted, unlike its
/// sibling account doors: a label carries no credential authority and is
/// idempotent BY VALUE — replaying the same request produces the same
/// descriptor — so a command receipt would add machinery without adding
/// safety. Everything that changes what a turn spends (set_active, login,
/// remove) stays receipted.
///
/// The write goes through `AccountStore::replace`, which holds the alias,
/// provider, auth method and base URL immutable, so a rename can only ever
/// change the cosmetic field. Publishing bumps the management revision,
/// which is what notifies `account.list_watch` subscribers.
async fn handle_set_label(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    job: SetLabelJob,
) {
    let alias = CredentialAlias::new(job.alias.trim());
    let Some(existing) = accounts
        .list()
        .iter()
        .find(|descriptor| descriptor.alias == alias)
        .cloned()
    else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::CredentialMissing,
                format!("no credential named `{alias}`"),
                false,
            ),
        );
        return;
    };
    // Bounded, control-stripped, and empty-means-clear: a label is display
    // text and must never smuggle escapes into a terminal surface.
    let label = job.label.and_then(|label| {
        let cleaned: String = label
            .chars()
            .filter(|c| !c.is_control())
            .take(ACCOUNT_LABEL_MAX_CHARS)
            .collect();
        let trimmed = cleaned.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });

    drop(existing);
    if let Err(error) = accounts.lifecycle_set_label(&alias, label) {
        respond_management_error(&job.route, &error);
        return;
    }
    let revision =
        match publish_next_management_revision(store, snapshot, management, accounts).await {
            Ok(revision) => revision,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        };
    let Some(descriptor) = accounts
        .list()
        .iter()
        .find(|descriptor| descriptor.alias == alias)
        .cloned()
    else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::StoreCorrupt,
                "credential disappeared while setting its label",
                false,
            ),
        );
        return;
    };
    respond(
        &job.route,
        ResponseBody::AccountSetLabel {
            descriptor,
            revision,
        },
    );
}

/// Rebuilds public identity from the credential already inside Haider's
/// vault. OAuth providers all pass through the provider-owned abstraction;
/// no token bytes enter the response, receipt, or diagnostic path.
struct RefreshIdentityCatalogContext<'a> {
    providers: &'a mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending: &'a mut AutomaticCatalogDiscoveryQueue,
    source_registry: &'a Arc<StdMutex<CredentialSourceRegistry>>,
}

#[allow(clippy::too_many_arguments)]
async fn handle_refresh_identity(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    refresh_fences: &RefreshFenceRegistry,
    anthropic_profile: &dyn LegacyAnthropicProfileSource,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    catalog: RefreshIdentityCatalogContext<'_>,
    job: RefreshIdentityJob,
) {
    let RefreshIdentityCatalogContext {
        providers,
        pending,
        source_registry,
    } = catalog;
    let alias = CredentialAlias::new(job.alias.trim());
    // The focused path reaches legacy rows beyond those present at startup.
    // Persist the profile-derived coordinate in the vault before rebuilding
    // the public descriptor, so a later refresh cannot restore the hash id.
    upgrade_legacy_anthropic_alias(
        accounts,
        vault,
        refresh_fences,
        anthropic_profile,
        &alias,
        IdentityUpgradeScope::Live,
    )
    .await;
    let Some(current) = accounts
        .list()
        .iter()
        .find(|descriptor| descriptor.alias == alias)
        .cloned()
    else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::CredentialMissing,
                format!("no credential named `{alias}`"),
                false,
            ),
        );
        return;
    };
    let stored = match vault.resolve(&alias) {
        Ok(stored) => stored,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let (mut credential_digest, stored_access_digest) = match current.auth_method {
        AuthMethod::ApiKey => (
            blake3::hash(stored.expose_secret()).to_hex().to_string(),
            None,
        ),
        AuthMethod::OAuth => {
            let bundle = match haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()) {
                Ok(bundle) => bundle,
                Err(error) => {
                    respond_management_error(&job.route, &error);
                    return;
                }
            };
            (
                oauth_credential_digest(&bundle),
                Some(blake3::hash(bundle.access_token()).to_hex().to_string()),
            )
        }
    };
    if let Some(source) = source_registry.lock().ok().and_then(|registry| {
        registry
            .records()
            .iter()
            .find(|source| {
                source.enabled && source.account_alias.as_deref() == Some(alias.as_str())
            })
            .cloned()
    }) {
        let material = match crate::device_discovery::read_linked_source(&source) {
            Ok(material) => material,
            Err(_) => {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::CredentialMissing,
                        "linked credential changed during identity refresh",
                        true,
                    ),
                );
                return;
            }
        };
        let same_access = material
            .encoded_bundle
            .as_ref()
            .and_then(|encoded| haider_accounts::OAuthTokenBundleV1::decode(encoded).ok())
            .is_some_and(|bundle| {
                stored_access_digest.as_deref()
                    == Some(blake3::hash(bundle.access_token()).to_hex().as_str())
            });
        if !same_access {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::CredentialMissing,
                    "linked credential changed during identity refresh",
                    true,
                ),
            );
            return;
        }
        if let Some(digest) = material.credential_digest {
            credential_digest = digest;
        }
    }
    let identity = match current.auth_method {
        AuthMethod::ApiKey => {
            let mut identity = api_key_identity(&current.provider, stored.expose_secret());
            if let Some(previous) = current.account_identity.as_ref() {
                identity.captured_at = previous.captured_at;
            }
            Some(identity)
        }
        AuthMethod::OAuth => {
            let bundle = match haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()) {
                Ok(bundle) => bundle,
                Err(error) => {
                    respond_management_error(&job.route, &error);
                    return;
                }
            };
            let Some(source) = haider_provider::oauth_identity_source(&current.provider) else {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::ProviderError,
                        format!(
                            "provider `{}` has no OAuth identity adapter",
                            current.provider
                        ),
                        false,
                    ),
                );
                return;
            };
            match source.identity_from_tokens(&haider_provider::OAuthTokens {
                access_token: bundle.access_token(),
                refresh_token: bundle.refresh_token(),
                id_token: bundle.id_token(),
                captured_at: unix_ms_after(Duration::ZERO),
            }) {
                Ok(Some(identity)) => Some(AccountIdentity {
                    subject_hash: Some(bundle.identity.subject_hash.clone()),
                    ..identity
                }),
                Ok(None) => bundle
                    .account_identity
                    .clone()
                    .or(current.account_identity.clone()),
                Err(_) => {
                    respond_management_error(
                        &job.route,
                        &HaiderError::new(
                            ErrorCode::ProviderError,
                            format!(
                                "stored OAuth identity for provider `{}` is malformed",
                                current.provider
                            ),
                            false,
                        ),
                    );
                    return;
                }
            }
        }
    };
    let before = accounts.list().to_vec();
    let descriptor =
        match accounts.lifecycle_reconcile_identity(&alias, identity, Some(credential_digest)) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        };
    finish_catalog_account_mutation(store, &before, accounts, providers, pending).await;
    let revision = match publish_next_management_revision_with_inventory(
        store, snapshot, management, accounts, providers,
    )
    .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(&job.route, &error);
        return;
    }
    respond(
        &job.route,
        ResponseBody::AccountRefresh {
            descriptor,
            revision,
        },
    );
}

fn publish_management_snapshot(
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    revision: u64,
) {
    let descriptors = accounts.list().to_vec();
    if let Ok(mut view) = snapshot.lock() {
        *view = descriptors.clone();
    }
    if let Some(management) = management {
        management.publish_accounts(revision, descriptors);
    }
}

fn publish_management_snapshot_with_inventory(
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    revision: u64,
) {
    let descriptors = accounts.list().to_vec();
    if let Ok(mut view) = snapshot.lock() {
        *view = descriptors.clone();
    }
    if let Some(management) = management {
        management.publish(
            revision,
            descriptors,
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
}

async fn publish_next_management_revision(
    store: &SqliteStoreHandle,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) -> Result<u64, HaiderError> {
    let revision = store.lifecycle_advance_management_revision().await?;
    publish_management_snapshot(snapshot, management, accounts, revision);
    Ok(revision)
}

/// Account change that may have cleared live catalog rows (source
/// enrollment, scan, reconciliation, import heal): the accounts view and the
/// provider summaries are published together, so no reader sees the new
/// account beside the previous account's rows.
async fn publish_next_management_revision_with_inventory(
    store: &SqliteStoreHandle,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Result<u64, HaiderError> {
    let revision = store.lifecycle_advance_management_revision().await;
    // Descriptor/configuration commits cannot be rolled back by a failed
    // publication write. Keep admission coherent even without a new revision.
    if let Some(current) = revision
        .as_ref()
        .ok()
        .copied()
        .or_else(|| management.and_then(|view| view.inspect(|view| view.revision)))
    {
        publish_management_snapshot_with_inventory(
            snapshot, management, accounts, providers, current,
        );
    }
    revision
}

async fn publish_marked_management_revision(
    store: &SqliteStoreHandle,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
) -> Result<u64, HaiderError> {
    let revision = store.lifecycle_advance_management_revision().await?;
    if let Some(management) = management
        && let Ok(descriptors) = snapshot.lock().map(|view| view.clone())
    {
        management.publish_accounts(revision, descriptors);
    }
    Ok(revision)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SetActiveIdentity {
    alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SetActiveRecovery {
    provider: String,
    prior_alias: Option<CredentialAlias>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct SetActiveReceipt {
    descriptor: CredentialDescriptor,
    prior_alias: Option<CredentialAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RemoveIdentity {
    alias: String,
    expected_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RemoveRecovery {
    provider: String,
    was_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RemoveReceipt {
    removed_alias: CredentialAlias,
    replacement_active_alias: Option<CredentialAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SetDefaultModelIdentity {
    provider: String,
    model: String,
    expected_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SetDefaultModelRecovery {
    catalog_selection_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProviderConfigureIdentity {
    input: ProviderConfigureInput,
    expected_revision: u64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ProviderConfigureRecovery {
    #[serde(flatten)]
    input: ProviderConfigureInput,
    /// The prior custom-provider auth mode, retained so crash reconciliation
    /// journals the same transition even if the profile file was already saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_auth_requirement: Option<ProviderAuthRequirementWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_origin: Option<String>,
    /// Catalog facts retain their captured producer; legacy private facts
    /// without an owner cannot be relabeled during recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovered_models: Option<Vec<DiscoveredModel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovered_etag: Option<String>,
    /// Catalog producer before the receipt claim. Older receipts without a
    /// producer cannot safely replay fetched rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_producer: Option<ConfigureCatalogProducer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    revision_unchanged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision_unchanged_response: Option<ProviderReceipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProviderRemoveIdentity {
    provider: String,
    expected_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProviderSetTrustIdentity {
    provider: String,
    trust: ProviderTrustWire,
    expected_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProviderSetTrustRecovery {
    previous: ProviderTrustWire,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ProviderReceipt {
    provider: ProviderSummaryWire,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    revision_unchanged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProviderRemoveReceipt {
    provider: String,
}

fn command_json<T: serde::Serialize>(value: &T) -> Result<(String, String), HaiderError> {
    let json = serde_json::to_string(value).map_err(|error| {
        HaiderError::new(
            ErrorCode::InvalidArgument,
            format!("cannot encode management command coordinates: {error}"),
            false,
        )
    })?;
    let digest = blake3::hash(json.as_bytes()).to_hex().to_string();
    Ok((json, digest))
}

fn respond_management_error(route: &LoginRoute, error: &HaiderError) {
    let (code, data) = match error.code {
        ErrorCode::RevisionConflict => {
            let expected_revision = error
                .details
                .as_ref()
                .and_then(|details| details.get("expected_revision"))
                .and_then(serde_json::Value::as_u64);
            let current_revision = error
                .details
                .as_ref()
                .and_then(|details| details.get("current_revision"))
                .and_then(serde_json::Value::as_u64);
            let data = expected_revision.zip(current_revision).map(
                |(expected_revision, current_revision)| ErrorData::RevisionConflict {
                    expected_revision,
                    current_revision,
                },
            );
            (ERROR_CODE_REVISION_CONFLICT, data)
        }
        ErrorCode::Busy => (ERROR_CODE_BUSY, None),
        ErrorCode::CredentialMissing => (ERROR_CODE_CREDENTIAL_MISSING, None),
        ErrorCode::InvalidArgument => (ERROR_CODE_INVALID_ARGUMENT, None),
        _ => (ERROR_CODE_PROVIDER_ERROR, None),
    };
    respond(
        route,
        ResponseBody::Error {
            code: code.to_owned(),
            message: error.message.clone(),
            retryable: error.retryable,
            data,
        },
    );
}

fn respond_provider_remove_refused(
    route: &LoginRoute,
    provider: &str,
    reason: ProviderRemoveRefusalReasonWire,
    blocking_aliases: Vec<String>,
) {
    let message = match reason {
        ProviderRemoveRefusalReasonWire::NotFound => {
            format!("provider `{provider}` is not registered")
        }
        ProviderRemoveRefusalReasonWire::ReleaseOwned => {
            format!("provider `{provider}` is release-owned and cannot be removed")
        }
        ProviderRemoveRefusalReasonWire::BlockingAccounts => format!(
            "provider `{provider}` is referenced by credential aliases: {}",
            blocking_aliases.join(", ")
        ),
        _ => format!("provider `{provider}` cannot be removed"),
    };
    respond(
        route,
        ResponseBody::Error {
            code: ERROR_CODE_PROVIDER_REMOVE_REFUSED.to_owned(),
            message,
            retryable: false,
            data: Some(ErrorData::ProviderRemoveRefused {
                provider: provider.to_owned(),
                reason,
                blocking_aliases,
            }),
        },
    );
}

fn provider_blocking_aliases(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    provider: &str,
) -> Vec<String> {
    let mut aliases = accounts
        .list()
        .iter()
        .filter(|descriptor| descriptor.provider == provider)
        .map(|descriptor| descriptor.alias.as_str().to_owned())
        .collect::<Vec<_>>();
    aliases.sort();
    aliases
}

async fn check_expected_revision(
    store: &SqliteStoreHandle,
    expected_revision: u64,
) -> Result<(), HaiderError> {
    let current_revision = store.management_revision().await?;
    if expected_revision == current_revision {
        return Ok(());
    }
    let mut error = HaiderError::new(
        ErrorCode::RevisionConflict,
        format!(
            "expected management revision {expected_revision}, current revision is {current_revision}"
        ),
        true,
    );
    error.details = Some(serde_json::json!({
        "expected_revision": expected_revision,
        "current_revision": current_revision,
    }));
    Err(error)
}

#[allow(clippy::too_many_arguments)]
async fn handle_set_active(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    job: SetActiveJob,
) {
    let alias = match normalize_account_alias(&job.alias) {
        Ok(alias) => CredentialAlias::new(alias),
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let identity = SetActiveIdentity {
        alias: alias.as_str().to_owned(),
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let preflight = store
        .management_receipt_preflight::<SetActiveReceipt>(
            job.command_id.clone(),
            ACCOUNT_SET_ACTIVE_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    let recovery = match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::AccountSetActive {
                    descriptor: response.descriptor,
                    prior_alias: response.prior_alias,
                    revision,
                },
            );
            return;
        }
        Ok(Some(ManagementClaim::ResumePending { recovery_json })) => {
            match recovery_json.and_then(|json| serde_json::from_str(&json).ok()) {
                Some(recovery) => recovery,
                None => {
                    respond_management_error(
                        &job.route,
                        &HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            "pending set-active receipt has no recovery coordinates",
                            false,
                        ),
                    );
                    return;
                }
            }
        }
        Ok(Some(ManagementClaim::Fresh)) => unreachable!("preflight never returns Fresh"),
        Ok(None) => {
            let Some(descriptor) = accounts.get(&alias) else {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::CredentialMissing,
                        format!("credential alias `{alias}` does not exist"),
                        false,
                    ),
                );
                return;
            };
            SetActiveRecovery {
                provider: descriptor.provider.clone(),
                prior_alias: accounts
                    .active_for_provider(&descriptor.provider)
                    .map(|active| active.alias.clone()),
            }
        }
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let recovery_json = match serde_json::to_string(&recovery) {
        Ok(json) => json,
        Err(error) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(ErrorCode::Internal, error.to_string(), false),
            );
            return;
        }
    };
    match store
        .lifecycle_management_claim_receipt::<SetActiveReceipt>(
            job.command_id.clone(),
            ACCOUNT_SET_ACTIVE_METHOD.to_owned(),
            request_digest,
            request_json,
            Some(recovery_json),
            None,
        )
        .await
    {
        Ok(ManagementClaim::Committed { response, revision }) => {
            respond(
                &job.route,
                ResponseBody::AccountSetActive {
                    descriptor: response.descriptor,
                    prior_alias: response.prior_alias,
                    revision,
                },
            );
            return;
        }
        Ok(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    if accounts
        .get(&alias)
        .is_none_or(|descriptor| descriptor.provider != recovery.provider)
    {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::CredentialMissing,
                format!("credential alias `{alias}` is no longer available"),
                false,
            ),
        );
        return;
    }
    let switching = accounts
        .active_for_provider(&recovery.provider)
        .is_none_or(|active| active.alias != alias);
    if switching {
        // Readers can observe the shared model source while selection saves
        // the account file. Remove the old account's rows first.
        providers.lifecycle_clear_discovered_models(&recovery.provider);
    }
    if let Err(error) = accounts.lifecycle_select(&alias) {
        respond_management_error(&job.route, &error);
        return;
    }
    if switching {
        reconcile_catalog_selection_scope(&recovery.provider, accounts, providers);
        enqueue_catalog_discovery(&recovery.provider, providers, pending_catalog_discoveries);
    }
    if let Err(error) = try_refresh_resolver_snapshot(snapshot, accounts) {
        respond_management_error(&job.route, &error);
        return;
    }
    let Some(descriptor) = accounts.get(&alias).cloned() else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::CredentialMissing,
                format!("credential alias `{alias}` disappeared after selection"),
                true,
            ),
        );
        return;
    };
    let receipt = SetActiveReceipt {
        descriptor: descriptor.clone(),
        prior_alias: recovery.prior_alias,
    };
    let revision = match store
        .lifecycle_finalize_management_receipt(
            job.command_id,
            ACCOUNT_SET_ACTIVE_METHOD.to_owned(),
            receipt.clone(),
        )
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    respond(
        &job.route,
        ResponseBody::AccountSetActive {
            descriptor,
            prior_alias: receipt.prior_alias,
            revision,
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_remove_account(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    reserved_aliases: &mut HashSet<String>,
    refresh_fences: &RefreshFenceRegistry,
    job: RemoveAccountJob,
) {
    let alias = match normalize_account_alias(&job.alias) {
        Ok(alias) => CredentialAlias::new(alias),
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let identity = RemoveIdentity {
        alias: alias.as_str().to_owned(),
        expected_revision: job.expected_revision,
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let preflight = store
        .management_receipt_preflight::<RemoveReceipt>(
            job.command_id.clone(),
            ACCOUNT_REMOVE_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    if matches!(&preflight, Ok(None))
        && let Some(expected_revision) = job.expected_revision
        && let Err(error) = check_expected_revision(store, expected_revision).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let recovery = match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::AccountRemove {
                    removed_alias: response.removed_alias,
                    replacement_active_alias: response.replacement_active_alias,
                    revision,
                },
            );
            return;
        }
        Ok(Some(ManagementClaim::ResumePending { recovery_json })) => {
            match recovery_json.and_then(|json| serde_json::from_str(&json).ok()) {
                Some(recovery) => recovery,
                None => {
                    respond_management_error(
                        &job.route,
                        &HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            "pending remove receipt has no recovery coordinates",
                            false,
                        ),
                    );
                    return;
                }
            }
        }
        Ok(Some(ManagementClaim::Fresh)) => unreachable!("preflight never returns Fresh"),
        Ok(None) => {
            let Some(descriptor) = accounts.get(&alias) else {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::CredentialMissing,
                        format!("credential alias `{alias}` does not exist"),
                        false,
                    ),
                );
                return;
            };
            RemoveRecovery {
                provider: descriptor.provider.clone(),
                was_active: descriptor.active,
            }
        }
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let recovery_json = match serde_json::to_string(&recovery) {
        Ok(recovery_json) => recovery_json,
        Err(error) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::Internal,
                    format!("could not encode remove recovery coordinates: {error}"),
                    false,
                ),
            );
            return;
        }
    };
    match store
        .lifecycle_account_remove_claim_receipt::<RemoveReceipt>(
            job.command_id.clone(),
            request_digest,
            request_json,
            recovery_json,
            job.expected_revision,
            alias.as_str().to_owned(),
            recovery.provider.clone(),
            recovery.was_active,
        )
        .await
    {
        Ok(ManagementClaim::Committed { response, revision }) => {
            respond(
                &job.route,
                ResponseBody::AccountRemove {
                    removed_alias: response.removed_alias,
                    replacement_active_alias: response.replacement_active_alias,
                    revision,
                },
            );
            return;
        }
        Ok(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    reserved_aliases.insert(alias.as_str().to_owned());
    // The exchange runs outside this actor. Advancing the shared epoch before
    // descriptor publication and deletion makes a late completion stale even
    // if the same alias is later re-added with identical durable metadata.
    refresh_fences.invalidate(&alias);
    if let Some(descriptor) = accounts.get(&alias) {
        if descriptor.provider != recovery.provider {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "reserved remove alias changed provider",
                    false,
                ),
            );
            return;
        }
        let removed_active = descriptor.active;
        if removed_active {
            providers.lifecycle_clear_discovered_models(&recovery.provider);
        }
        if let Err(error) = accounts.lifecycle_remove(&alias) {
            respond_management_error(&job.route, &error);
            return;
        }
        if removed_active {
            enqueue_catalog_discovery(&recovery.provider, providers, pending_catalog_discoveries);
        }
    }
    #[cfg(test)]
    if let Err(error) = lifecycle::pause_removal(management).await {
        respond_management_error(&job.route, &error);
        return;
    }
    prune_catalog_cache(store, accounts, providers).await;
    // Resolver publication deliberately precedes vault deletion. The public
    // management snapshot waits for the receipt/revision transaction. If the
    // daemon dies after this projection change but before the durable delete,
    // the already-durable pending receipt + alias reservation makes startup
    // repeat both removals. We finalize the durable tombstone only after the
    // vault delete so an acknowledged remove can never retain live material.
    if let Err(error) = try_refresh_resolver_snapshot(snapshot, accounts) {
        respond_management_error(&job.route, &error);
        return;
    }
    let replacement_active_alias = accounts
        .active_for_provider(&recovery.provider)
        .map(|descriptor| descriptor.alias.clone());
    let alias_for_delete = alias.clone();
    let delete =
        tokio::task::spawn_blocking(move || vault.lifecycle_delete(&alias_for_delete)).await;
    match delete {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            respond_management_error(&job.route, &error);
            return;
        }
        Err(_) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::Internal,
                    "account vault deletion worker was lost",
                    true,
                ),
            );
            return;
        }
    }
    let receipt = RemoveReceipt {
        removed_alias: alias.clone(),
        replacement_active_alias: replacement_active_alias.clone(),
    };
    let revision = match store
        .lifecycle_finalize_account_remove_receipt(job.command_id, receipt)
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    reserved_aliases.remove(alias.as_str());
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(&job.route, &error);
        return;
    }
    respond(
        &job.route,
        ResponseBody::AccountRemove {
            removed_alias: alias,
            replacement_active_alias,
            revision,
        },
    );
}

async fn handle_set_default_model(
    profile_id: &str,
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    job: SetDefaultModelJob,
) {
    let identity = SetDefaultModelIdentity {
        provider: job.provider.clone(),
        model: job.model.trim().to_owned(),
        expected_revision: job.expected_revision,
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let preflight = store
        .management_receipt_preflight::<ProviderReceipt>(
            job.command_id.clone(),
            ACCOUNT_SET_DEFAULT_MODEL_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    if matches!(&preflight, Ok(None))
        && let Err(error) = check_expected_revision(store, job.expected_revision).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::AccountSetDefaultModel {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(_) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    if let Err(error) = scope_registry_catalog_to_active_account(
        profile_id,
        &identity.provider,
        accounts,
        providers,
    ) {
        respond_management_error(&job.route, &error);
        return;
    }
    if let Some(summary) = catalog_summary(&identity.provider, accounts, providers)
        .filter(|summary| !summary.model_is_selectable(&identity.model))
    {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::ProviderError,
                summary
                    .selection_reason(Some(&identity.model))
                    .unwrap_or_else(|| "configured deployment requires a model-list fetch".into()),
                true,
            ),
        );
        return;
    }
    if let Err(error) = providers.validate_default_model(&identity.provider, &identity.model) {
        respond_management_error(&job.route, &error);
        return;
    }
    let recovery_json = match serde_json::to_string(&SetDefaultModelRecovery {
        catalog_selection_key: catalog_selection_scope(&identity.provider, accounts, providers),
    }) {
        Ok(json) => json,
        Err(error) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::Internal,
                    format!("default-model recovery could not be encoded: {error}"),
                    false,
                ),
            );
            return;
        }
    };
    match store
        .lifecycle_management_claim_receipt::<ProviderReceipt>(
            job.command_id.clone(),
            ACCOUNT_SET_DEFAULT_MODEL_METHOD.to_owned(),
            request_digest,
            request_json,
            Some(recovery_json),
            Some(job.expected_revision),
        )
        .await
    {
        Ok(ManagementClaim::Committed { response, revision }) => {
            respond(
                &job.route,
                ResponseBody::AccountSetDefaultModel {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    reconcile_catalog_selection_scope(&identity.provider, accounts, providers);
    let profile = match providers.lifecycle_set_default_model(&identity.provider, &identity.model) {
        Ok(profile) => profile,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let Some(provider) = catalog_summary(&profile.provider_id, accounts, providers) else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::StoreCorrupt,
                "configured provider disappeared before receipt finalization",
                false,
            ),
        );
        return;
    };
    let receipt = ProviderReceipt {
        provider,
        revision_unchanged: false,
    };
    let revision = match store
        .lifecycle_finalize_management_receipt(
            job.command_id,
            ACCOUNT_SET_DEFAULT_MODEL_METHOD.to_owned(),
            receipt.clone(),
        )
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    respond(
        &job.route,
        ResponseBody::AccountSetDefaultModel {
            provider: receipt.provider,
            revision,
        },
    );
}

struct ProviderConfigureContext<'a> {
    profile_id: &'a str,
    store: &'a SqliteStoreHandle,
    accounts: &'a mut AccountStore<Box<dyn StoreLike>>,
    snapshot: &'a AccountsSnapshot,
    vault: &'a dyn Vault,
    management: Option<&'a ManagementSnapshot>,
    providers: &'a mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &'a mut AutomaticCatalogDiscoveryQueue,
    endpoint_validator: Arc<dyn ProviderEndpointValidator>,
    model_discoverer: &'a dyn ProviderModelDiscoverer,
}

fn respond_provider_probe_error(route: &LoginRoute, provider: &str, error: CatalogError) {
    let (failure, message, retryable) = match error {
        CatalogError::Transport { reason } => (ProviderProbeFailureWire::Unreachable, reason, true),
        CatalogError::Unauthorized => (
            ProviderProbeFailureWire::Unauthorized,
            "custom provider rejected the API key while listing models".to_owned(),
            false,
        ),
        CatalogError::InvalidBody { reason } => (
            ProviderProbeFailureWire::NonOpenAiCompatibleBody,
            reason,
            false,
        ),
        CatalogError::Empty => (
            ProviderProbeFailureWire::EmptyList,
            "custom provider returned an empty model list".to_owned(),
            false,
        ),
        CatalogError::Unavailable { reason } | CatalogError::Unsupported { reason } => {
            (ProviderProbeFailureWire::Unavailable, reason, false)
        }
        CatalogError::NotModified => (
            ProviderProbeFailureWire::Unavailable,
            "custom provider returned not-modified without a probe cache".to_owned(),
            true,
        ),
    };
    respond(
        route,
        ResponseBody::Error {
            code: ERROR_CODE_PROVIDER_ERROR.into(),
            message,
            retryable,
            data: Some(ErrorData::ProviderProbeFailed {
                provider: provider.to_owned(),
                failure,
            }),
        },
    );
}

/// A custom catalog may receive a user-configured API key, never an OAuth
/// bundle from a mismatched account row. Check the row before touching vault.
#[derive(Debug)]
enum CustomCatalogKeyError {
    WrongAuthMethod,
    Vault(HaiderError),
}

fn custom_catalog_api_key(
    vault: &dyn Vault,
    descriptor: &CredentialDescriptor,
) -> Result<SecretHandle, CustomCatalogKeyError> {
    if descriptor.auth_method != AuthMethod::ApiKey {
        return Err(CustomCatalogKeyError::WrongAuthMethod);
    }
    vault
        .resolve(&descriptor.alias)
        .map_err(CustomCatalogKeyError::Vault)
}

async fn handle_provider_configure(
    context: ProviderConfigureContext<'_>,
    mut job: ProviderConfigureJob,
) {
    let ProviderConfigureContext {
        profile_id,
        store,
        accounts,
        snapshot,
        vault,
        management,
        providers,
        pending_catalog_discoveries,
        endpoint_validator,
        model_discoverer,
    } = context;
    let identity = ProviderConfigureIdentity {
        input: job.input.clone(),
        expected_revision: job.expected_revision,
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let mut previous_auth_requirement = providers
        .get(&job.input.provider)
        .map(|profile| profile.auth_requirement);
    let mut previous_origin = providers
        .get(&job.input.provider)
        .and_then(|profile| profile.base_url.clone());
    let preflight = store
        .management_receipt_preflight::<ProviderReceipt>(
            job.command_id.clone(),
            PROVIDER_CONFIGURE_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    let fresh_command = matches!(&preflight, Ok(None));
    if matches!(&preflight, Ok(None))
        && let Err(error) = check_expected_revision(store, job.expected_revision).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let mut accepted_revision_unchanged = None;
    let mut recovered_catalog = None;
    let mut catalog_producer = None;
    match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::ProviderConfigure {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(Some(ManagementClaim::ResumePending {
            recovery_json: Some(recovery),
        })) => match serde_json::from_str::<ProviderConfigureRecovery>(&recovery) {
            Ok(recovery) => {
                // The request identity is the only trusted explicit model
                // list in a legacy receipt without producer provenance.
                job.input = if recovery.catalog_producer.is_some() {
                    recovery.input
                } else {
                    identity.input.clone()
                };
                previous_auth_requirement = recovery.previous_auth_requirement;
                previous_origin = recovery.previous_origin;
                catalog_producer = recovery.catalog_producer;
                if let Some(models) = recovery
                    .discovered_models
                    .filter(|_| catalog_producer.is_some())
                {
                    recovered_catalog = Some(DiscoveredCatalog {
                        models,
                        etag: recovery.discovered_etag,
                    });
                }
                accepted_revision_unchanged = Some(recovery.revision_unchanged);
            }
            Err(error) => {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        format!("pending provider recovery coordinates are invalid: {error}"),
                        false,
                    ),
                );
                return;
            }
        },
        Ok(Some(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) | None) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    if let Err(error) = scope_registry_catalog_to_active_account(
        profile_id,
        &job.input.provider,
        accounts,
        providers,
    ) {
        respond_management_error(&job.route, &error);
        return;
    }
    let (endpoint_to_validate, validate_repoint_claim) = match accepted_revision_unchanged {
        Some(_) => (None, false),
        None => match providers.get(&job.input.provider) {
            None => (job.input.origin.as_deref(), false),
            Some(profile) if matches!(profile.provenance, ProviderProvenance::Custom) => (
                job.input
                    .origin
                    .as_deref()
                    .filter(|origin| Some(*origin) != profile.base_url.as_deref()),
                true,
            ),
            Some(_) => (None, false),
        },
    };
    if let Some(origin) = endpoint_to_validate {
        if validate_repoint_claim
            && let Err(error) = providers.validate_repoint_origin_claim(&job.input.provider, origin)
        {
            respond_management_error(&job.route, &error);
            return;
        }
        let origin = origin.to_owned();
        // A configuration-only request validates origin safety/DNS but never
        // opens `/models`. Discovery belongs to the post-commit flight.
        let configured_inventory = job.probe_secret.is_none();
        let validation = tokio::spawn(async move {
            if configured_inventory {
                endpoint_validator.validate_configured_origin(&origin).await
            } else {
                endpoint_validator.validate(&origin).await
            }
        })
        .await;
        match validation {
            Ok(Ok(canonical_origin)) => job.input.origin = Some(canonical_origin),
            Ok(Err(error)) if error.code == ErrorCode::ProviderError => {
                respond_provider_probe_error(
                    &job.route,
                    &job.input.provider,
                    CatalogError::Transport {
                        reason: error.message,
                    },
                );
                return;
            }
            Ok(Err(error)) => {
                respond_management_error(&job.route, &error);
                return;
            }
            Err(_) => {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::Internal,
                        "provider endpoint validation worker was lost",
                        true,
                    ),
                );
                return;
            }
        }
    }
    let mut discovered_slugs = recovered_catalog.as_ref().map(|catalog| {
        catalog
            .models
            .iter()
            .map(|model| model.slug.clone())
            .collect::<Vec<_>>()
    });
    let mut discovered_catalog = recovered_catalog;
    if accepted_revision_unchanged.is_none() {
        let existing = providers.get(&job.input.provider).cloned();
        let origin = job.input.origin.as_deref().or_else(|| {
            existing
                .as_ref()
                .and_then(|profile| profile.base_url.as_deref())
        });
        let should_discover = job.probe_secret.is_some();
        if !should_discover
            && !job.input.models.is_empty()
            && existing
                .as_ref()
                .is_none_or(|profile| matches!(profile.provenance, ProviderProvenance::Custom))
        {
            // An explicit list is durable provider configuration, not a
            // fetched catalog owned by whichever credential is active now.
            // Empty means post-commit discovery remains pending.
            discovered_slugs = Some(job.input.models.clone());
        }
        if should_discover {
            let Some(origin) = origin else {
                respond_error(
                    &job.route,
                    ERROR_CODE_INVALID_ARGUMENT,
                    "custom provider model discovery requires a base URL",
                    false,
                );
                return;
            };
            let family = job
                .input
                .api_family
                .or_else(|| existing.as_ref().map(|profile| profile.api_family));
            let source = match family {
                Some(ProviderApiFamilyWire::OpenAiChatCompletions) => {
                    CatalogSource::OpenAiCompatible {
                        origin: origin.to_owned(),
                    }
                }
                Some(ProviderApiFamilyWire::AnthropicMessages) => {
                    CatalogSource::AnthropicCompatible {
                        origin: origin.to_owned(),
                    }
                }
                _ => {
                    respond_error(
                        &job.route,
                        ERROR_CODE_INVALID_ARGUMENT,
                        "custom provider model discovery requires the openai or anthropic API family",
                        false,
                    );
                    return;
                }
            };
            let auth_requirement = job
                .input
                .auth_requirement
                .or_else(|| existing.as_ref().map(|profile| profile.auth_requirement));
            let discovery = match auth_requirement {
                Some(ProviderAuthRequirementWire::ApiKey) => {
                    if let Some(secret) = job.probe_secret.as_ref() {
                        match std::str::from_utf8(secret) {
                            Ok(secret) => {
                                model_discoverer
                                    .discover(
                                        source.clone(),
                                        model_discoverer.destination(&source),
                                        Some(secret),
                                        None,
                                    )
                                    .await
                            }
                            Err(_) => {
                                respond_error(
                                    &job.route,
                                    ERROR_CODE_INVALID_ARGUMENT,
                                    "staged API key is not valid UTF-8",
                                    false,
                                );
                                return;
                            }
                        }
                    } else {
                        let Some(descriptor) = accounts.active_for_provider(&job.input.provider)
                        else {
                            respond_error(
                                &job.route,
                                ERROR_CODE_CREDENTIAL_MISSING,
                                "provider model discovery requires an API key",
                                false,
                            );
                            return;
                        };
                        let credential = match custom_catalog_api_key(vault, descriptor) {
                            Ok(credential) => credential,
                            Err(CustomCatalogKeyError::WrongAuthMethod) => {
                                respond_error(
                                    &job.route,
                                    ERROR_CODE_UNAUTHORIZED,
                                    "provider model discovery requires an API key",
                                    false,
                                );
                                return;
                            }
                            Err(CustomCatalogKeyError::Vault(error)) => {
                                respond_error(
                                    &job.route,
                                    ERROR_CODE_CREDENTIAL_MISSING,
                                    &error.message,
                                    error.retryable,
                                );
                                return;
                            }
                        };
                        let secret = match std::str::from_utf8(credential.expose_secret()) {
                            Ok(secret) => secret,
                            Err(_) => {
                                respond_error(
                                    &job.route,
                                    ERROR_CODE_CREDENTIAL_MISSING,
                                    "stored API key is not valid UTF-8",
                                    false,
                                );
                                return;
                            }
                        };
                        model_discoverer
                            .discover(
                                source.clone(),
                                model_discoverer.destination(&source),
                                Some(secret),
                                None,
                            )
                            .await
                    }
                }
                Some(ProviderAuthRequirementWire::None) => {
                    if job.probe_secret.is_some() {
                        respond_error(
                            &job.route,
                            ERROR_CODE_INVALID_ARGUMENT,
                            "a no-auth provider must not carry a probe credential",
                            false,
                        );
                        return;
                    }
                    model_discoverer
                        .discover(
                            source.clone(),
                            model_discoverer.destination(&source),
                            None,
                            None,
                        )
                        .await
                }
                _ => {
                    respond_error(
                        &job.route,
                        ERROR_CODE_INVALID_ARGUMENT,
                        "custom provider model discovery requires api_key or no authentication",
                        false,
                    );
                    return;
                }
            };
            let catalog = match discovery {
                Ok(catalog) => catalog,
                Err(error) => {
                    respond_provider_probe_error(&job.route, &job.input.provider, error);
                    return;
                }
            };
            let slugs = catalog
                .models
                .iter()
                .map(|model| model.slug.clone())
                .collect::<Vec<_>>();
            let selected_default = job
                .input
                .default_model
                .as_ref()
                .filter(|model| slugs.contains(model))
                .cloned()
                .or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|profile| profile.default_model.as_ref())
                        .filter(|model| slugs.contains(model))
                        .cloned()
                })
                .or_else(|| slugs.first().cloned());
            if job.probe_secret.is_some() {
                // A staged secret is only a probe. It has no committed account
                // incarnation, so its private rows cannot become the active
                // account's fetched inventory or durable catalog. Normal validation
                // retains only scoped facts and existing explicit deployments.
                discovered_slugs = (!job.input.models.is_empty()).then(|| {
                    slugs
                        .into_iter()
                        .filter(|slug| job.input.models.iter().any(|model| model.trim() == slug))
                        .collect()
                });
            } else {
                catalog_producer = auth_requirement.and_then(|auth| {
                    configure_catalog_producer(
                        profile_id,
                        &job.input.provider,
                        Some(origin),
                        auth,
                        accounts,
                    )
                });
                job.input.models = slugs.clone();
                job.input.default_model = selected_default;
                discovered_slugs = Some(slugs);
                discovered_catalog = Some(catalog);
            }
        }
    }
    let custom_repoint = providers.get(&job.input.provider).is_some_and(|profile| {
        matches!(profile.provenance, ProviderProvenance::Custom) && job.input.origin.is_some()
    });
    let discover_after_commit = job.probe_secret.is_none() && job.input.models.is_empty();
    let validate = match discovered_slugs.as_deref() {
        Some(inventory) => {
            providers.validate_configure_with_inventory(job.input.clone(), inventory)
        }
        None => providers.validate_configure(job.input.clone()),
    };
    let configuration_changed = match validate {
        Ok(changed) => changed,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    // A fresh configure that explicitly supplies the custom provider's
    // already-stored origin (including a spelling canonicalized by the
    // shared validator) is a semantic no-op. Its recovery coordinates embed
    // the public response so the store can atomically claim and commit the
    // receipt at the current revision; replay stays durable without opening
    // a pending-receipt window for an operation with no profile side effect.
    // Completing a saved configuration still needs its revision and
    // publication; the atomic no-op receipt cannot retire that work.
    let completing_configuration =
        match lifecycle::confirm_provider_configuration(management, &job.input.provider).await {
            Ok(pending) => pending,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        };
    let mut revision_unchanged = accepted_revision_unchanged
        .unwrap_or(fresh_command && custom_repoint && !configuration_changed)
        && !completing_configuration;
    if revision_unchanged {
        // A repeated explicit inventory is a true no-op: retain its model
        // metadata and fetched timestamp along with the management revision.
        discovered_catalog = None;
    }
    let revision_unchanged_response = if revision_unchanged {
        match catalog_summary(&job.input.provider, accounts, providers) {
            Some(provider) => Some(ProviderReceipt {
                provider,
                revision_unchanged: true,
            }),
            None => {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        "no-op provider configuration disappeared before receipt claim",
                        false,
                    ),
                );
                return;
            }
        }
    } else {
        None
    };
    let recovery_json = match serde_json::to_string(&ProviderConfigureRecovery {
        input: job.input.clone(),
        previous_auth_requirement,
        previous_origin: previous_origin.clone(),
        discovered_models: discovered_catalog
            .as_ref()
            .map(|catalog| catalog.models.clone()),
        discovered_etag: discovered_catalog
            .as_ref()
            .and_then(|catalog| catalog.etag.clone()),
        catalog_producer: catalog_producer.clone(),
        revision_unchanged,
        revision_unchanged_response,
    }) {
        Ok(recovery_json) => recovery_json,
        Err(error) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::Internal,
                    format!("could not encode provider recovery coordinates: {error}"),
                    false,
                ),
            );
            return;
        }
    };
    match store
        .lifecycle_management_claim_receipt::<ProviderReceipt>(
            job.command_id.clone(),
            PROVIDER_CONFIGURE_METHOD.to_owned(),
            request_digest,
            request_json,
            Some(recovery_json),
            Some(job.expected_revision),
        )
        .await
    {
        Ok(ManagementClaim::Committed { response, revision }) => {
            respond(
                &job.route,
                ResponseBody::ProviderConfigure {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(ManagementClaim::ResumePending {
            recovery_json: Some(recovery),
        }) => {
            if let Ok(recovery) = serde_json::from_str::<ProviderConfigureRecovery>(&recovery) {
                job.input = if recovery.catalog_producer.is_some() {
                    recovery.input
                } else {
                    identity.input.clone()
                };
                previous_auth_requirement = recovery.previous_auth_requirement;
                previous_origin = recovery.previous_origin;
                catalog_producer = recovery.catalog_producer;
                revision_unchanged = recovery.revision_unchanged && !completing_configuration;
            }
        }
        Ok(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    let auth_change = previous_auth_requirement
        .zip(job.input.auth_requirement)
        .filter(|(previous, current)| previous != current);
    let profile = if revision_unchanged {
        match providers.get(&job.input.provider).cloned() {
            Some(profile) => profile,
            None => {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        "no-op provider configuration disappeared before finalization",
                        false,
                    ),
                );
                return;
            }
        }
    } else {
        let configured = match discovered_slugs.as_deref() {
            Some(inventory) if catalog_producer.is_some() => {
                // A resumed discovery receipt carries fetched slugs in its
                // recovery input. Only the original caller's deployments
                // are permanent configuration, on both live and startup replay.
                job.input.models = identity.input.models.clone();
                let retired = catalog_producer.as_ref().is_some_and(|producer| {
                    configure_catalog_producer(
                        profile_id,
                        &producer.provider,
                        producer.origin.as_deref(),
                        producer.auth,
                        accounts,
                    )
                    .as_ref()
                        != Some(producer)
                });
                providers.lifecycle_reconcile_discovered_configure(job.input, inventory, retired)
            }
            Some(inventory) => providers.lifecycle_configure_with_inventory(job.input, inventory),
            None => providers.lifecycle_configure(job.input),
        };
        match configured {
            Ok(profile) => profile,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        }
    };
    let configuration_boundary = !revision_unchanged
        && (previous_origin != profile.base_url
            || previous_auth_requirement.is_some_and(|auth| auth != profile.auth_requirement));
    if configuration_boundary {
        // The profile JSON may already be durable. Hide its prior fetched
        // rows even if reserving a new incarnation or pruning then fails;
        // receipt recovery completes the boundary before restart hydration.
        providers.lifecycle_clear_discovered_models(&profile.provider_id);
        reconcile_catalog_selection_scope(&profile.provider_id, accounts, providers);
        // The JSON save has committed. Admission readers must lose the old
        // inventory before any remaining fallible write, including journaling.
        // Receipt finalization still owns the durable revision advance.
        publish_management_snapshot_with_inventory(
            snapshot,
            management,
            accounts,
            providers,
            management
                .and_then(|view| view.inspect(|view| view.revision))
                .unwrap_or(job.expected_revision),
        );
        if let Err(error) = mint_provider_incarnations(accounts, &profile.provider_id) {
            respond_management_error(&job.route, &error);
            return;
        }
        reconcile_catalog_selection_scope(&profile.provider_id, accounts, providers);
        refresh_resolver_snapshot(snapshot, accounts);
        if let Err(error) = store
            .lifecycle_delete_provider_models(profile.provider_id.clone())
            .await
        {
            respond_management_error(&job.route, &error);
            return;
        }
        prune_catalog_cache(store, accounts, providers).await;
    }
    let auth_event_revision = if let Some((previous, auth_requirement)) = auth_change {
        let Some(anticipated_revision) = job.expected_revision.checked_add(1) else {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "provider auth revision space is exhausted",
                    false,
                ),
            );
            return;
        };
        if let Err(error) = journal_provider_auth_changed(
            store,
            &job.command_id,
            &profile.provider_id,
            previous,
            auth_requirement,
            anticipated_revision,
        )
        .await
        {
            respond_management_error(&job.route, &error);
            return;
        }
        Some(anticipated_revision)
    } else {
        None
    };
    let can_bind_catalog = job.probe_secret.is_none();
    let producer_is_current = catalog_producer.as_ref().is_some_and(|producer| {
        configure_catalog_producer(
            profile_id,
            &profile.provider_id,
            profile.base_url.as_deref(),
            profile.auth_requirement,
            accounts,
        )
        .as_ref()
            == Some(producer)
    });
    let public_catalog = profile.provenance == ProviderProvenance::BuiltIn
        && matches!(
            haider_provider::provider_catalog_definition(&profile.provider_id),
            haider_provider::ProviderCatalogDefinition::Public { .. }
        );
    let update_scope = discovered_catalog.as_ref().and_then(|_| {
        crate::accounts::catalog_producer(profile_id, &profile.provider_id, accounts, providers)
            .map(|producer| catalog_evidence_scope(&producer))
    });
    if let Some(scope) = update_scope.as_deref()
        && let Err(error) = catalog_facts::begin_update(store, providers, scope).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    if discovered_catalog.is_some()
        && !can_bind_catalog
        && catalog_is_account_scoped(&profile.provider_id, providers)
    {
        providers.lifecycle_clear_discovered_models(&profile.provider_id);
    } else if (public_catalog || (can_bind_catalog && producer_is_current))
        && let Some(catalog) = discovered_catalog
    {
        let models_json = match serde_json::to_string(&catalog.models) {
            Ok(models_json) => models_json,
            Err(error) => {
                respond_error(
                    &job.route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &format!("could not encode provider model catalog: {error}"),
                    false,
                );
                return;
            }
        };
        let fetched_at_ms = unix_ms_after(Duration::ZERO);
        if let Some(cache_key) = active_catalog_cache_key(&profile.provider_id, accounts, providers)
            && let Err(error) = store
                .lifecycle_put_provider_models(
                    cache_key.into(),
                    models_json,
                    catalog.etag,
                    fetched_at_ms,
                )
                .await
        {
            respond_error(
                &job.route,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
            );
            return;
        }
        providers.lifecycle_replace_owned_discovered_models(
            profile.provider_id.clone(),
            catalog.models,
            fetched_at_ms,
            active_catalog_cache_key(&profile.provider_id, accounts, providers),
        );
    }
    prune_catalog_cache(store, accounts, providers).await;
    let Some(provider) = catalog_summary(&profile.provider_id, accounts, providers) else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::StoreCorrupt,
                "configured provider disappeared before receipt finalization",
                false,
            ),
        );
        return;
    };
    let receipt = ProviderReceipt {
        provider,
        revision_unchanged,
    };
    let revision = match store
        .lifecycle_finalize_management_receipt(
            job.command_id,
            PROVIDER_CONFIGURE_METHOD.to_owned(),
            receipt.clone(),
        )
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Some(anticipated_revision) = auth_event_revision
        && revision != anticipated_revision
    {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!(
                    "provider auth event revision {anticipated_revision} differs from committed revision {revision}"
                ),
                false,
            ),
        );
        return;
    }
    if !revision_unchanged && let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    if let Some(scope) = update_scope.as_deref()
        && let Err(error) = catalog_facts::complete_update(
            store,
            providers,
            scope,
            management,
            providers
                .catalog_model_source()
                .inventory(&profile.provider_id),
        )
        .await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    if discover_after_commit
        && matches!(profile.auth_requirement, ProviderAuthRequirementWire::None)
    {
        enqueue_catalog_discovery(&profile.provider_id, providers, pending_catalog_discoveries);
    }
    if let Err(error) =
        lifecycle::confirm_provider_configuration(management, &profile.provider_id).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(&job.route, &error);
        return;
    }
    respond(
        &job.route,
        ResponseBody::ProviderConfigure {
            provider: receipt.provider,
            revision,
        },
    );
}

async fn handle_provider_remove(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    refresh_in_progress: bool,
    job: ProviderRemoveJob,
) {
    let identity = ProviderRemoveIdentity {
        provider: job.provider.clone(),
        expected_revision: job.expected_revision,
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let preflight = store
        .management_receipt_preflight::<ProviderRemoveReceipt>(
            job.command_id.clone(),
            PROVIDER_REMOVE_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    if matches!(&preflight, Ok(None))
        && let Err(error) = check_expected_revision(store, job.expected_revision).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let resume_pending = match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::ProviderRemove {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(Some(ManagementClaim::Fresh)) => unreachable!("preflight never returns Fresh"),
        Ok(Some(ManagementClaim::ResumePending { .. })) => true,
        Ok(None) => {
            let Some(profile) = providers.get(&job.provider) else {
                respond_provider_remove_refused(
                    &job.route,
                    &job.provider,
                    ProviderRemoveRefusalReasonWire::NotFound,
                    Vec::new(),
                );
                return;
            };
            if !matches!(profile.provenance, ProviderProvenance::Custom) {
                respond_provider_remove_refused(
                    &job.route,
                    &job.provider,
                    ProviderRemoveRefusalReasonWire::ReleaseOwned,
                    Vec::new(),
                );
                return;
            }
            let blocking_aliases = provider_blocking_aliases(accounts, &job.provider);
            if !blocking_aliases.is_empty() {
                respond_provider_remove_refused(
                    &job.route,
                    &job.provider,
                    ProviderRemoveRefusalReasonWire::BlockingAccounts,
                    blocking_aliases,
                );
                return;
            }
            if refresh_in_progress {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::Busy,
                        format!(
                            "provider `{}` has a model refresh in progress",
                            job.provider
                        ),
                        true,
                    ),
                );
                return;
            }
            false
        }
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    match store
        .lifecycle_management_claim_receipt::<ProviderRemoveReceipt>(
            job.command_id.clone(),
            PROVIDER_REMOVE_METHOD.to_owned(),
            request_digest,
            request_json,
            None,
            Some(job.expected_revision),
        )
        .await
    {
        Ok(ManagementClaim::Committed { response, revision }) => {
            respond(
                &job.route,
                ResponseBody::ProviderRemove {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(ManagementClaim::Fresh | ManagementClaim::ResumePending { .. }) => {}
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    let blocking_aliases = provider_blocking_aliases(accounts, &job.provider);
    if !blocking_aliases.is_empty() {
        respond_provider_remove_refused(
            &job.route,
            &job.provider,
            ProviderRemoveRefusalReasonWire::BlockingAccounts,
            blocking_aliases,
        );
        return;
    }
    let removed = if resume_pending {
        providers.lifecycle_reconcile_remove(&job.provider)
    } else {
        providers.lifecycle_remove_custom(&job.provider)
    };
    if let Err(error) = removed {
        respond_management_error(&job.route, &error);
        return;
    }
    prune_catalog_cache(store, accounts, providers).await;
    let receipt = ProviderRemoveReceipt {
        provider: job.provider.clone(),
    };
    let revision = match store
        .lifecycle_finalize_provider_remove_receipt(
            job.command_id,
            job.provider.clone(),
            receipt.clone(),
        )
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(&job.route, &error);
        return;
    }
    respond(
        &job.route,
        ResponseBody::ProviderRemove {
            provider: receipt.provider,
            revision,
        },
    );
}

async fn handle_provider_set_trust(
    profile_id: &str,
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    job: ProviderSetTrustJob,
) {
    let identity = ProviderSetTrustIdentity {
        provider: job.provider.clone(),
        trust: job.trust,
        expected_revision: job.expected_revision,
    };
    let (request_json, request_digest) = match command_json(&identity) {
        Ok(value) => value,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let preflight = store
        .management_receipt_preflight::<ProviderReceipt>(
            job.command_id.clone(),
            PROVIDER_SET_TRUST_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await;
    if matches!(&preflight, Ok(None))
        && let Err(error) = check_expected_revision(store, job.expected_revision).await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let recovered_previous = match preflight {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            respond(
                &job.route,
                ResponseBody::ProviderSetTrust {
                    provider: response.provider,
                    revision,
                },
            );
            return;
        }
        Ok(Some(ManagementClaim::ResumePending { recovery_json })) => {
            let Some(ProviderSetTrustRecovery { previous }) =
                recovery_json.and_then(|json| serde_json::from_str(&json).ok())
            else {
                respond_management_error(
                    &job.route,
                    &HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        "pending provider-trust receipt has no recovery coordinates",
                        false,
                    ),
                );
                return;
            };
            Some(previous)
        }
        Ok(_) => None,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if matches!(job.trust, ProviderTrustWire::Unknown) {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                "provider trust must be full or lockdown",
                false,
            ),
        );
        return;
    }
    let Some(previous_before_claim) = providers.get(&job.provider).map(|profile| profile.trust)
    else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("provider `{}` is not registered", job.provider),
                false,
            ),
        );
        return;
    };
    let previous_trust = recovered_previous.unwrap_or(previous_before_claim);
    let (receipt, revision) = match commit_provider_trust(
        profile_id,
        store,
        accounts,
        providers,
        &job.command_id,
        &identity,
        previous_trust,
    )
    .await
    {
        Ok(committed) => committed,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    respond(
        &job.route,
        ResponseBody::ProviderSetTrust {
            provider: receipt.provider,
            revision,
        },
    );
}

async fn commit_provider_trust(
    profile_id: &str,
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    command_id: &str,
    identity: &ProviderSetTrustIdentity,
    previous: ProviderTrustWire,
) -> Result<(ProviderReceipt, u64), HaiderError> {
    scope_registry_catalog_to_active_account(profile_id, &identity.provider, accounts, providers)?;
    let receipt = ProviderReceipt {
        provider: providers.preview_trust(
            &identity.provider,
            identity.trust,
            &provider_credential_ready_for_summary(accounts),
        )?,
        revision_unchanged: false,
    };
    let revision = identity.expected_revision.checked_add(1).ok_or_else(|| {
        HaiderError::new(
            ErrorCode::StoreCorrupt,
            "provider trust revision space is exhausted",
            false,
        )
    })?;
    let payload = serde_json::to_value(EventPayload::ProviderTrustChanged(ProviderTrustChanged {
        provider: identity.provider.clone(),
        previous: provider_trust_label(previous).to_owned(),
        trust: provider_trust_label(identity.trust).to_owned(),
        revision,
    }))
    .map_err(|error| {
        HaiderError::new(
            ErrorCode::Internal,
            format!("cannot serialize provider trust event: {error}"),
            false,
        )
    })?;
    let envelopes = provider_management_events(
        store,
        EventId::new(format!("provider-trust-{command_id}")),
        &identity.provider,
        payload,
    )
    .await?;
    let (request_json, request_digest) = command_json(identity)?;
    let revision = store
        .lifecycle_finalize_provider_trust_receipt(
            command_id.to_owned(),
            receipt.clone(),
            identity.expected_revision,
            (request_digest, request_json),
            envelopes,
        )
        .await?;
    providers.lifecycle_publish_trust(&identity.provider, identity.trust);
    Ok((receipt, revision))
}

async fn journal_provider_auth_changed(
    store: &SqliteStoreHandle,
    command_id: &str,
    provider: &str,
    previous: ProviderAuthRequirementWire,
    auth_requirement: ProviderAuthRequirementWire,
    revision: u64,
) -> Result<(), HaiderError> {
    let payload = serde_json::to_value(EventPayload::ProviderAuthChanged(ProviderAuthChanged {
        provider: provider.to_owned(),
        previous: provider_auth_label(previous).to_owned(),
        auth_requirement: provider_auth_label(auth_requirement).to_owned(),
        revision,
    }))
    .map_err(|error| {
        HaiderError::new(
            ErrorCode::Internal,
            format!("cannot serialize provider auth event: {error}"),
            false,
        )
    })?;
    journal_provider_management_event(
        store,
        EventId::new(format!("provider-auth-{command_id}")),
        provider,
        payload,
    )
    .await
}

async fn journal_provider_management_event(
    store: &SqliteStoreHandle,
    event_id: EventId,
    provider: &str,
    payload: impl Into<RawPayload>,
) -> Result<(), HaiderError> {
    for mut envelope in provider_management_events(store, event_id, provider, payload).await? {
        StoreHandle::append(store, std::slice::from_mut(&mut envelope)).await?;
    }
    Ok(())
}

async fn provider_management_events(
    store: &SqliteStoreHandle,
    event_id: EventId,
    provider: &str,
    payload: impl Into<RawPayload>,
) -> Result<Vec<haider_protocol::envelope::RawEnvelope>, HaiderError> {
    let payload = payload.into();
    let mut envelopes = Vec::new();
    let profile_id = store.profile_installation_id().await?;
    for session_id in store.session_ids().await? {
        let Some(metadata) = store.session_metadata(&session_id).await? else {
            continue;
        };
        let binding_profile = profile_id.clone();
        let binding_session = session_id.as_str().to_owned();
        let bound_provider = crate::lockdown::on_blocking_pool(move || {
            crate::lockdown::global()
                .ok()
                .map(|manager| manager.latest_session_provider(&binding_profile, &binding_session))
                .transpose()
                .map(Option::flatten)
        })
        .await
        .map_err(|error| HaiderError::new(ErrorCode::Internal, error.to_string(), false))?;
        if metadata.provider != provider && bound_provider.as_deref() != Some(provider) {
            continue;
        }
        // Length-prefix the command coordinate so arbitrary ids cannot alias.
        let session_event_id = EventId::new(format!(
            "{}:{}:{}",
            event_id.as_str().len(),
            event_id,
            session_id,
        ));
        let mut cursor = 0_u64;
        let mut already_journaled = false;
        loop {
            let page = StoreHandle::read_for(
                store,
                haider_platform::phase_trace::StoreReadCaller::Accounts,
                &session_id,
                cursor,
                512,
            )
            .await?;
            if page.is_empty() {
                break;
            }
            already_journaled = page.iter().any(|envelope| {
                (envelope.event_id == session_event_id || envelope.event_id == event_id)
                    && envelope.payload == payload
            });
            if already_journaled {
                break;
            }
            let Some(next) = page.last().map(|envelope| envelope.seq) else {
                break;
            };
            if next <= cursor {
                return Err(HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "provider management journal scan did not advance",
                    false,
                ));
            }
            cursor = next;
        }
        if already_journaled {
            continue;
        }
        let envelope = EventEnvelope {
            schema_version: SCHEMA_VERSION,
            event_id: session_event_id,
            seq: 0,
            session_id,
            branch_id: None,
            run_id: None,
            agent_id: None,
            device_id: DeviceId::new("provider-management"),
            authority_epoch: 0,
            worker_generation: store.worker_generation(),
            causation_id: None,
            correlation_id: None,
            committed_at_ms: 0,
            render: RenderTargets {
                ui: true,
                durable: true,
                prompt: PromptRender::Omit,
            },
            payload: payload.clone(),
        };
        envelopes.push(envelope);
    }
    Ok(envelopes)
}

const fn provider_trust_label(trust: ProviderTrustWire) -> &'static str {
    match trust {
        ProviderTrustWire::Full => "full",
        ProviderTrustWire::Lockdown => "lockdown",
        ProviderTrustWire::Unknown => "unknown",
        _ => "unknown",
    }
}

const fn provider_auth_label(auth: ProviderAuthRequirementWire) -> &'static str {
    match auth {
        ProviderAuthRequirementWire::ApiKey => "api_key",
        ProviderAuthRequirementWire::None => "none",
        ProviderAuthRequirementWire::OAuth => "oauth",
        ProviderAuthRequirementWire::Unknown => "unknown",
        _ => "unknown",
    }
}

/// The R10 login flow, executed on the actor. See the module charter for the
/// commit-order and ownership laws this implements.
#[allow(clippy::too_many_arguments)]
async fn handle_login(
    refresh_fences: &RefreshFenceRegistry,
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    validator: &dyn CredentialValidator,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    _profile_id: &str,
    default_model: &str,
    pending: &mut HashMap<String, PendingSecret>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    reserved_aliases: &HashSet<String>,
    job: LoginJob,
) {
    let LoginJob {
        command_id,
        provider,
        display_alias,
        validation_model,
        replace_existing,
        secret,
        route,
    } = job;
    // A custom profile supplies endpoint/default metadata, but its remote
    // catalog is discovered only after the credential commits. Everything
    // else keeps the fixed validator set.
    let custom_target = custom_login_target(management, &provider);
    // G4b: the enterprise builtins validate at their PROFILE endpoint with
    // the profile's declared default model spelling.
    let enterprise_target = enterprise_login_target(management, &provider);
    if !validator.supports(&provider) && custom_target.is_none() {
        respond_error(
            &route,
            ERROR_CODE_INVALID_ARGUMENT,
            &format!("no credential validator for provider {provider}"),
            false,
        );
        return;
    }
    let selected_alias = match display_alias {
        Some(alias) => match normalize_account_alias(&alias) {
            Ok(alias) => alias,
            Err(error) => {
                respond_error(&route, ERROR_CODE_INVALID_ARGUMENT, &error.message, false);
                return;
            }
        },
        None => canonical_api_alias(&provider, &command_id),
    };
    let identity = LoginIdentity {
        provider: provider.clone(),
        // A custom profile's DECLARED default outranks the global one —
        // validating a local server against the global (vendor) model id
        // would 404 on every honest server.
        resolved_model: validation_model.unwrap_or_else(|| {
            custom_target
                .as_ref()
                .and_then(|(_, default, _)| default.clone())
                .or_else(|| {
                    enterprise_target
                        .as_ref()
                        .and_then(|(_, default)| default.clone())
                })
                .unwrap_or_else(|| default_model.to_owned())
        }),
        display_alias: Some(selected_alias.clone()),
        physical_alias: selected_alias,
        replace_existing,
    };
    let request_json = match identity.canonical_json() {
        Ok(json) => json,
        Err(error) => {
            respond_error(&route, ERROR_CODE_INVALID_ARGUMENT, &error.message, false);
            return;
        }
    };
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();

    // Transaction A: replay preflight + pending claim (one store call; the
    // generic receipt path — see Store::login_claim_receipt).
    let claim = store
        .lifecycle_login_claim_receipt(command_id.clone(), request_digest, request_json)
        .await;
    let resume = match claim {
        Ok(LoginClaim::Committed(response)) => {
            // Lost-response retry: wipe any fresh stage and replay the
            // committed result (secret drops zeroized here).
            drop(secret);
            pending.remove(&command_id);
            enqueue_catalog_discovery(
                &response.descriptor.provider,
                providers,
                pending_catalog_discoveries,
            );
            respond(
                &route,
                ResponseBody::AccountLoginApi {
                    descriptor: response.descriptor,
                },
            );
            return;
        }
        Ok(LoginClaim::Fresh) => false,
        Ok(LoginClaim::ResumePending) => true,
        Err(error) => {
            respond_error(
                &route,
                ERROR_CODE_INVALID_ARGUMENT,
                &error.message,
                error.retryable,
            );
            return;
        }
    };

    let alias = CredentialAlias::new(identity.physical_alias.clone());
    if reserved_aliases.contains(alias.as_str()) {
        if let Some(secret) = secret {
            pending.insert(
                command_id,
                PendingSecret {
                    secret,
                    claimed_at: Instant::now(),
                },
            );
        }
        respond_error(
            &route,
            ERROR_CODE_BUSY,
            "account alias is reserved by pending removal cleanup",
            true,
        );
        return;
    }
    // Prefer a still-live command-owned secret over crash reconciliation.
    // This matters for an in-place re-key: the old descriptor legitimately
    // exists while a retryable validation is pending, so treating descriptor
    // presence as proof of commit would finalize the old key instead of
    // retrying the replacement.
    let secret = secret.or_else(|| {
        pending
            .remove(&command_id)
            .filter(|entry| entry.claimed_at.elapsed() < SECRET_TTL)
            .map(|entry| entry.secret)
    });
    if resume {
        // Crash-boundary reconciliation at command time (R10 step 10):
        // descriptor present -> finalize; vault-only -> resume descriptor
        // commit; neither -> continue with a fresh stage below.
        if accounts.get(&alias).is_some() && secret.is_none() && !replace_existing {
            drop(secret);
            pending.remove(&command_id);
            finalize_and_respond(
                store,
                accounts,
                providers,
                snapshot,
                management,
                &command_id,
                &alias,
                &route,
                pending_catalog_discoveries,
            )
            .await;
            return;
        }
        if !replace_existing && accounts.get(&alias).is_none() && vault.resolve(&alias).is_ok() {
            drop(secret);
            pending.remove(&command_id);
            let before = accounts.list().to_vec();
            let descriptor = descriptor_for(&identity, &alias, None, None);
            if let Err(error) = accounts.lifecycle_add(descriptor) {
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &format!("resumed descriptor commit failed: {}", error.message),
                    true,
                );
                return;
            }
            finish_catalog_account_mutation(
                store,
                &before,
                accounts,
                providers,
                pending_catalog_discoveries,
            )
            .await;
            finalize_and_respond(
                store,
                accounts,
                providers,
                snapshot,
                management,
                &command_id,
                &alias,
                &route,
                pending_catalog_discoveries,
            )
            .await;
            return;
        }
    }

    // Fresh validation needs a secret: the just-claimed stage, or the
    // pending command's retained secret, or an explicit restage.
    let secret = match secret {
        Some(secret) => secret,
        None => {
            respond_error(
                &route,
                ERROR_CODE_RESTAGE_REQUIRED,
                "staged secret is no longer available; stage the key again and retry",
                true,
            );
            return;
        }
    };

    let validation = match &custom_target {
        Some(_) => {
            // A remote catalog is advisory discovery, never credential
            // validation on the mutation path. Commit syntactically valid
            // key material first; the queued catalog flight and the next
            // inference turn report remote authentication independently.
            accept_configured_custom_key(&provider, &secret)
        }
        None => {
            validator
                .validate(
                    &provider,
                    &identity.resolved_model,
                    &secret,
                    enterprise_target
                        .as_ref()
                        .map(|(origin, _)| origin.as_str()),
                )
                .await
        }
    };
    match validation {
        Ok(validated) => {
            // Replacement permission also covers re-enrollment after a
            // no-auth update removed this alias. Only an existing descriptor
            // uses the replace operation.
            let replacing = accounts.get(&alias).is_some();
            let before = accounts.list().to_vec();
            let prior_secret = if replacing {
                vault.resolve(&alias).ok()
            } else {
                None
            };
            let same_key = prior_secret
                .as_ref()
                .is_some_and(|prior| bool::from(prior.expose_secret().ct_eq(secret.as_ref())));
            if let Err(error) =
                refresh_fences.bind_legacy_api_key(accounts.get(&alias), prior_secret.as_ref())
            {
                respond_management_error(&route, &error);
                return;
            }
            // Deny inference/discovery reads until descriptor publication or rollback.
            let _credential_write = match refresh_fences.begin_credential_write(&alias) {
                Ok(guard) => guard,
                Err(error) => {
                    respond_management_error(&route, &error);
                    return;
                }
            };
            let mut account_identity = api_key_identity(&provider, &secret);
            if same_key {
                if let Some(previous) = accounts
                    .get(&alias)
                    .and_then(|d| d.account_identity.clone())
                {
                    account_identity = previous;
                }
            } else {
                advance_api_key_intake_epoch(
                    &mut account_identity,
                    accounts
                        .get(&alias)
                        .and_then(|d| d.account_identity.as_ref()),
                );
            }
            let mut descriptor = descriptor_for(
                &identity,
                &alias,
                Some(validated.identity),
                Some(account_identity),
            );
            descriptor.credential_digest = Some(blake3::hash(&secret).to_hex().to_string());
            if let Err(error) = accounts.prepare_replacement(&descriptor) {
                pending.insert(
                    command_id.clone(),
                    PendingSecret {
                        secret,
                        claimed_at: Instant::now(),
                    },
                );
                respond_management_error(&route, &error);
                return;
            }
            // Keychain first (R10 step 9).
            if let Err(error) = vault.lifecycle_put(&alias, &secret) {
                pending.insert(
                    command_id.clone(),
                    PendingSecret {
                        secret,
                        claimed_at: Instant::now(),
                    },
                );
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &format!("vault write failed: {}", error.message),
                    true,
                );
                return;
            }
            drop(secret);
            pending.remove(&command_id);
            let descriptor_result = if replacing {
                accounts.lifecycle_replace(descriptor)
            } else {
                accounts.lifecycle_add(descriptor)
            };
            if let Err(error) = descriptor_result {
                // Synchronous descriptor-save failure deletes the
                // just-written vault alias on add, or restores the prior
                // bytes on an in-place re-key. The receipt stays pending and
                // a fresh stage retries.
                let rollback = match prior_secret {
                    Some(previous) => vault.lifecycle_put(&alias, previous.expose_secret()),
                    None => vault.lifecycle_delete(&alias),
                };
                if rollback.is_err() {
                    respond_error(
                        &route,
                        ERROR_CODE_PROVIDER_ERROR,
                        "descriptor save and vault rollback failed",
                        true,
                    );
                    return;
                }
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &format!("descriptor save failed: {}", error.message),
                    true,
                );
                return;
            }
            finish_catalog_account_mutation(
                store,
                &before,
                accounts,
                providers,
                pending_catalog_discoveries,
            )
            .await;
            finalize_and_respond(
                store,
                accounts,
                providers,
                snapshot,
                management,
                &command_id,
                &alias,
                &route,
                pending_catalog_discoveries,
            )
            .await;
        }
        Err(error) => match error.kind {
            ValidationFailureKind::Unauthorized | ValidationFailureKind::PermissionDenied => {
                // Definitive: wipe immediately, record terminally, nothing
                // else persists (R10 step 8).
                drop(secret);
                pending.remove(&command_id);
                let code = match error.kind {
                    ValidationFailureKind::Unauthorized => ERROR_CODE_UNAUTHORIZED,
                    _ => ERROR_CODE_PERMISSION_DENIED,
                };
                let failure = LoginReceiptFailure {
                    code: code.into(),
                    message: error.message.clone(),
                };
                if let Err(store_error) = store
                    .lifecycle_fail_login_receipt(command_id, failure)
                    .await
                {
                    respond_error(
                        &route,
                        ERROR_CODE_PROVIDER_ERROR,
                        &store_error.message,
                        true,
                    );
                    return;
                }
                respond_error(&route, code, &error.message, false);
            }
            ValidationFailureKind::Unavailable => {
                // Retryable: the COMMAND keeps the secret until TTL so the
                // same command retries without retyping; receipt stays
                // pending.
                pending.insert(
                    command_id,
                    PendingSecret {
                        secret,
                        claimed_at: Instant::now(),
                    },
                );
                respond_error(&route, ERROR_CODE_PROVIDER_ERROR, &error.message, true);
            }
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OAuthAddIdentity {
    provider: String,
    display_alias: String,
    physical_alias: String,
    auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OAuthImportIdentity {
    source: String,
    alias: String,
    provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate: Option<String>,
}

impl OAuthImportIdentity {
    fn canonical_json(&self) -> Result<String, HaiderError> {
        serde_json::to_string(self).map_err(|error| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("cannot encode OAuth import coordinates: {error}"),
                false,
            )
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OAuthReceiptIdentity {
    Import(OAuthImportIdentity),
    Add(OAuthAddIdentity),
}

impl OAuthReceiptIdentity {
    fn provider(&self) -> &str {
        match self {
            Self::Import(identity) => &identity.provider,
            Self::Add(identity) => &identity.provider,
        }
    }

    fn alias(&self) -> &str {
        match self {
            Self::Import(identity) => &identity.alias,
            Self::Add(identity) => identity
                .recovery_target
                .as_deref()
                .unwrap_or(&identity.physical_alias),
        }
    }
}

impl OAuthAddIdentity {
    fn canonical_json(&self) -> Result<String, HaiderError> {
        serde_json::to_string(self).map_err(|error| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("cannot encode OAuth account coordinates: {error}"),
                false,
            )
        })
    }
}

/// Durable OAuth add: receipt claim -> command stage -> vault bundle -> descriptor -> receipt.
///
/// The claimed bundle is command-owned before this function is entered.
/// Neither it nor the ready reference is ever serialized into SQLite.
#[allow(clippy::too_many_arguments)]
async fn handle_oauth_add(
    refresh_fences: &RefreshFenceRegistry,
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    source_registry: &Arc<StdMutex<CredentialSourceRegistry>>,
    source_snapshot: &AccountSourcesSnapshot,
    _profile_id: &str,
    reserved_aliases: &HashSet<String>,
    job: OAuthAddJob,
) {
    let OAuthAddJob {
        command_id,
        provider,
        display_alias,
        claim,
        route,
    } = job;
    let display_alias = match normalize_account_alias(&display_alias) {
        Ok(alias) => alias,
        Err(error) => {
            respond_error(&route, ERROR_CODE_INVALID_ARGUMENT, &error.message, false);
            return;
        }
    };
    let identity = OAuthAddIdentity {
        provider: provider.clone(),
        physical_alias: display_alias.clone(),
        display_alias,
        auth_method: "oauth".into(),
        recovery_target: None,
    };
    let requested_alias = CredentialAlias::new(identity.physical_alias.clone());
    let staging_alias = oauth_staging_alias(&command_id);
    let request_json = match identity.canonical_json() {
        Ok(json) => json,
        Err(error) => {
            respond_error(&route, ERROR_CODE_INVALID_ARGUMENT, &error.message, false);
            return;
        }
    };
    let request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    let receipt = store
        .lifecycle_account_add_claim_receipt(command_id.clone(), request_digest, request_json)
        .await;
    let resume = match receipt {
        Ok(AccountAddClaim::Committed(response)) => {
            if let Err(error) = delete_oauth_staging(Arc::clone(&vault), &staging_alias).await {
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                );
                return;
            }
            enqueue_catalog_discovery(
                &response.descriptor.provider,
                providers,
                pending_catalog_discoveries,
            );
            respond(
                &route,
                ResponseBody::AccountAdd {
                    descriptor: response.descriptor,
                },
            );
            return;
        }
        Ok(AccountAddClaim::Fresh) => false,
        Ok(AccountAddClaim::ResumePending) => true,
        Err(error) => {
            respond_error(
                &route,
                ERROR_CODE_INVALID_ARGUMENT,
                &error.message,
                error.retryable,
            );
            return;
        }
    };
    if reserved_aliases.contains(requested_alias.as_str()) {
        respond_error(
            &route,
            ERROR_CODE_BUSY,
            "account alias is reserved by pending removal cleanup",
            true,
        );
        return;
    }
    let target_published = if resume {
        let rows = match store.account_add_receipts().await {
            Ok(rows) => rows,
            Err(error) => {
                respond_management_error(&route, &error);
                return;
            }
        };
        rows.iter()
            .find(|row| row.command_id == command_id)
            .and_then(|row| serde_json::from_str::<OAuthAddIdentity>(&row.request_json).ok())
            .is_some_and(|identity| identity.recovery_target.is_some())
    } else {
        false
    };
    // A command-owned stage reaches the write boundary. Replay it below;
    // an existing requested row alone cannot prove this command completed.
    let has_staged_bundle = if resume {
        match resolve_optional_vault_secret(Arc::clone(&vault), &staging_alias).await {
            Ok(staged) => staged.is_some(),
            Err(error) => {
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                );
                return;
            }
        }
    } else {
        false
    };
    if resume && !target_published && !has_staged_bundle && accounts.get(&requested_alias).is_some()
    {
        if let Err(error) = promote_linked_alias_to_haider_oauth(
            source_registry,
            source_snapshot,
            accounts,
            &requested_alias,
        ) {
            respond_error(
                &route,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
            );
            return;
        }
        finalize_oauth_commit(
            store,
            accounts,
            snapshot,
            management,
            providers,
            pending_catalog_discoveries,
            &command_id,
            &requested_alias,
            &route,
            OAuthCommitResponse::Add,
            None,
        )
        .await;
        return;
    }
    let mut bundle = if resume && (!target_published || has_staged_bundle) {
        let stored = match resolve_optional_vault_secret(Arc::clone(&vault), &staging_alias).await {
            Ok(Some(stored)) => Some((stored, true)),
            Ok(None) => {
                match resolve_optional_vault_secret(Arc::clone(&vault), &requested_alias).await {
                    Ok(stored) => stored.map(|stored| (stored, false)),
                    Err(error) => {
                        respond_error(
                            &route,
                            ERROR_CODE_PROVIDER_ERROR,
                            &error.message,
                            error.retryable,
                        );
                        return;
                    }
                }
            }
            Err(error) => {
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    &error.message,
                    error.retryable,
                );
                return;
            }
        };
        let Some((stored, from_staging)) = stored else {
            respond_error(
                &route,
                haider_rpc::ERROR_CODE_OAUTH_FLOW_NOT_FOUND,
                "OAuth ready reference is unavailable; start a fresh browser flow",
                true,
            );
            return;
        };
        let encoded = if from_staging {
            oauth_stage_payload(stored.expose_secret())
        } else {
            stored.expose_secret()
        };
        match haider_accounts::OAuthTokenBundleV1::decode(encoded) {
            Ok(bundle) => bundle,
            Err(_) => {
                respond_error(
                    &route,
                    ERROR_CODE_UNAUTHORIZED,
                    "stored OAuth token bundle is invalid; restart sign-in",
                    false,
                );
                return;
            }
        }
    } else {
        let Some(claim) = claim else {
            respond_error(
                &route,
                haider_rpc::ERROR_CODE_OAUTH_FLOW_NOT_FOUND,
                "OAuth ready reference is unavailable; start a fresh browser flow",
                true,
            );
            return;
        };
        claim.bundle
    };
    if bundle.provider_id != identity.provider {
        respond_error(
            &route,
            ERROR_CODE_INVALID_ARGUMENT,
            "OAuth token provider does not match account.add provider",
            false,
        );
        return;
    }
    if identity.provider == ANTHROPIC_OAUTH_PROVIDER_NAME
        && upgrade_legacy_anthropic_identities(
            accounts,
            vault.as_ref(),
            refresh_fences,
            &ProductionLegacyAnthropicProfile,
            IdentityUpgradeScope::Live,
        )
        .await
    {
        refresh_resolver_snapshot(snapshot, accounts);
        let _ = publish_next_management_revision(store, snapshot, management, accounts).await;
    }
    if identity.provider == OPENAI_OAUTH_PROVIDER_NAME
        && upgrade_legacy_openai_identities(
            accounts,
            vault.as_ref(),
            refresh_fences,
            &linked_account_aliases(source_registry),
            IdentityUpgradeScope::Live,
        )
    {
        refresh_resolver_snapshot(snapshot, accounts);
        let _ = publish_next_management_revision(store, snapshot, management, accounts).await;
    }
    let mut alias =
        oauth_alias_for_identity(accounts, &identity.provider, &requested_alias, &bundle);
    if alias == requested_alias
        && identity.provider == ANTHROPIC_OAUTH_PROVIDER_NAME
        && let Some(matched) = match_unprobed_legacy_anthropic_row(
            accounts,
            vault.as_ref(),
            &ProductionLegacyAnthropicProfile,
            &requested_alias,
            &bundle,
        )
        .await
    {
        alias = matched;
    }
    if alias == requested_alias
        && relogin_is_different_account(accounts, &identity.provider, &requested_alias, &bundle)
    {
        // Re-login through X authenticated a provably different account that
        // no row holds yet. X (its label, token and pinned sessions) stays
        // untouched; the new account gets its own alias and becomes active.
        alias =
            match next_free_account_alias_excluding(accounts, &identity.provider, reserved_aliases)
            {
                Ok(alias) => alias,
                Err(error) => {
                    respond_management_error(&route, &error);
                    return;
                }
            };
    }
    if reserved_aliases.contains(alias.as_str()) {
        respond_error(
            &route,
            ERROR_CODE_BUSY,
            "matching account alias is reserved by pending removal cleanup",
            true,
        );
        return;
    }
    if let Err(error) = store
        .lifecycle_prepare_account_add_target(command_id.clone(), alias.as_str().to_owned())
        .await
    {
        respond_management_error(&route, &error);
        return;
    }
    let prior_secret = match resolve_optional_vault_secret(Arc::clone(&vault), &alias).await {
        Ok(secret) => secret,
        Err(error) => {
            respond_error(
                &route,
                ERROR_CODE_PROVIDER_ERROR,
                &error.message,
                error.retryable,
            );
            return;
        }
    };
    if accounts.get(&alias).is_some()
        && let Some(previous) = prior_secret.as_ref()
    {
        let previous = match haider_accounts::OAuthTokenBundleV1::decode(previous.expose_secret()) {
            Ok(previous) => previous,
            Err(error) => {
                respond_management_error(&route, &error);
                return;
            }
        };
        bundle.generation = match previous.generation.checked_add(1) {
            Some(next) => bundle.generation.max(next),
            None => {
                respond_error(
                    &route,
                    ERROR_CODE_PROVIDER_ERROR,
                    "OAuth token generation is exhausted",
                    false,
                );
                return;
            }
        };
    }
    if let Err(error) = put_oauth_staging(Arc::clone(&vault), &staging_alias, &bundle).await {
        respond_error(
            &route,
            ERROR_CODE_PROVIDER_ERROR,
            &error.message,
            error.retryable,
        );
        return;
    }
    let before = accounts.list().to_vec();
    let _credential_write = match refresh_fences.begin_credential_write(&alias) {
        Ok(guard) => guard,
        Err(error) => {
            respond_management_error(&route, &error);
            return;
        }
    };
    if let Err(error) = persist_oauth_bundle(
        accounts,
        Arc::clone(&vault),
        &identity.provider,
        &alias,
        &bundle,
        prior_secret,
        OAuthBundleIntake::Interactive,
    )
    .await
    {
        respond_error(
            &route,
            ERROR_CODE_PROVIDER_ERROR,
            &error.message,
            error.retryable,
        );
        return;
    }
    // The actor serializes refresh commits. Advance the fence before it can
    // process a stale refresh response from the old token lineage.
    refresh_fences.invalidate(&alias);
    if let Err(error) =
        promote_linked_alias_to_haider_oauth(source_registry, source_snapshot, accounts, &alias)
    {
        respond_error(
            &route,
            ERROR_CODE_PROVIDER_ERROR,
            &error.message,
            error.retryable,
        );
        return;
    }
    // The source rows are derived from descriptor status: republish them so
    // a dead row that was just re-logged no longer reads "revoked · relogin
    // required" until the next restart or source scan.
    if let Ok(registry) = source_registry.lock() {
        publish_source_snapshot(source_snapshot, &registry, accounts);
    }
    finish_catalog_account_mutation(
        store,
        &before,
        accounts,
        providers,
        pending_catalog_discoveries,
    )
    .await;
    finalize_oauth_commit(
        store,
        accounts,
        snapshot,
        management,
        providers,
        pending_catalog_discoveries,
        &command_id,
        &alias,
        &route,
        OAuthCommitResponse::Add,
        Some((Arc::clone(&vault), staging_alias)),
    )
    .await;
}

const ACCOUNT_ADD_RECEIPT_METHOD: &str = "account.add";

#[derive(Default)]
struct OAuthImportHealSink {
    result: StdMutex<Option<Result<CredentialDescriptor, HaiderError>>>,
}

impl OAuthImportHealSink {
    fn take(&self) -> Option<Result<CredentialDescriptor, HaiderError>> {
        self.result.lock().ok()?.take()
    }
}

impl FrameSink for OAuthImportHealSink {
    fn try_send(&self, frame: WireFrame) -> Result<(), crate::session_hub::FrameSendError> {
        let result = match frame {
            WireFrame::Response {
                body: ResponseBody::AccountOAuthImport { descriptor, .. },
                ..
            } => Ok(descriptor),
            WireFrame::Response {
                body:
                    ResponseBody::Error {
                        message, retryable, ..
                    },
                ..
            } => Err(HaiderError::new(
                ErrorCode::ProviderError,
                message,
                retryable,
            )),
            _ => Err(HaiderError::new(
                ErrorCode::Internal,
                "OAuth self-heal import returned an unexpected response",
                false,
            )),
        };
        let mut slot = self
            .result
            .lock()
            .map_err(|_| crate::session_hub::FrameSendError)?;
        *slot = Some(result);
        Ok(())
    }
}

fn fresh_oauth_heal_command_id() -> Result<String, HaiderError> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|_| {
        HaiderError::new(
            ErrorCode::Internal,
            "cannot mint an OAuth self-heal command id",
            true,
        )
    })?;
    Ok(format!("oauth-heal-{}", blake3::hash(&random).to_hex()))
}

#[allow(clippy::too_many_arguments)]
async fn handle_device_import(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    reserved_aliases: &HashSet<String>,
    refresh_fences: &RefreshFenceRegistry,
    linked_aliases: &HashSet<String>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
    job: DeviceImportJob,
) {
    let candidate_id = job.candidate.clone();
    let disabled = job.discovery_disabled;
    let candidate =
        match find_device_candidate(Arc::clone(&claude_native), disabled, candidate_id).await {
            Ok(candidate) => candidate,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        };
    let Some(candidate) = candidate else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                if crate::device_discovery::discovery_is_disabled(disabled) {
                    "device credential discovery is disabled"
                } else {
                    "device credential candidate is unavailable"
                },
                false,
            ),
        );
        return;
    };
    // Adoption ingests a credential Haider did not mint. While the debug
    // fake-OAuth hook fakes this provider it is refused first, with its own
    // typed reason, before any other eligibility check.
    if let Err(error) = crate::oauth::require_live_oauth_provider(&candidate.wire.provider) {
        respond_management_error(&job.route, &error);
        return;
    }
    let Some(source) = candidate.import_source else {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                candidate
                    .wire
                    .unsupported_reason
                    .unwrap_or_else(|| "device credential cannot be imported".to_owned()),
                false,
            ),
        );
        return;
    };
    let expected_source_fingerprint = candidate.content_fingerprint;
    // G4b (LV2): the gcloud candidate imports through the SHELL-OUT source,
    // not an OAuth bundle file — its own arm, before the bundle machinery.
    if source == crate::device_discovery::GCLOUD_IMPORT_SOURCE {
        handle_gcloud_import(
            store, accounts, vault, snapshot, management, providers, gcloud, job,
        )
        .await;
        return;
    }
    let receipt_candidate = Some(job.candidate.clone());
    handle_oauth_import(
        store,
        accounts,
        vault,
        snapshot,
        management,
        providers,
        pending_catalog_discoveries,
        reserved_aliases,
        refresh_fences,
        linked_aliases,
        OAuthImportJob {
            command_id: job.command_id,
            source: source.to_owned(),
            route: job.route,
        },
        None,
        OAuthCommitResponse::ImportDevice,
        receipt_candidate,
        expected_source_fingerprint,
        ClaudeNativeReadEvent::Ordinary,
        claude_native,
    )
    .await;
}

fn is_probe_account_alias(alias: &str) -> bool {
    if matches!(alias, "probefix" | "probefix-api") {
        return true;
    }
    if let Some(index) = alias.strip_prefix("probefix-api-") {
        return canonical_positive_decimal(index) && index != "1";
    }
    alias
        .strip_prefix("probe")
        .and_then(|suffix| suffix.strip_suffix("-api"))
        .is_some_and(canonical_positive_decimal)
}

fn canonical_positive_decimal(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(|first| matches!(first, b'1'..=b'9'))
        && value.as_bytes()[1..].iter().all(u8::is_ascii_digit)
}

async fn discover_candidates(
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
    discovery_disabled: bool,
    event: ClaudeNativeReadEvent,
) -> Result<Vec<crate::device_discovery::DeviceCandidate>, HaiderError> {
    discover_candidates_with_deadline(
        claude_native,
        discovery_disabled,
        event,
        DEVICE_DISCOVERY_WORKER_TIMEOUT,
    )
    .await
}

async fn discover_candidates_with_deadline(
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
    discovery_disabled: bool,
    event: ClaudeNativeReadEvent,
    deadline: Duration,
) -> Result<Vec<crate::device_discovery::DeviceCandidate>, HaiderError> {
    let native_for_discovery = Arc::clone(&claude_native);
    let worker = tokio::task::spawn_blocking(move || {
        crate::device_discovery::discover_device_candidates_with_native_event(
            discovery_disabled,
            native_for_discovery.as_ref(),
            event,
        )
    });
    // Discovery is metadata-only. Import is exclusively the explicit,
    // Control-authorized account.import_device/account.oauth_import door.
    await_device_discovery_worker(worker, deadline).await
}

async fn find_device_candidate(
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
    discovery_disabled: bool,
    candidate_id: String,
) -> Result<Option<crate::device_discovery::DeviceCandidate>, HaiderError> {
    let worker = tokio::task::spawn_blocking(move || {
        crate::device_discovery::candidate_by_id_with_native(
            discovery_disabled,
            &candidate_id,
            claude_native.as_ref(),
        )
    });
    await_device_discovery_worker(worker, DEVICE_DISCOVERY_WORKER_TIMEOUT).await
}

async fn await_device_discovery_worker<T: Send + 'static>(
    worker: tokio::task::JoinHandle<T>,
    deadline: Duration,
) -> Result<T, HaiderError> {
    match tokio::time::timeout(deadline, worker).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(_)) => Err(device_discovery_worker_error("worker was lost")),
        Err(_) => Err(device_discovery_worker_error("deadline elapsed")),
    }
}

fn device_discovery_worker_error(reason: &str) -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        format!("device credential discovery unavailable: {reason}"),
        true,
    )
}

/// Imports (or refreshes) the vertex gcloud credential (G4b, LV2): run the
/// mockable shell-out, vault the token under the fixed `vertex-gcloud`
/// alias, and upsert the descriptor. DELIBERATELY receipt-free: re-import
/// IS refresh (each run mints a fresh short-lived token), so replaying the
/// command after a crash or retry is idempotent by construction, and no
/// receipt may carry a secret anyway — the vault file is the durable truth
/// (the transcription-secret precedent).
#[allow(clippy::too_many_arguments)]
async fn handle_gcloud_import(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
    job: DeviceImportJob,
) {
    match refresh_gcloud_account(
        store, accounts, vault, snapshot, management, providers, gcloud,
    )
    .await
    {
        Ok((descriptor, revision)) => respond(
            &job.route,
            ResponseBody::AccountImportDevice {
                descriptor,
                revision,
            },
        ),
        Err(error) => respond_management_error(&job.route, &error),
    }
}

/// Shared intake for explicit import and automatic refresh. Source identity is
/// read alongside the token; no broker may replace vault material on its own.
#[allow(clippy::too_many_arguments)]
async fn refresh_gcloud_account(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    gcloud: Arc<dyn crate::gcloud::GcloudAccessTokenSource>,
) -> Result<(CredentialDescriptor, u64), HaiderError> {
    if crate::android_policy::enabled() {
        return Err(crate::android_policy::denied());
    }
    let provider = haider_provider::VERTEX_PROVIDER_NAME;
    let alias = CredentialAlias::new(crate::gcloud::VERTEX_GCLOUD_ALIAS);
    // The fixed gcloud account name cannot replace another sign-in kind.
    if accounts
        .get(&alias)
        .is_some_and(|row| !crate::gcloud::is_gcloud_refresh_descriptor(row))
    {
        return Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            "account import cannot replace an account for another provider or sign-in method",
            false,
        ));
    }
    let (token, account_id) = tokio::task::spawn_blocking(move || {
        let before = gcloud.active_account_id()?;
        let token = gcloud.print_access_token()?;
        let account_id = gcloud.active_account_id()?;
        if before != account_id {
            return Err(crate::gcloud::gcloud_error(
                "account changed during import; retry the account import",
            ));
        }
        Ok::<_, HaiderError>((token, account_id))
    })
    .await
    .map_err(|_| crate::gcloud::gcloud_error("import worker was lost"))??;
    let previous_active = active_catalog_cache_key(provider, accounts, providers);
    let prior_identity = accounts
        .get(&alias)
        .and_then(|d| d.account_identity.as_ref());
    let same_identity = match (&account_id, prior_identity) {
        (Some(current), Some(previous)) => previous.account_id.as_ref() == Some(current),
        (None, Some(_)) => accounts
            .get(&alias)
            .and_then(|row| row.credential_digest.as_deref())
            .is_some_and(|digest| digest == blake3::hash(&token).to_hex().as_str()),
        _ => false,
    };
    let mut identity = api_key_identity(provider, &token);
    identity.account_id = account_id;
    if same_identity {
        if let Some(previous) = prior_identity {
            identity.captured_at = previous.captured_at;
            identity.account_id = previous.account_id.clone();
        }
    } else {
        advance_api_key_intake_epoch(&mut identity, prior_identity);
    }
    let mut proposed = accounts
        .get(&alias)
        .cloned()
        .unwrap_or(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: alias.clone(),
            provider: provider.into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "gcloud access token (auto-refresh)".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        });
    if !same_identity {
        proposed.credential_digest = Some(blake3::hash(&token).to_hex().to_string());
    }
    proposed.account_identity = Some(identity.clone());
    proposed.status = CredentialStatus::Ok;
    if same_identity {
        accounts.prepare_confirmed_intake(&proposed)?;
    } else {
        accounts.prepare_replacement(&proposed)?;
    }
    let vault_for_write = vault.clone();
    let alias_for_write = alias.clone();
    tokio::task::spawn_blocking(move || vault_for_write.lifecycle_put(&alias_for_write, &token))
        .await
        .map_err(|_| crate::gcloud::gcloud_error("vault worker was lost"))??;
    if accounts.get(&alias).is_some() {
        if same_identity {
            accounts.lifecycle_set_status(&alias, CredentialStatus::Ok)?;
            accounts.lifecycle_set_identity(&alias, Some(identity))?;
        } else {
            accounts.lifecycle_replace(proposed)?;
        }
    } else {
        accounts.lifecycle_add(proposed)?;
    }
    clear_catalog_if_active_identity_changed(provider, previous_active, accounts, providers);
    // Completion retries pruning and refuses if that durable work fails.
    let revision = store.lifecycle_advance_management_revision().await?;
    refresh_resolver_snapshot(snapshot, accounts);
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    lifecycle::complete_command(store, management, accounts, providers).await?;
    let descriptor = accounts
        .get(&alias)
        .cloned()
        .ok_or_else(lifecycle::pending_error)?;
    Ok((descriptor, revision))
}

#[allow(clippy::too_many_arguments)]
async fn handle_oauth_import_heal(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    reserved_aliases: &HashSet<String>,
    refresh_fences: &RefreshFenceRegistry,
    linked_aliases: &HashSet<String>,
    descriptor: &CredentialDescriptor,
    expected: &OAuthRefreshFence,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
) -> Result<OAuthImportHealResult, HaiderError> {
    if refresh_fences.current(&descriptor.alias) != expected.fence_epoch
        || !accounts
            .get(&descriptor.alias)
            .is_some_and(|current| same_credential_identity(current, descriptor))
    {
        return Ok(OAuthImportHealResult::NotImported);
    }
    let receipts = store.account_add_receipts().await?;
    let latest = latest_oauth_receipt_identities(&receipts)?;
    let Some((_, OAuthReceiptIdentity::Import(identity))) = latest.get(descriptor.alias.as_str())
    else {
        return Ok(OAuthImportHealResult::NotImported);
    };
    if identity.provider != descriptor.provider {
        return Ok(OAuthImportHealResult::NotImported);
    }
    // Preserve import provenance: an error must stop healing/refresh rather
    // than returning NotImported and authorizing refresh of a source-owned token.
    crate::oauth::require_credential_import_available()?;
    let spec = oauth_import_source_spec(&identity.source)?;
    if spec.provider != descriptor.provider {
        return Ok(OAuthImportHealResult::NotImported);
    }
    // Heal re-reads the import source and may fall back to refresh: an error
    // (not NotImported) so neither happens while the debug fake-OAuth hook
    // fakes this provider.
    crate::oauth::require_live_oauth_provider(spec.provider)?;
    let source = identity.source.clone();
    let vault_for_read = Arc::clone(&vault);
    let alias_for_read = descriptor.alias.clone();
    let current = tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read))
        .await
        .map_err(|_| {
            HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
        })??;
    let current = haider_accounts::OAuthTokenBundleV1::decode(current.expose_secret())?;
    if current.provider_id != descriptor.provider
        || current.issuer != expected.issuer
        || current.audience != expected.audience
        || current.resource != expected.resource
        || current.identity.subject_hash != expected.subject_hash
        || current.identity.display_identity != descriptor.identity
    {
        return Ok(OAuthImportHealResult::NotImported);
    }
    let linked_native_owner = is_claude_native_owner_identity(&current.identity.display_identity);
    if current.generation != expected.generation {
        // The receipt has already proved this physical alias is a Codex
        // import. A contender may have read generation N before another
        // daemon durably committed N+1, then reached this actor only after
        // that commit. Preserve import provenance so the contender enters
        // the serialized refresh path: its under-lease re-read adopts N+1
        // instead of attempting a conservative refresh with stale N.
        if source == "claude-code"
            && descriptor.provider == ANTHROPIC_OAUTH_PROVIDER_NAME
            && linked_native_owner
        {
            let native_for_read = Arc::clone(&claude_native);
            let read = tokio::task::spawn_blocking(move || {
                native_for_read.read(ClaudeNativeReadEvent::Ordinary)
            })
            .await
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "Claude Code credential-store worker failed",
                    true,
                )
            })?;
            return match read {
                Ok(_) => Ok(OAuthImportHealResult::LiveOwnerStore { source }),
                Err(failure) => {
                    if unix_ms_after(Duration::ZERO) >= current.expires_at_unix_ms {
                        persist_native_store_attention(
                            store,
                            accounts,
                            snapshot,
                            management,
                            &descriptor.alias,
                            failure,
                        )
                        .await?;
                    }
                    Ok(OAuthImportHealResult::LiveOwnerUnavailable { failure })
                }
            };
        }
        return Ok(OAuthImportHealResult::RefreshFallback { source });
    }
    let Some(generation) = current.generation.checked_add(1) else {
        return Err(HaiderError::new(
            ErrorCode::ProviderError,
            "OAuth token generation is exhausted",
            false,
        ));
    };
    let source_for_read = source.clone();
    let native_for_read = Arc::clone(&claude_native);
    let imported =
        if source == "claude-code" && descriptor.provider == ANTHROPIC_OAUTH_PROVIDER_NAME {
            match tokio::task::spawn_blocking(move || {
                load_claude_native_import_material(
                    generation,
                    native_for_read.as_ref(),
                    ClaudeNativeReadEvent::Ordinary,
                )
            })
            .await
            {
                Ok(Ok(imported)) => imported,
                // A present but malformed/invalid owner store is still owner
                // controlled. Returning the parse error is fail-closed: the
                // snapshotted rotating refresh token remains untouched.
                Ok(Err(ClaudeNativeImportError::Invalid(error))) => return Err(error),
                Err(_) => {
                    return Err(HaiderError::new(
                        ErrorCode::ProviderError,
                        "Claude Code credential-store worker failed",
                        true,
                    ));
                }
                Ok(Err(ClaudeNativeImportError::Access(failure))) if linked_native_owner => {
                    if unix_ms_after(Duration::ZERO) >= current.expires_at_unix_ms {
                        persist_native_store_attention(
                            store,
                            accounts,
                            snapshot,
                            management,
                            &descriptor.alias,
                            failure,
                        )
                        .await?;
                    }
                    return Ok(OAuthImportHealResult::LiveOwnerUnavailable { failure });
                }
                Ok(Err(ClaudeNativeImportError::Access(_))) => {
                    let native_for_fallback = Arc::clone(&claude_native);
                    match tokio::task::spawn_blocking(move || {
                        load_oauth_import_material_with_native(
                            &source_for_read,
                            generation,
                            native_for_fallback.as_ref(),
                            ClaudeNativeReadEvent::Ordinary,
                        )
                    })
                    .await
                    {
                        Ok(Ok(imported)) => imported,
                        Ok(Err(_)) | Err(_) => {
                            return Ok(OAuthImportHealResult::RefreshFallback { source });
                        }
                    }
                }
            }
        } else {
            match tokio::task::spawn_blocking(move || {
                load_oauth_import_material_with_native(
                    &source_for_read,
                    generation,
                    native_for_read.as_ref(),
                    ClaudeNativeReadEvent::Ordinary,
                )
            })
            .await
            {
                Ok(Ok(imported)) => imported,
                Ok(Err(_)) | Err(_) => {
                    return Ok(OAuthImportHealResult::RefreshFallback { source });
                }
            }
        };
    // The source now holds a provably different account (another member of
    // the same workspace signed in to that CLI). Healing would hand this
    // alias the other account's token; refresh with its own lineage instead.
    if descriptor
        .principal()
        .zip(AccountPrincipal::new(
            &descriptor.provider,
            imported.bundle.account_identity.as_ref(),
        ))
        .is_some_and(|(current, incoming)| current.provably_different_account(incoming))
    {
        return Ok(OAuthImportHealResult::RefreshFallback { source });
    }
    let live_owner = imported.claude_native_owner;
    if same_oauth_import(&current, &imported.bundle)
        && !matches!(descriptor.status, CredentialStatus::NeedsAttention { .. })
    {
        if live_owner {
            // A successful owner read always refreshes Haider's degraded-path
            // snapshot, even when token bytes are unchanged. Keep the current
            // generation because no descriptor/revision mutation occurred.
            let mut bundle = imported.bundle;
            bundle.generation = current.generation;
            let encoded = bundle.encode()?;
            let vault_for_put = Arc::clone(&vault);
            let alias_for_put = descriptor.alias.clone();
            accounts.prepare_identity_refresh(descriptor)?;
            tokio::task::spawn_blocking(move || {
                vault_for_put.lifecycle_put(&alias_for_put, &encoded)
            })
            .await
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "Claude snapshot persistence worker failed",
                    true,
                )
            })??;
        }
        return Ok(if live_owner {
            OAuthImportHealResult::LiveOwnerStore { source }
        } else {
            OAuthImportHealResult::RefreshFallback { source }
        });
    }
    let source_access_fingerprint = *blake3::hash(imported.bundle.access_token()).as_bytes();
    if !live_owner
        && (current.import_source_access_fingerprint() == Some(source_access_fingerprint)
            || (current.import_source_access_fingerprint().is_none() && current.generation > 1))
    {
        // The external CLI may still hold the exact source generation Haider
        // imported before its own broker refresh rotated the shared token.
        // Never "heal" by writing that spent predecessor back over the
        // durable successor. Historical generation>1 bundles without the C2
        // fingerprint are directionally ambiguous, so they also fail safe to
        // the serialized refresh path instead of risking rollback.
        return Ok(OAuthImportHealResult::RefreshFallback { source });
    }
    let mut committed = OAuthRefreshFence {
        fence_epoch: expected.fence_epoch,
        generation: imported.bundle.generation,
        issuer: imported.bundle.issuer.clone(),
        audience: imported.bundle.audience.clone(),
        resource: imported.bundle.resource.clone(),
        subject_hash: imported.bundle.identity.subject_hash.clone(),
    };
    let command_id = fresh_oauth_heal_command_id()?;
    let sink = Arc::new(OAuthImportHealSink::default());
    let route_sink: Arc<dyn FrameSink> = sink.clone();
    handle_oauth_import(
        store,
        accounts,
        vault,
        snapshot,
        management,
        providers,
        pending_catalog_discoveries,
        reserved_aliases,
        refresh_fences,
        linked_aliases,
        OAuthImportJob {
            command_id: command_id.clone(),
            source: source.clone(),
            route: LoginRoute {
                request_id: RequestId::new(command_id),
                sink: route_sink,
            },
        },
        Some(imported),
        OAuthCommitResponse::ImportLegacy,
        None,
        None,
        ClaudeNativeReadEvent::Ordinary,
        claude_native,
    )
    .await;
    let committed_descriptor = sink.take().ok_or_else(|| {
        HaiderError::new(
            ErrorCode::Internal,
            "OAuth self-heal import lost its completion",
            false,
        )
    })??;
    if committed_descriptor.alias != descriptor.alias
        || committed_descriptor.provider != spec.provider
    {
        return Err(HaiderError::new(
            ErrorCode::Internal,
            "OAuth self-heal import committed an unexpected account",
            false,
        ));
    }
    committed.fence_epoch = refresh_fences.current(&committed_descriptor.alias);
    Ok(OAuthImportHealResult::Committed {
        expected: committed,
    })
}

fn native_attention_reason(failure: ClaudeNativeCredentialFailure) -> CredentialAttentionReason {
    match failure {
        ClaudeNativeCredentialFailure::Denied => CredentialAttentionReason::KeychainDenied,
        ClaudeNativeCredentialFailure::Locked => CredentialAttentionReason::KeychainLocked,
        ClaudeNativeCredentialFailure::Missing => CredentialAttentionReason::KeychainMissing,
        ClaudeNativeCredentialFailure::Unavailable => {
            CredentialAttentionReason::KeychainUnavailable
        }
        ClaudeNativeCredentialFailure::TimedOut => CredentialAttentionReason::KeychainUnavailable,
    }
}

async fn persist_native_store_attention(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    alias: &CredentialAlias,
    failure: ClaudeNativeCredentialFailure,
) -> Result<(), HaiderError> {
    let status = CredentialStatus::NeedsAttention {
        reason: native_attention_reason(failure),
    };
    if accounts
        .get(alias)
        .is_some_and(|descriptor| descriptor.status == status)
    {
        return Ok(());
    }
    accounts.lifecycle_set_status(alias, status)?;
    refresh_resolver_snapshot(snapshot, accounts);
    publish_next_management_revision(store, snapshot, management, accounts)
        .await
        .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn handle_oauth_import(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    reserved_aliases: &HashSet<String>,
    refresh_fences: &RefreshFenceRegistry,
    linked_aliases: &HashSet<String>,
    job: OAuthImportJob,
    preloaded_material: Option<OAuthImportMaterial>,
    response_kind: OAuthCommitResponse,
    receipt_candidate: Option<String>,
    expected_source_fingerprint: Option<[u8; 32]>,
    native_read_event: ClaudeNativeReadEvent,
    claude_native: Arc<dyn ClaudeNativeCredentialStore>,
) {
    let spec = match oauth_import_source_spec(&job.source) {
        Ok(spec) => spec,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let mut alias = match select_oauth_import_alias(
        store,
        accounts,
        &job.command_id,
        spec.source,
        spec.provider,
        spec.default_alias,
    )
    .await
    {
        Ok(alias) => alias,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let identity = OAuthImportIdentity {
        source: spec.source.to_owned(),
        alias: alias.as_str().to_owned(),
        provider: spec.provider.to_owned(),
        candidate: receipt_candidate.clone(),
    };
    let mut request_json = match identity.canonical_json() {
        Ok(json) => json,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let mut request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
    match store
        .management_receipt_preflight::<AccountAddReceiptResponse>(
            job.command_id.clone(),
            ACCOUNT_ADD_RECEIPT_METHOD.to_owned(),
            request_digest.clone(),
            request_json.clone(),
        )
        .await
    {
        Ok(Some(ManagementClaim::Committed { response, revision })) => {
            enqueue_catalog_discovery(
                &response.descriptor.provider,
                providers,
                pending_catalog_discoveries,
            );
            respond(
                &job.route,
                oauth_import_response(response_kind, response.descriptor, revision),
            );
            return;
        }
        Ok(Some(ManagementClaim::ResumePending { .. })) | Ok(None) => {}
        Ok(Some(ManagementClaim::Fresh)) => unreachable!("preflight never returns Fresh"),
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    }
    if let Err(error) = oauth_import_alias_available(store, reserved_aliases, &alias).await {
        respond_management_error(&job.route, &error);
        return;
    }
    // A pre-repair OpenAI row keyed on the shared workspace alone is not
    // provably another member; recover its user subject first (offline, from
    // its own vaulted ID token) so the retarget below can tell members apart.
    if spec.provider == OPENAI_OAUTH_PROVIDER_NAME
        && upgrade_legacy_openai_identities(
            accounts,
            vault.as_ref(),
            refresh_fences,
            linked_aliases,
            IdentityUpgradeScope::Live,
        )
    {
        refresh_resolver_snapshot(snapshot, accounts);
        let _ = publish_next_management_revision(store, snapshot, management, accounts).await;
    }
    let OAuthImportTarget {
        mut replacing,
        mut prior_secret,
        mut prior_bundle,
        generation,
    } = match prepare_oauth_import_target(accounts, &vault, spec.provider, &alias).await {
        Ok(target) => target,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let source = spec.source.to_owned();
    let mut imported = match preloaded_material {
        Some(imported) if imported.bundle.generation == generation => imported,
        Some(_) => {
            respond_management_error(
                &job.route,
                &HaiderError::new(
                    ErrorCode::ProviderError,
                    "OAuth import generation changed before commit",
                    true,
                ),
            );
            return;
        }
        None => {
            let claude_native = Arc::clone(&claude_native);
            match tokio::task::spawn_blocking(move || {
                load_oauth_import_material_with_native(
                    &source,
                    generation,
                    claude_native.as_ref(),
                    native_read_event,
                )
            })
            .await
            {
                Ok(Ok(material)) => material,
                Ok(Err(error)) => {
                    respond_management_error(&job.route, &error);
                    return;
                }
                Err(_) => {
                    respond_management_error(
                        &job.route,
                        &HaiderError::new(
                            ErrorCode::ProviderError,
                            "OAuth import file worker failed",
                            true,
                        ),
                    );
                    return;
                }
            }
        }
    };
    if imported.bundle.provider_id != spec.provider {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                "OAuth import source resolved to the wrong provider",
                false,
            ),
        );
        return;
    }
    if !confirmed_source_matches(expected_source_fingerprint, imported.source_fingerprint) {
        respond_management_error(
            &job.route,
            &HaiderError::new(
                ErrorCode::InvalidArgument,
                "device credential changed after confirmation; review it and confirm import again",
                false,
            ),
        );
        return;
    }
    // Retarget before the receipt claim, so the committed receipt names the
    // alias actually written: import provenance (heal, refresh ownership)
    // follows that alias.
    if let Some(target) = oauth_import_retarget(
        accounts,
        spec.provider,
        &alias,
        replacing.as_ref(),
        &imported.bundle,
    ) {
        if let Err(error) = oauth_import_alias_available(store, reserved_aliases, &target).await {
            respond_management_error(&job.route, &error);
            return;
        }
        let retargeted =
            match prepare_oauth_import_target(accounts, &vault, spec.provider, &target).await {
                Ok(retargeted) => retargeted,
                Err(error) => {
                    respond_management_error(&job.route, &error);
                    return;
                }
            };
        let identity = OAuthImportIdentity {
            source: spec.source.to_owned(),
            alias: target.as_str().to_owned(),
            provider: spec.provider.to_owned(),
            candidate: receipt_candidate,
        };
        request_json = match identity.canonical_json() {
            Ok(json) => json,
            Err(error) => {
                respond_management_error(&job.route, &error);
                return;
            }
        };
        request_digest = blake3::hash(request_json.as_bytes()).to_hex().to_string();
        imported.bundle.generation = retargeted.generation;
        replacing = retargeted.replacing;
        prior_secret = retargeted.prior_secret;
        prior_bundle = retargeted.prior_bundle;
        alias = target;
    }
    let resume = match store
        .lifecycle_account_add_claim_receipt(job.command_id.clone(), request_digest, request_json)
        .await
    {
        Ok(AccountAddClaim::Fresh) => false,
        Ok(AccountAddClaim::ResumePending) => true,
        Ok(AccountAddClaim::Committed(response)) => {
            let revision = match store.account_add_receipts().await.ok().and_then(|rows| {
                rows.into_iter()
                    .find(|row| row.command_id == job.command_id)
                    .and_then(|row| row.final_revision)
            }) {
                Some(revision) => revision,
                None => {
                    respond_management_error(
                        &job.route,
                        &HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            "committed OAuth import receipt has no revision",
                            false,
                        ),
                    );
                    return;
                }
            };
            enqueue_catalog_discovery(
                &response.descriptor.provider,
                providers,
                pending_catalog_discoveries,
            );
            respond(
                &job.route,
                oauth_import_response(response_kind, response.descriptor, revision),
            );
            return;
        }
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    let imported_source_digest = blake3::Hash::from_bytes(imported.source_fingerprint)
        .to_hex()
        .to_string();
    if resume
        && let Some(prior) = prior_bundle.as_ref()
        && same_oauth_import(prior, &imported.bundle)
        && replacing
            .as_ref()
            .and_then(|row| row.credential_digest.as_deref())
            == Some(imported_source_digest.as_str())
    {
        let before = accounts.list().to_vec();
        let mut descriptor = oauth_descriptor_for(
            spec.provider,
            &alias,
            prior,
            replacing
                .as_ref()
                .is_some_and(|descriptor| descriptor.active)
                || accounts.active_for_provider(spec.provider).is_none(),
        );
        descriptor.credential_digest = Some(
            replacing
                .as_ref()
                .and_then(|previous| previous.credential_digest.clone())
                .unwrap_or(imported_source_digest),
        );
        let committed = if replacing.is_some() {
            accounts.lifecycle_replace(descriptor)
        } else {
            accounts.lifecycle_add(descriptor)
        };
        if let Err(error) = committed {
            respond_management_error(&job.route, &error);
            return;
        }
        finish_catalog_account_mutation(
            store,
            &before,
            accounts,
            providers,
            pending_catalog_discoveries,
        )
        .await;
        finalize_oauth_commit(
            store,
            accounts,
            snapshot,
            management,
            providers,
            pending_catalog_discoveries,
            &job.command_id,
            &alias,
            &job.route,
            response_kind,
            None,
        )
        .await;
        return;
    }
    let before = accounts.list().to_vec();
    if replacing.is_some() {
        refresh_fences.invalidate(&alias);
    }
    if let Err(error) =
        refresh_fences.bind_legacy_api_key(accounts.get(&alias), prior_secret.as_ref())
    {
        respond_management_error(&job.route, &error);
        return;
    }
    let _credential_write = match refresh_fences.begin_credential_write(&alias) {
        Ok(guard) => guard,
        Err(error) => {
            respond_management_error(&job.route, &error);
            return;
        }
    };
    if let Err(error) = persist_oauth_import_material(
        accounts,
        Arc::clone(&vault),
        spec.provider,
        &alias,
        imported,
        prior_secret,
    )
    .await
    {
        respond_management_error(&job.route, &error);
        return;
    }
    finish_catalog_account_mutation(
        store,
        &before,
        accounts,
        providers,
        pending_catalog_discoveries,
    )
    .await;
    finalize_oauth_commit(
        store,
        accounts,
        snapshot,
        management,
        providers,
        pending_catalog_discoveries,
        &job.command_id,
        &alias,
        &job.route,
        response_kind,
        None,
    )
    .await;
}

/// An import may not write an alias that pending removal cleanup or a
/// durable in-flight login has reserved.
async fn oauth_import_alias_available(
    store: &SqliteStoreHandle,
    reserved_aliases: &HashSet<String>,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    if reserved_aliases.contains(alias.as_str()) {
        return Err(HaiderError::new(
            ErrorCode::Busy,
            "account alias is reserved by pending removal cleanup",
            true,
        ));
    }
    if alias_has_pending_login_reservation(store, alias).await? {
        return Err(HaiderError::new(
            ErrorCode::Busy,
            "account alias is reserved by a pending login",
            true,
        ));
    }
    Ok(())
}

/// The alias an import will write and what it replaces there.
struct OAuthImportTarget {
    replacing: Option<CredentialDescriptor>,
    prior_secret: Option<SecretHandle>,
    prior_bundle: Option<haider_accounts::OAuthTokenBundleV1>,
    generation: u64,
}

async fn prepare_oauth_import_target(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    vault: &Arc<dyn Vault>,
    provider: &str,
    alias: &CredentialAlias,
) -> Result<OAuthImportTarget, HaiderError> {
    let replacing = accounts.get(alias).cloned();
    if replacing.as_ref().is_some_and(|descriptor| {
        descriptor.provider != provider || descriptor.auth_method != AuthMethod::OAuth
    }) {
        return Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            format!("credential alias `{alias}` is not a replaceable `{provider}` OAuth account"),
            false,
        ));
    }
    let prior_secret = if replacing.is_some() {
        let vault_for_read = Arc::clone(vault);
        let alias_for_read = alias.clone();
        match tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read)).await {
            Ok(Ok(stored)) => Some(stored),
            // The descriptor row exists but its secret is GONE (a
            // Keychain→file-vault upgrade, W5f-4; or a torn write). Re-import
            // is exactly the recovery: proceed as if fresh — no prior bundle
            // to increment a generation from, and the new secret restores the
            // account. Any OTHER vault fault is real and still fails.
            Ok(Err(error)) if error.code == ErrorCode::CredentialMissing => None,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "OAuth vault worker failed",
                    true,
                ));
            }
        }
    } else {
        None
    };
    let prior_bundle = match prior_secret.as_ref() {
        Some(stored) => match haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()) {
            Ok(bundle) if bundle.provider_id == provider => Some(bundle),
            _ => {
                return Err(HaiderError::new(
                    ErrorCode::Unauthorized,
                    "stored OAuth token bundle is invalid; remove the account and import again",
                    false,
                ));
            }
        },
        None => None,
    };
    let generation = match prior_bundle.as_ref() {
        Some(bundle) => bundle.generation.checked_add(1).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::ProviderError,
                "OAuth token generation is exhausted",
                false,
            )
        })?,
        None => 1,
    };
    Ok(OAuthImportTarget {
        replacing,
        prior_secret,
        prior_bundle,
        generation,
    })
}

/// An import is source-bound: it normally rewrites the alias of that source's
/// previous import. When the source now holds a *provably different* account
/// (e.g. another member of the same ChatGPT workspace signed in to the Codex
/// CLI), that alias must not be overwritten. The import goes to the row that
/// already holds the incoming account, or to a fresh alias. Returns `None`
/// when the selected alias is the right target.
fn oauth_import_retarget(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    provider: &str,
    alias: &CredentialAlias,
    replacing: Option<&CredentialDescriptor>,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> Option<CredentialAlias> {
    let incoming = AccountPrincipal::new(provider, bundle.account_identity.as_ref())?;
    let current = replacing?.principal()?;
    if !current.provably_different_account(incoming) {
        return None;
    }
    let matched = oauth_alias_for_identity(accounts, provider, alias, bundle);
    if matched != *alias {
        return Some(matched);
    }
    next_free_account_alias(accounts, alias.as_str()).ok()
}

/// Interactive re-login counterpart of [`oauth_import_retarget`]: the
/// requested alias exists and holds a stable account coordinate that the
/// incoming grant provably does not share. Rows without a stable coordinate
/// (Kimi, Antigravity, unverified Claude rows, workspace-only OpenAI rows)
/// are never provably different, so their re-login still updates in place.
fn relogin_is_different_account(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    provider: &str,
    requested_alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> bool {
    let Some(incoming) = AccountPrincipal::new(provider, bundle.account_identity.as_ref()) else {
        return false;
    };
    accounts
        .get(requested_alias)
        .and_then(CredentialDescriptor::principal)
        .is_some_and(|current| current.provably_different_account(incoming))
}

/// A Claude row with an unverified identity whose live-scope upgrade was
/// skipped (it is `Expired`/`Revoked`, e.g. the refresh that would have
/// healed it failed) may still hold an unexpired access token. Probe that
/// row's OWN token read-only; when it names the incoming account, the login
/// is routed into that row, which the ordinary re-login write then upgrades
/// (generation bump + fence advance, so a racing refresh commits stale).
/// Rows whose token is also dead cannot be identified; they are re-logged
/// in place through their alias instead (TUI dead-row action).
async fn match_unprobed_legacy_anthropic_row(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    profile: &dyn LegacyAnthropicProfileSource,
    requested_alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> Option<CredentialAlias> {
    let incoming = AccountPrincipal::new(
        ANTHROPIC_OAUTH_PROVIDER_NAME,
        bundle.account_identity.as_ref(),
    )?;
    // Only a verified incoming identity can be matched to another row.
    incoming.stable_account_id()?;
    let probes = accounts
        .list()
        .iter()
        .filter(|row| {
            row.alias != *requested_alias
                && row.provider == ANTHROPIC_OAUTH_PROVIDER_NAME
                && row.auth_method == AuthMethod::OAuth
                && !identity_upgrade_permitted(row, IdentityUpgradeScope::Live)
                && row
                    .principal()
                    .is_some_and(AccountPrincipal::identity_unverified)
        })
        .filter_map(|row| {
            legacy_anthropic_access_token(vault, &row.alias).map(|token| (row.alias.clone(), token))
        })
        .collect::<Vec<_>>();
    let identities =
        futures_util::future::join_all(probes.iter().map(|(alias, token)| async move {
            let identity = tokio::time::timeout(
                LEGACY_PROFILE_PROBE_BUDGET,
                profile.identity(&token.0, &token.1),
            )
            .await
            .ok()
            .flatten();
            (alias.clone(), identity)
        }))
        .await;
    let mut matches = identities.into_iter().filter_map(|(alias, identity)| {
        let identity = identity?;
        AccountPrincipal::new(ANTHROPIC_OAUTH_PROVIDER_NAME, Some(&identity))
            .is_some_and(|probed| probed.same_account(incoming))
            .then_some(alias)
    });
    let first = matches.next()?;
    // Several dead rows of one account: leave them for explicit removal.
    matches.next().is_none().then_some(first)
}

/// `base`, else the first free `base-N` (N ≥ 2).
fn next_free_account_alias(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    base: &str,
) -> Result<CredentialAlias, HaiderError> {
    next_free_account_alias_excluding(accounts, base, &HashSet::new())
}

/// [`next_free_account_alias`] that also skips aliases reserved by pending
/// removal cleanup.
fn next_free_account_alias_excluding(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    base: &str,
    reserved: &HashSet<String>,
) -> Result<CredentialAlias, HaiderError> {
    let mut candidate = base.to_owned();
    let mut suffix = 1_u32;
    while reserved.contains(&candidate)
        || accounts
            .list()
            .iter()
            .any(|descriptor| descriptor.alias.as_str() == candidate)
    {
        suffix = suffix.checked_add(1).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                "OAuth import alias suffix space is exhausted",
                false,
            )
        })?;
        candidate = format!("{base}-{suffix}");
    }
    Ok(CredentialAlias::new(candidate))
}

fn confirmed_source_matches(expected: Option<[u8; 32]>, actual: [u8; 32]) -> bool {
    expected.is_none_or(|expected| expected == actual)
}

async fn select_oauth_import_alias(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    command_id: &str,
    source: &str,
    provider: &str,
    default_alias: &str,
) -> Result<CredentialAlias, HaiderError> {
    let receipts = store.account_add_receipts().await?;
    if let Some(identity) = receipts
        .iter()
        .find(|row| row.command_id == command_id)
        .and_then(|row| serde_json::from_str::<OAuthImportIdentity>(&row.request_json).ok())
    {
        return normalize_account_alias(&identity.alias).map(CredentialAlias::new);
    }
    // A historical import receipt is not enough to prove that the current
    // descriptor still belongs to that source: the alias may have been
    // removed and later reused by a loopback OAuth add. The latest committed
    // account.add revision for each alias is the incarnation authority.
    let mut prior_aliases = latest_oauth_receipt_identities(&receipts)?
        .into_iter()
        .filter_map(|(alias, (_, identity))| match identity {
            OAuthReceiptIdentity::Import(identity)
                if identity.source == source
                    && identity.provider == provider
                    && !is_probe_account_alias(&alias)
                    && accounts
                        .get(&CredentialAlias::new(&alias))
                        .is_some_and(|descriptor| {
                            descriptor.provider == provider
                                && descriptor.auth_method == AuthMethod::OAuth
                        }) =>
            {
                Some(alias)
            }
            OAuthReceiptIdentity::Import(_) | OAuthReceiptIdentity::Add(_) => None,
        })
        .collect::<Vec<_>>();
    prior_aliases.sort_by_key(|alias| oauth_alias_rank(default_alias, alias));
    if let Some(alias) = prior_aliases.into_iter().next() {
        return Ok(CredentialAlias::new(alias));
    }
    let default = CredentialAlias::new(default_alias);
    if accounts.get(&default).is_some_and(|descriptor| {
        descriptor.provider == provider
            && descriptor.auth_method == AuthMethod::OAuth
            && matches!(
                descriptor.status,
                CredentialStatus::Expired | CredentialStatus::NeedsAttention { .. }
            )
    }) {
        // A source-less, expired default OAuth slot is safe to repair in
        // place. Healthy/manual incarnations retain the ownership protection
        // below and force a suffixed import instead.
        return Ok(default);
    }
    next_free_account_alias(accounts, default_alias)
}

fn latest_oauth_receipt_identities(
    receipts: &[haider_core::AccountAddReceiptRow],
) -> Result<HashMap<String, (u64, OAuthReceiptIdentity)>, HaiderError> {
    let mut latest_by_alias = HashMap::new();
    for row in receipts.iter().filter(|row| row.state == "committed") {
        let (Some(revision), Ok(identity)) = (
            row.final_revision,
            serde_json::from_str::<OAuthReceiptIdentity>(&row.request_json),
        ) else {
            continue;
        };
        let alias = committed_oauth_response(row, &identity)?
            .descriptor
            .alias
            .as_str()
            .to_owned();
        if latest_by_alias
            .get(&alias)
            .is_none_or(|(current, _)| revision > *current)
        {
            latest_by_alias.insert(alias, (revision, identity));
        }
    }
    Ok(latest_by_alias)
}

/// The request records command coordinates; identity matching may save to a
/// different alias. The committed response is the durable write authority,
/// including receipts persisted by builds that requested a phantom alias.
fn committed_oauth_response(
    row: &AccountAddReceiptRow,
    identity: &OAuthReceiptIdentity,
) -> Result<AccountAddReceiptResponse, HaiderError> {
    let response: AccountAddReceiptResponse = row
        .response_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .ok_or_else(|| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!(
                    "committed OAuth account receipt {} has no decodable response",
                    row.command_id
                ),
                false,
            )
        })?;
    if response.descriptor.provider != identity.provider()
        || response.descriptor.auth_method != AuthMethod::OAuth
    {
        return Err(HaiderError::new(
            ErrorCode::StoreCorrupt,
            format!(
                "committed OAuth account receipt {} has mismatched response coordinates",
                row.command_id
            ),
            false,
        ));
    }
    Ok(response)
}

async fn alias_has_pending_login_reservation(
    store: &SqliteStoreHandle,
    alias: &CredentialAlias,
) -> Result<bool, HaiderError> {
    for row in store
        .login_receipts()
        .await?
        .into_iter()
        .filter(|row| row.state == "pending")
    {
        let identity: LoginIdentity = serde_json::from_str(&row.request_json).map_err(|error| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!(
                    "pending login receipt {} has undecodable request coordinates: {error}",
                    row.command_id
                ),
                false,
            )
        })?;
        if identity.physical_alias == alias.as_str() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn oauth_alias_rank(default_alias: &str, alias: &str) -> u32 {
    if alias == default_alias {
        return 0;
    }
    alias
        .strip_prefix(default_alias)
        .and_then(|suffix| suffix.strip_prefix('-'))
        .and_then(|suffix| suffix.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

fn same_oauth_import(
    prior: &haider_accounts::OAuthTokenBundleV1,
    imported: &haider_accounts::OAuthTokenBundleV1,
) -> bool {
    prior.provider_id == imported.provider_id
        && prior.issuer == imported.issuer
        && prior.audience == imported.audience
        && prior.resource == imported.resource
        && prior.token_type.eq_ignore_ascii_case(&imported.token_type)
        && prior.granted_scopes == imported.granted_scopes
        && bool::from(prior.access_token().ct_eq(imported.access_token()))
        && match (prior.refresh_token(), imported.refresh_token()) {
            (Some(prior), Some(imported)) => bool::from(prior.ct_eq(imported)),
            (None, None) => true,
            _ => false,
        }
}

fn oauth_alias_for_identity(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    provider: &str,
    requested_alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> CredentialAlias {
    let Some(principal) = AccountPrincipal::new(provider, bundle.account_identity.as_ref()) else {
        return requested_alias.clone();
    };
    let matches = accounts
        .list()
        .iter()
        .filter(|descriptor| descriptor.auth_method == AuthMethod::OAuth)
        .filter(|descriptor| {
            descriptor
                .principal()
                .is_some_and(|prior| prior.same_account(principal))
        })
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return requested_alias.clone();
    }
    let exact = matches
        .iter()
        .copied()
        .filter(|row| {
            row.account_identity
                .as_ref()
                .and_then(|identity| identity.account_id.as_deref())
                .zip(
                    bundle
                        .account_identity
                        .as_ref()
                        .and_then(|identity| identity.account_id.as_deref()),
                )
                .is_some_and(|(left, right)| left == right)
        })
        .min_by_key(|row| row.alias != *requested_alias);
    // Multiple exact-id rows are existing duplicates, not a reason to add a
    // third credential. Keep all other rows for explicit operator removal.
    if let Some(exact) = exact {
        return exact.alias.clone();
    }
    if matches.len() != 1 {
        return requested_alias.clone();
    }
    let matched = matches[0];
    // An email-only legacy row is a bridge only while its email names a
    // single stable account. Otherwise the bridge could bind either account
    // and is left for explicit resolution.
    if let Some(email) = matched
        .account_identity
        .as_ref()
        .filter(|identity| identity.account_id.is_none())
        .and_then(|identity| identity.email.as_deref())
        && AccountIdentity::email_names_several_accounts(
            email,
            accounts
                .list()
                .iter()
                .filter(|row| row.provider == provider)
                .filter_map(|row| row.account_identity.as_ref())
                .chain(bundle.account_identity.as_ref()),
        )
    {
        return requested_alias.clone();
    }
    matched.alias.clone()
}

fn oauth_staging_alias(command_id: &str) -> CredentialAlias {
    let digest = blake3::hash(command_id.as_bytes()).to_hex().to_string();
    CredentialAlias::new(format!("__oauth_stage_{}", &digest[..24]))
}

fn oauth_stage_payload(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_prefix(OAUTH_STAGE_MARKER)
        .and_then(|tail| tail.get(8..))
        .unwrap_or(bytes)
}

fn sweep_abandoned_oauth_stages(vault: &dyn Vault, accounts: &AccountStore<Box<dyn StoreLike>>) {
    let Ok(aliases) = vault.list() else { return };
    let now = unix_ms_after(Duration::ZERO);
    for alias in aliases {
        let name = alias.as_str();
        let Some(suffix) = name.strip_prefix("__oauth_stage_") else {
            continue;
        };
        if suffix.len() != 24
            || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            || accounts.get(&alias).is_some()
        {
            continue;
        }
        let Ok(stored) = vault.resolve(&alias) else {
            continue;
        };
        if haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(stored.expose_secret()))
            .is_err()
        {
            // An internal-looking alias alone does not authorize deleting an
            // unrelated vault value.
            continue;
        }
        let created = stored
            .expose_secret()
            .strip_prefix(OAUTH_STAGE_MARKER)
            .and_then(|tail| tail.get(..8))
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes);
        // Pre-timestamp stages cannot be dated and belong to a prior daemon
        // process. A pending receipt can ask the user to restage safely.
        if created.is_none_or(|created| {
            created > now.saturating_add(5 * 60 * 1000)
                || now.saturating_sub(created) >= OAUTH_STAGE_MAX_AGE.as_millis() as u64
        }) {
            let _ = vault.lifecycle_delete(&alias);
        }
    }
}

fn promote_linked_alias_to_haider_oauth(
    source_registry: &Arc<StdMutex<CredentialSourceRegistry>>,
    source_snapshot: &AccountSourcesSnapshot,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    let mut registry = source_registry.lock().map_err(|_| {
        HaiderError::new(
            ErrorCode::Internal,
            "credential source registry is unavailable",
            true,
        )
    })?;
    let Some(mut source) = registry.find_by_alias(alias.as_str()).cloned() else {
        return Ok(());
    };
    // The interactive grant now owns this stable account alias. Retain the
    // external source as a disabled enrollment (and never touch its file),
    // but unlink it so startup reconciliation cannot overwrite the newly
    // authenticated Haider-owned credential.
    source.enabled = false;
    source.account_alias = None;
    source.health = CredentialSourceHealth::Pending;
    registry.lifecycle_update(source)?;
    publish_source_snapshot(source_snapshot, &registry, accounts);
    Ok(())
}

async fn resolve_optional_vault_secret(
    vault: Arc<dyn Vault>,
    alias: &CredentialAlias,
) -> Result<Option<SecretHandle>, HaiderError> {
    let alias = alias.clone();
    tokio::task::spawn_blocking(move || vault.resolve(&alias))
        .await
        .map_err(|_| HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true))?
        .map(Some)
        .or_else(|error| {
            (error.code == ErrorCode::CredentialMissing)
                .then_some(None)
                .ok_or(error)
        })
}

async fn put_oauth_staging(
    vault: Arc<dyn Vault>,
    alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> Result<(), HaiderError> {
    let encoded = bundle.encode()?;
    let mut stage = Zeroizing::new(Vec::with_capacity(
        OAUTH_STAGE_MARKER.len() + 8 + encoded.len(),
    ));
    stage.extend_from_slice(OAUTH_STAGE_MARKER);
    stage.extend_from_slice(&unix_ms_after(Duration::ZERO).to_le_bytes());
    stage.extend_from_slice(&encoded);
    let alias = alias.clone();
    tokio::task::spawn_blocking(move || vault.lifecycle_put(&alias, &stage))
        .await
        .map_err(|_| {
            HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
        })?
}

async fn delete_oauth_staging(
    vault: Arc<dyn Vault>,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    let alias = alias.clone();
    tokio::task::spawn_blocking(move || vault.lifecycle_delete(&alias))
        .await
        .map_err(|_| {
            HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
        })?
}

enum OAuthBundleIntake {
    Interactive,
    Import { credential_digest: String },
}

fn oauth_intake_descriptor(
    accounts: &AccountStore<Box<dyn StoreLike>>,
    provider: &str,
    alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
    intake: &OAuthBundleIntake,
) -> CredentialDescriptor {
    let active = matches!(intake, OAuthBundleIntake::Interactive)
        || accounts.get(alias).map_or_else(
            || accounts.active_for_provider(provider).is_none(),
            |descriptor| descriptor.active,
        );
    let mut descriptor = oauth_descriptor_for(provider, alias, bundle, active);
    if let OAuthBundleIntake::Import { credential_digest } = intake {
        descriptor.credential_digest = Some(credential_digest.clone());
    }
    descriptor
}

async fn persist_oauth_bundle(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    provider: &str,
    alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
    prior_secret: Option<SecretHandle>,
    intake: OAuthBundleIntake,
) -> Result<(), HaiderError> {
    // The STORE is the authority on whether the descriptor row exists —
    // not `prior_secret`. A vanished prior secret (a Keychain→file-vault
    // upgrade, W5f-4; or a torn write) still has a live descriptor row, and
    // that row must be REPLACED, not add-rejected as a duplicate. Rollback
    // below still keys off `prior_secret`: with none, a failed save deletes
    // what we just wrote rather than restoring bytes that were already gone.
    let activate = matches!(intake, OAuthBundleIntake::Interactive);
    let replacing = accounts.get(alias).is_some();
    let descriptor = oauth_intake_descriptor(accounts, provider, alias, bundle, &intake);
    accounts.prepare_replacement(&descriptor)?;
    let encoded = bundle.encode()?;
    let vault_for_put = Arc::clone(&vault);
    let alias_for_put = alias.clone();
    tokio::task::spawn_blocking(move || vault_for_put.lifecycle_put(&alias_for_put, &encoded))
        .await
        .map_err(|_| {
            HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
        })??;
    let descriptor_result = if replacing && activate {
        accounts.lifecycle_replace_and_select(descriptor)
    } else if replacing {
        accounts.lifecycle_replace(descriptor)
    } else {
        accounts.lifecycle_add(descriptor)
    };
    if let Err(error) = descriptor_result {
        let vault_for_rollback = Arc::clone(&vault);
        let alias_for_rollback = alias.clone();
        let rollback = tokio::task::spawn_blocking(move || match prior_secret {
            Some(previous) => {
                vault_for_rollback.lifecycle_put(&alias_for_rollback, previous.expose_secret())
            }
            None => vault_for_rollback.lifecycle_delete(&alias_for_rollback),
        })
        .await;
        if !matches!(rollback, Ok(Ok(()))) {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "OAuth descriptor save and vault rollback failed",
                true,
            ));
        }
        return Err(HaiderError::new(
            ErrorCode::ProviderError,
            format!("OAuth descriptor save failed: {}", error.message),
            true,
        ));
    }
    Ok(())
}

async fn persist_oauth_import_material(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: Arc<dyn Vault>,
    provider: &str,
    alias: &CredentialAlias,
    material: OAuthImportMaterial,
    prior_secret: Option<SecretHandle>,
) -> Result<(), HaiderError> {
    let intake_digest = blake3::Hash::from_bytes(material.source_fingerprint)
        .to_hex()
        .to_string();
    let intake = OAuthBundleIntake::Import {
        credential_digest: intake_digest,
    };
    let Some(device_id) = material.kimi_device_id else {
        return persist_oauth_bundle(
            accounts,
            vault,
            provider,
            alias,
            &material.bundle,
            prior_secret,
            intake,
        )
        .await;
    };
    // The device identity is live credential material too. Fence the serving
    // account before its first vault write, using the same intake descriptor.
    accounts.prepare_replacement(&oauth_intake_descriptor(
        accounts,
        provider,
        alias,
        &material.bundle,
        &intake,
    ))?;
    let device_alias = CredentialAlias::new(KIMI_DEVICE_ALIAS);
    let vault_for_read = Arc::clone(&vault);
    let alias_for_read = device_alias.clone();
    let prior_device =
        match tokio::task::spawn_blocking(move || vault_for_read.resolve(&alias_for_read))
            .await
            .map_err(|_| {
                HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
            })? {
            Ok(secret) => Some(secret),
            Err(error) if error.code == ErrorCode::CredentialMissing => None,
            Err(error) => return Err(error),
        };
    let vault_for_put = Arc::clone(&vault);
    let alias_for_put = device_alias.clone();
    tokio::task::spawn_blocking(move || vault_for_put.lifecycle_put(&alias_for_put, &device_id))
        .await
        .map_err(|_| {
            HaiderError::new(ErrorCode::ProviderError, "OAuth vault worker failed", true)
        })??;
    if let Err(error) = persist_oauth_bundle(
        accounts,
        Arc::clone(&vault),
        provider,
        alias,
        &material.bundle,
        prior_secret,
        intake,
    )
    .await
    {
        let rollback_vault = Arc::clone(&vault);
        let rollback_alias = device_alias;
        let rollback = tokio::task::spawn_blocking(move || match prior_device {
            Some(previous) => {
                rollback_vault.lifecycle_put(&rollback_alias, previous.expose_secret())
            }
            None => rollback_vault.lifecycle_delete(&rollback_alias),
        })
        .await;
        if !matches!(rollback, Ok(Ok(()))) {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "OAuth import and device-identity rollback failed",
                true,
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn oauth_descriptor(
    identity: &OAuthAddIdentity,
    alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
) -> CredentialDescriptor {
    oauth_descriptor_for(&identity.provider, alias, bundle, true)
}

fn oauth_descriptor_for(
    provider: &str,
    alias: &CredentialAlias,
    bundle: &haider_accounts::OAuthTokenBundleV1,
    active: bool,
) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: Some(oauth_credential_digest(bundle)),
        alias: alias.clone(),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: bundle.identity.display_identity.clone(),
        status: CredentialStatus::Ok,
        active,
        label: None,
        account_identity: bundle.account_identity.clone(),
        // AccountStore::add owns the record-creation timestamp. Replacement
        // preserves the prior value, including None for pre-964 rows.
        created_at_ms: None,
    }
}

/// Compare the credential bytes that an OAuth intake can actually reuse.
/// Bundle generation and capture time are bookkeeping, while a changed
/// refresh or ID token is a changed credential even if the access token is
/// coincidentally identical.
fn oauth_credential_digest(bundle: &haider_accounts::OAuthTokenBundleV1) -> String {
    let mut digest = blake3::Hasher::new();
    digest.update(&(bundle.access_token().len() as u64).to_le_bytes());
    digest.update(bundle.access_token());
    for optional in [bundle.refresh_token(), bundle.id_token()] {
        digest.update(&[u8::from(optional.is_some())]);
        if let Some(bytes) = optional {
            digest.update(&(bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        }
    }
    digest.finalize().to_hex().to_string()
}

#[derive(Clone, Copy)]
enum OAuthCommitResponse {
    Add,
    ImportLegacy,
    ImportDevice,
}

fn oauth_import_response(
    response: OAuthCommitResponse,
    descriptor: CredentialDescriptor,
    revision: u64,
) -> ResponseBody {
    match response {
        OAuthCommitResponse::ImportLegacy => ResponseBody::AccountOAuthImport {
            descriptor,
            revision,
        },
        OAuthCommitResponse::ImportDevice => ResponseBody::AccountImportDevice {
            descriptor,
            revision,
        },
        OAuthCommitResponse::Add => unreachable!("OAuth add is not an import response"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_oauth_commit(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
    command_id: &str,
    alias: &CredentialAlias,
    route: &LoginRoute,
    response: OAuthCommitResponse,
    staging_cleanup: Option<(Arc<dyn Vault>, CredentialAlias)>,
) {
    let Some(descriptor) = accounts.get(alias).cloned() else {
        let error = HaiderError::new(
            ErrorCode::ProviderError,
            "OAuth descriptor disappeared before receipt finalization",
            true,
        );
        match response {
            OAuthCommitResponse::Add => {
                respond_error(route, ERROR_CODE_PROVIDER_ERROR, &error.message, true);
            }
            OAuthCommitResponse::ImportLegacy | OAuthCommitResponse::ImportDevice => {
                respond_management_error(route, &error);
            }
        }
        return;
    };
    // Publish before a successful receipt can enable meters. A failed
    // replacement restores its predecessor before the error response.
    let publication = AccountReceiptPublication::begin(snapshot, accounts, alias);
    let revision = match store
        .lifecycle_finalize_account_add_receipt(
            command_id.to_owned(),
            AccountAddReceiptResponse {
                descriptor: descriptor.clone(),
            },
        )
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            drop(publication);
            match response {
                OAuthCommitResponse::Add => {
                    respond_error(route, ERROR_CODE_PROVIDER_ERROR, &error.message, true);
                }
                OAuthCommitResponse::ImportLegacy | OAuthCommitResponse::ImportDevice => {
                    respond_management_error(route, &error);
                }
            }
            return;
        }
    };
    publication.commit();
    if let Some((vault, staging_alias)) = staging_cleanup
        && let Err(error) = delete_oauth_staging(vault, &staging_alias).await
    {
        match response {
            OAuthCommitResponse::Add => {
                respond_error(route, ERROR_CODE_PROVIDER_ERROR, &error.message, true);
            }
            OAuthCommitResponse::ImportLegacy | OAuthCommitResponse::ImportDevice => {
                respond_management_error(route, &error);
            }
        }
        return;
    }
    publish_management_snapshot_with_inventory(snapshot, management, accounts, providers, revision);
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(route, &error);
        return;
    }
    enqueue_catalog_discovery(&descriptor.provider, providers, pending_catalog_discoveries);
    match response {
        OAuthCommitResponse::Add => respond(route, ResponseBody::AccountAdd { descriptor }),
        OAuthCommitResponse::ImportLegacy | OAuthCommitResponse::ImportDevice => {
            respond(route, oauth_import_response(response, descriptor, revision));
        }
    }
}

fn descriptor_for(
    identity: &LoginIdentity,
    alias: &CredentialAlias,
    validated_identity: Option<String>,
    account_identity: Option<AccountIdentity>,
) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: identity.provider.clone(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: validated_identity.unwrap_or_else(|| "api-key login".into()),
        status: CredentialStatus::Ok,
        // A committed login becomes the provider's active credential; the
        // store deselects the previous active in the same snapshot.
        active: true,
        label: None,
        account_identity,
        // AccountStore::add owns the first-commit timestamp for every auth
        // method. Replacement preserves the prior value, including legacy
        // None, instead of turning a re-key into a new account.
        created_at_ms: None,
    }
}

/// A different API key replacing `previous` must derive a new catalog cache
/// key even when its display identity is unchanged: `captured_at` is the
/// key's intake epoch (see `ProviderModelCacheKey::for_account`), so it is
/// moved strictly past the previous epoch.
fn advance_api_key_intake_epoch(
    identity: &mut AccountIdentity,
    previous: Option<&AccountIdentity>,
) {
    if let Some(previous) = previous {
        identity.captured_at = identity
            .captured_at
            .max(previous.captured_at.saturating_add(1));
    }
}

fn api_key_identity(provider: &str, secret: &[u8]) -> AccountIdentity {
    let last_four = std::str::from_utf8(secret)
        .ok()
        .map(str::trim)
        .filter(|secret| !secret.is_empty())
        .map(|secret| {
            let mut fingerprint = secret
                .chars()
                .rev()
                .filter(|character| !character.is_control())
                .take(4)
                .collect::<Vec<_>>();
            fingerprint.reverse();
            fingerprint.into_iter().collect::<String>()
        })
        .and_then(|fingerprint| AccountIdentity::sanitized_field(&fingerprint))
        .map(|fingerprint| format!("…{fingerprint}"));
    AccountIdentity {
        subject_hash: None,
        email: None,
        display_name: Some(last_four.map_or_else(
            || format!("{provider} API key"),
            |fingerprint| format!("{provider} API key {fingerprint}"),
        )),
        account_id: None,
        plan: None,
        issuer: None,
        captured_at: unix_ms_after(Duration::ZERO),
        verified: false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_and_respond(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    snapshot: &AccountsSnapshot,
    management: Option<&ManagementSnapshot>,
    command_id: &str,
    alias: &CredentialAlias,
    route: &LoginRoute,
    pending_catalog_discoveries: &mut AutomaticCatalogDiscoveryQueue,
) {
    let Some(descriptor) = accounts.get(alias).cloned() else {
        respond_error(
            route,
            ERROR_CODE_PROVIDER_ERROR,
            "descriptor disappeared before receipt finalization",
            true,
        );
        return;
    };
    let response = LoginReceiptResponse {
        descriptor: descriptor.clone(),
    };
    // Publish before a successful receipt can enable meters. Management
    // subscribers still receive only the completed revision below.
    let publication = AccountReceiptPublication::begin(snapshot, accounts, alias);
    let revision = match store
        .lifecycle_finalize_login_receipt(command_id.to_owned(), response)
        .await
    {
        Ok(revision) => revision,
        Err(error) => {
            // The vault and descriptor remain saved, but a failed replacement
            // retains its previous publication. The next resolver reads the
            // saved descriptor with pending intake quota metadata unavailable.
            drop(publication);
            respond_error(route, ERROR_CODE_PROVIDER_ERROR, &error.message, true);
            return;
        }
    };
    publication.commit();
    // A login can flip a SEEDED-inventory provider's availability (G4b
    // decision 6 — bedrock/vertex light Available once a credential
    // exists), so the login publish carries the full provider view.
    if let Some(management) = management {
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
    }
    if let Err(error) = lifecycle::finish(store, management, accounts, providers, false).await {
        respond_management_error(route, &error);
        return;
    }
    enqueue_catalog_discovery(&descriptor.provider, providers, pending_catalog_discoveries);
    respond(route, ResponseBody::AccountLoginApi { descriptor });
}

// ─────────────────── accounts-backed provider factory ──────────────────────

/// Per-turn provider tuning derived from session metadata (G3): the
/// session's explicit effort selection and fast-mode flag, threaded from
/// `ProviderFactory::resolve_for_turn` into the provider constructors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ProviderTuning {
    pub effort: Option<String>,
    pub fast: bool,
    /// W-B: whether the resolved pair may declare its PROVIDER-NATIVE web
    /// tools (Anthropic server tools, OpenAI hosted search, Gemini
    /// built-ins). True on real turns; the factory clears it when the
    /// session's anthropic server tools degraded (local-fallback latch) or a
    /// daemon-owned Loom workflow requires every network effect to cross the
    /// scoped local dispatcher. Probe/validation constructions leave it false
    /// via `default()`.
    pub web_tools: bool,
}

impl ProviderTuning {
    pub(crate) fn from_metadata(metadata: &haider_protocol::session::SessionMetadataV1) -> Self {
        Self {
            effort: metadata.effort.clone(),
            fast: metadata.fast,
            web_tools: true,
        }
    }
}

/// Constructs a provider adapter from a vault-resolved credential — the
/// injectable half of the production factory, so the login→next-turn law is
/// testable with a fake provider while the RESOLUTION path (active
/// descriptor → vault secret → adapter) stays production code.
pub trait AccountProviderBuilder: Send + Sync {
    /// The provider names `session.create` may accept under this builder.
    fn providers(&self) -> std::collections::BTreeSet<String>;

    /// Builds the per-turn provider adapter.
    fn build(
        &self,
        provider: &str,
        credential: haider_accounts::SecretHandle,
        model: &str,
        alias: &CredentialAlias,
    ) -> Result<Arc<dyn Provider>, HaiderError>;

    /// Descriptor-aware construction. Existing injected builders remain
    /// source-compatible; production overrides this to consume `base_url`.
    fn build_descriptor(
        &self,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        self.build(&descriptor.provider, credential, model, &descriptor.alias)
    }

    /// Profile-aware construction for API-family routing. Injected builders
    /// remain source-compatible and may ignore registry metadata.
    fn build_profile_descriptor(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let _ = profile;
        self.build_descriptor(descriptor, credential, model)
    }

    /// Tuning-aware construction (G3): the per-turn provider carries the
    /// session's effort/fast selection. Injected builders remain source
    /// compatible and may ignore the tuning.
    fn build_tuned(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
        tuning: &ProviderTuning,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let _ = tuning;
        self.build_profile_descriptor(profile, descriptor, credential, model)
    }

    /// CREDENTIAL-FREE construction for a provider whose credential lives
    /// inside an external agent process.
    ///
    /// Every other method on this trait takes a resolved
    /// [`haider_accounts::SecretHandle`]. This one deliberately takes none:
    /// Google's Antigravity agent owns its own OAuth material under a private
    /// `GEMINI_HOME`, so there is no secret for Haider to resolve and minting
    /// a placeholder would fabricate a credential the daemon does not hold.
    /// `workspace` is the session cwd the ACP session is opened against.
    ///
    /// The default refuses: a builder that does not serve an agent-owned
    /// provider must fail closed rather than silently fall back to a
    /// credential-bearing lane.
    fn build_agent_owned(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        model: &str,
        workspace: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let _ = (profile, model, workspace);
        Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            format!(
                "provider {} has no agent-owned construction path in this builder",
                descriptor.provider
            ),
            false,
        ))
    }

    /// Releases every retained agent-owned adapter whose alias is no longer
    /// signed in. Builders that serve no agent-owned provider ignore it.
    fn retain_agent_owned_aliases(&self, live: &std::collections::HashSet<CredentialAlias>) {
        let _ = live;
    }

    /// CM2 Gemini resource ownership. Injected builders remain source
    /// compatible and ignore the registry through this default.
    #[allow(clippy::too_many_arguments)]
    fn build_tuned_with_cache(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
        tuning: &ProviderTuning,
        catalog_model: Option<&DiscoveredModel>,
        gemini_cache_registry: Arc<haider_provider::GeminiCacheRegistry>,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let _ = catalog_model;
        let _ = gemini_cache_registry;
        self.build_tuned(profile, descriptor, credential, model, tuning)
    }
}

/// Maximum number of credential-bearing provider adapters retained by one
/// production builder. Custom endpoints and model/tuning combinations are
/// user-controlled, so this bound is also the bound on their live reqwest
/// clients and connection pools.
const ACCOUNT_PROVIDER_ADAPTER_CACHE_CAPACITY: usize = 64;

/// Adapter-effective provider profile fields. Other profile fields control
/// whether resolution is allowed or how it is displayed, but do not reach an
/// adapter constructor.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountProviderProfileCacheKey {
    endpoint: Option<String>,
    response_open_timeout_ms: Option<u64>,
    chunk_idle_timeout_ms: Option<u64>,
    semantic_progress_timeout_ms: Option<u64>,
    openai_chat_completions: bool,
    auth_methods: Vec<AuthMethod>,
    selected_model: Option<AccountProviderModelCacheKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountProviderModelCacheKey {
    supported_efforts: Vec<String>,
    supports_thinking_type: Option<bool>,
}

impl AccountProviderProfileCacheKey {
    fn new(profile: &ProviderSummaryWire, model: &str) -> Self {
        let selected_model = profile
            .model_details
            .iter()
            .find(|detail| detail.name == model)
            .map(|detail| AccountProviderModelCacheKey {
                supported_efforts: detail.supported_efforts.clone(),
                supports_thinking_type: detail.supports_thinking_type,
            });
        Self {
            endpoint: profile.endpoint.clone(),
            response_open_timeout_ms: profile.response_open_timeout_ms,
            chunk_idle_timeout_ms: profile.chunk_idle_timeout_ms,
            semantic_progress_timeout_ms: profile.semantic_progress_timeout_ms,
            openai_chat_completions: matches!(
                profile.api_family,
                ProviderApiFamilyWire::OpenAiChatCompletions
            ),
            auth_methods: profile.auth_methods.clone(),
            selected_model,
        }
    }
}

/// Provider-declared fields retained by the Kimi/Grok adapter. Keeping these
/// typed avoids serializing a catalog row merely to identify it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountProviderCatalogModelCacheKey {
    slug: String,
    display_name: String,
    context_window: Option<u64>,
    max_output_tokens: Option<u64>,
    description: Option<String>,
    default_effort: Option<String>,
    supported_efforts: Vec<String>,
    visible: bool,
    priority: Option<i64>,
    use_responses_lite: Option<bool>,
    extensions: Option<AccountProviderCatalogExtensionsCacheKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountProviderCatalogExtensionsCacheKey {
    protocol: String,
    supports_reasoning: bool,
    supports_vision: bool,
    supports_tool_use: bool,
    supports_thinking_type: bool,
    supports_reasoning_effort: bool,
}

impl From<&DiscoveredModel> for AccountProviderCatalogModelCacheKey {
    fn from(model: &DiscoveredModel) -> Self {
        Self {
            slug: model.slug.clone(),
            display_name: model.display_name.clone(),
            context_window: model.context_window,
            max_output_tokens: model.max_output_tokens,
            description: model.description.clone(),
            default_effort: model.default_effort.clone(),
            supported_efforts: model.supported_efforts.clone(),
            visible: model.visible,
            priority: model.priority,
            use_responses_lite: model.use_responses_lite,
            extensions: model.extensions.as_ref().map(|extensions| {
                AccountProviderCatalogExtensionsCacheKey {
                    protocol: extensions.protocol.clone(),
                    supports_reasoning: extensions.supports_reasoning,
                    supports_vision: extensions.supports_vision,
                    supports_tool_use: extensions.supports_tool_use,
                    supports_thinking_type: extensions.supports_thinking_type,
                    supports_reasoning_effort: extensions.supports_reasoning_effort,
                }
            }),
        }
    }
}

/// Every non-secret input that can change adapter construction. Account,
/// endpoint, auth/header mode, origin policy, tuning, and catalog facts are
/// explicit; the credential fingerprint separates rotations without
/// retaining another copy of the secret. The typed profile response-open
/// timeout participates through `profile`; proxy, TLS, redirect, and DNS
/// resolver implementations remain constructor constants in one process.
#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountProviderAdapterCacheKey {
    incarnation: u64,
    provider: String,
    alias: CredentialAlias,
    catalog_owner: ProviderModelCacheKey,
    account_identity: String,
    base_url: Option<String>,
    auth_method: AuthMethod,
    credential_fingerprint: [u8; 32],
    model: String,
    tuning: ProviderTuning,
    profile: Option<AccountProviderProfileCacheKey>,
    catalog_model: Option<AccountProviderCatalogModelCacheKey>,
    gemini_cache_registry_identity: usize,
}

impl AccountProviderAdapterCacheKey {
    fn new(
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: &haider_accounts::SecretHandle,
        model: &str,
        tuning: &ProviderTuning,
        catalog_model: Option<&DiscoveredModel>,
        gemini_cache_registry: &Arc<haider_provider::GeminiCacheRegistry>,
    ) -> Self {
        Self {
            incarnation: descriptor.incarnation,
            provider: descriptor.provider.clone(),
            alias: descriptor.alias.clone(),
            catalog_owner: ProviderModelCacheKey::for_account(&descriptor.provider, descriptor),
            account_identity: descriptor.identity.clone(),
            base_url: descriptor.base_url.clone(),
            auth_method: descriptor.auth_method,
            credential_fingerprint: *blake3::hash(credential.expose_secret()).as_bytes(),
            model: model.to_owned(),
            tuning: tuning.clone(),
            profile: profile.map(|profile| AccountProviderProfileCacheKey::new(profile, model)),
            catalog_model: if matches!(
                descriptor.provider.as_str(),
                KIMI_OAUTH_PROVIDER_NAME | GROK_OAUTH_PROVIDER_NAME
            ) {
                catalog_model
                    .filter(|catalog_model| catalog_model.slug == model)
                    .map(AccountProviderCatalogModelCacheKey::from)
            } else {
                None
            },
            gemini_cache_registry_identity: if descriptor.provider == GEMINI_PROVIDER_NAME {
                Arc::as_ptr(gemini_cache_registry) as usize
            } else {
                0
            },
        }
    }
}

struct AccountProviderAdapterCache {
    capacity: usize,
    recency: u64,
    entries: HashMap<AccountProviderAdapterCacheKey, AccountProviderAdapterCacheEntry>,
}

struct AccountProviderAdapterCacheEntry {
    adapter: Arc<dyn Provider>,
    last_used: u64,
}

impl AccountProviderAdapterCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            recency: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &AccountProviderAdapterCacheKey) -> Option<Arc<dyn Provider>> {
        let last_used = self.next_recency();
        let entry = self.entries.get_mut(key)?;
        entry.last_used = last_used;
        Some(Arc::clone(&entry.adapter))
    }

    fn insert(&mut self, key: AccountProviderAdapterCacheKey, adapter: Arc<dyn Provider>) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some(evicted) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key)
                .cloned()
        {
            self.entries.remove(&evicted);
        }
        let last_used = self.next_recency();
        self.entries
            .insert(key, AccountProviderAdapterCacheEntry { adapter, last_used });
    }

    fn next_recency(&mut self) -> u64 {
        self.recency = self.recency.saturating_add(1);
        self.recency
    }
}

/// Production builder for every account-backed adapter shipped in this lane.
pub(crate) struct ProductionAccountBuilder {
    adapters: StdMutex<AccountProviderAdapterCache>,
    /// The supervised-agent lane. Kept in its OWN cache because its entries
    /// are keyed without a credential fingerprint — there is no credential —
    /// and because each entry pins an install lease and a ~225 MiB child.
    antigravity: crate::antigravity_session::AntigravityAdapterFactory,
}

impl Default for ProductionAccountBuilder {
    fn default() -> Self {
        Self {
            adapters: StdMutex::new(AccountProviderAdapterCache::new(
                ACCOUNT_PROVIDER_ADAPTER_CACHE_CAPACITY,
            )),
            antigravity: crate::antigravity_session::AntigravityAdapterFactory::default(),
        }
    }
}

impl ProductionAccountBuilder {
    #[cfg(test)]
    #[allow(clippy::expect_used)]
    fn with_cache_capacity(capacity: usize) -> Self {
        Self {
            adapters: StdMutex::new(AccountProviderAdapterCache::new(capacity)),
            antigravity: crate::antigravity_session::AntigravityAdapterFactory::default(),
        }
    }

    /// Binds the supervised-agent lane to an explicit runtime root instead of
    /// the operator's home. An operator reaches the same seam in production
    /// through `HAIDER_ANTIGRAVITY_HOME`; tests use this to stay hermetic
    /// without mutating process environment shared by every other test.
    #[cfg(test)]
    pub(crate) fn with_antigravity_root(
        root: crate::antigravity_session::AntigravityRuntimeRoot,
    ) -> Self {
        Self {
            adapters: StdMutex::new(AccountProviderAdapterCache::new(
                ACCOUNT_PROVIDER_ADAPTER_CACHE_CAPACITY,
            )),
            antigravity: crate::antigravity_session::AntigravityAdapterFactory::with_root(root),
        }
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    fn cached_adapter_count(&self) -> Result<usize, HaiderError> {
        self.adapters
            .lock()
            .map(|adapters| adapters.entries.len())
            .map_err(|_| adapter_cache_unavailable())
    }
}

fn adapter_cache_unavailable() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "account provider adapter cache is unavailable",
        true,
    )
}

impl AccountProviderBuilder for ProductionAccountBuilder {
    fn providers(&self) -> std::collections::BTreeSet<String> {
        BUILTIN_PROVIDER_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn build(
        &self,
        provider: &str,
        credential: haider_accounts::SecretHandle,
        model: &str,
        alias: &CredentialAlias,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        build_account_provider(
            provider,
            None,
            None,
            AuthMethod::ApiKey,
            credential,
            model,
            alias,
            &ProviderTuning::default(),
            None,
            None,
        )
    }

    fn build_descriptor(
        &self,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        build_account_provider(
            &descriptor.provider,
            None,
            descriptor.base_url.as_deref(),
            descriptor.auth_method,
            credential,
            model,
            &descriptor.alias,
            &ProviderTuning::default(),
            None,
            None,
        )
    }

    fn build_profile_descriptor(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        build_account_provider(
            &descriptor.provider,
            profile,
            descriptor.base_url.as_deref(),
            descriptor.auth_method,
            credential,
            model,
            &descriptor.alias,
            &ProviderTuning::default(),
            None,
            None,
        )
    }

    /// The supervised-agent lane. No [`haider_accounts::SecretHandle`]
    /// reaches this function and none is created inside it: Google's agent
    /// owns the credential under the account's own private `GEMINI_HOME`.
    ///
    /// The catalog comes ONLY from the authenticated agent, projected onto the
    /// provider summary by discovery. An absent or empty summary is a refusal,
    /// never a fabricated model list.
    fn build_agent_owned(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        model: &str,
        workspace: &str,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        if descriptor.provider != GOOGLE_ANTIGRAVITY_PROVIDER_NAME
            || descriptor.auth_method != AuthMethod::OAuth
        {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "provider {} has no agent-owned construction path",
                    descriptor.provider
                ),
                false,
            ));
        }
        let offered = profile
            .map(|profile| profile.models.clone())
            .unwrap_or_default();
        let agent_default = profile.and_then(|profile| profile.default_model.as_deref());
        let adapter =
            self.antigravity
                .build(&descriptor.alias, &offered, agent_default, model, workspace)?;
        Ok(adapter as Arc<dyn Provider>)
    }

    fn retain_agent_owned_aliases(&self, live: &std::collections::HashSet<CredentialAlias>) {
        self.antigravity.retain_aliases(live);
    }

    fn build_tuned(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
        tuning: &ProviderTuning,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        build_account_provider(
            &descriptor.provider,
            profile,
            descriptor.base_url.as_deref(),
            descriptor.auth_method,
            credential,
            model,
            &descriptor.alias,
            tuning,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_tuned_with_cache(
        &self,
        profile: Option<&ProviderSummaryWire>,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        model: &str,
        tuning: &ProviderTuning,
        catalog_model: Option<&DiscoveredModel>,
        gemini_cache_registry: Arc<haider_provider::GeminiCacheRegistry>,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let key = AccountProviderAdapterCacheKey::new(
            profile,
            descriptor,
            &credential,
            model,
            tuning,
            catalog_model,
            &gemini_cache_registry,
        );
        let mut adapters = self
            .adapters
            .lock()
            .map_err(|_| adapter_cache_unavailable())?;
        if let Some(adapter) = adapters.get(&key) {
            return Ok(adapter);
        }
        let adapter = build_account_provider(
            &descriptor.provider,
            profile,
            descriptor.base_url.as_deref(),
            descriptor.auth_method,
            credential,
            model,
            &descriptor.alias,
            tuning,
            catalog_model,
            Some(gemini_cache_registry),
        )?;
        adapters.insert(key, Arc::clone(&adapter));
        Ok(adapter)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_account_provider(
    provider: &str,
    profile: Option<&ProviderSummaryWire>,
    base_url: Option<&str>,
    auth_method: AuthMethod,
    credential: haider_accounts::SecretHandle,
    model: &str,
    alias: &CredentialAlias,
    tuning: &ProviderTuning,
    catalog_model: Option<&DiscoveredModel>,
    gemini_cache_registry: Option<Arc<haider_provider::GeminiCacheRegistry>>,
) -> Result<Arc<dyn Provider>, HaiderError> {
    let compatible_base_url = account_openai_compatible_base_url(provider, profile, base_url);
    let anthropic_fast = anthropic_fast_for(provider, tuning, model);
    let anthropic_effort = anthropic_effort_for(tuning, model);
    let openai_effort = openai_effort_for(tuning, profile, model);
    let openai_transport = openai_transport_config(profile);
    let anthropic_transport = anthropic_transport_config(profile);
    if auth_method == AuthMethod::ApiKey
        && let Some(profile) = profile.filter(|profile| {
            matches!(profile.api_family, ProviderApiFamilyWire::AnthropicMessages)
                && !haider_provider::BUILTIN_PROVIDER_NAMES.contains(&provider)
        })
    {
        let base_url = profile.endpoint.as_deref().or(base_url).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("provider {provider} profile is missing its base_url"),
                false,
            )
        })?;
        let adapter = if profile.auth_methods.is_empty() {
            AnthropicProvider::new_custom_no_auth(credential, model, base_url)
        } else {
            AnthropicProvider::new_custom(credential, model, base_url)
        };
        return Ok(Arc::new(
            adapter
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(anthropic_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone())
                .with_effort(anthropic_effort.clone())
                .with_fast(anthropic_fast),
        ));
    }
    let adapter: Arc<dyn Provider> = match (provider, auth_method) {
        // W-B: FIRST-PARTY Anthropic pairs declare the server web tools;
        // Bedrock/Vertex below deliberately never take the flag (the
        // capability matrix keeps enterprise on the local client tool).
        (ANTHROPIC_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            AnthropicProvider::new(credential, model)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone())
                .with_effort(anthropic_effort.clone())
                .with_fast(anthropic_fast)
                .with_web_tools(tuning.web_tools),
        ),
        // G4b: Bedrock mantle — the endpoint-parameterized Anthropic
        // adapter at the profile's mantle base (LB1/LB2). Effort clamps
        // through the normalized static tables; FAST is deliberately the
        // provider-gated `anthropic_fast_for`, which refuses bedrock
        // regardless of model (decision 4).
        (BEDROCK_PROVIDER_NAME, AuthMethod::ApiKey) => {
            let endpoint = enterprise_endpoint(profile, base_url).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "bedrock profile has no configured mantle endpoint",
                    false,
                )
            })?;
            Arc::new(
                AnthropicProvider::new_endpoint(credential, model, endpoint)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone())
                    .with_effort(anthropic_effort.clone())
                    .with_fast(anthropic_fast),
            )
        }
        // G4b: Claude on Vertex — model-in-URL, version-in-body, plain
        // Bearer (LV1). Same provider-gated fast refusal as bedrock.
        (VERTEX_PROVIDER_NAME, AuthMethod::ApiKey) => {
            let endpoint = enterprise_endpoint(profile, base_url).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "vertex profile has no configured project endpoint — set the project and location on its card",
                    false,
                )
            })?;
            Arc::new(
                AnthropicProvider::new_vertex(credential, model, endpoint)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone())
                    .with_effort(anthropic_effort.clone())
                    .with_fast(anthropic_fast),
            )
        }
        (OPENAI_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            OpenAiProvider::new(credential, model)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(openai_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone())
                .with_effort(openai_effort.clone())
                // W-B: hosted web_search on the API-key Responses pair; the
                // lite request builder makes this structurally inert there.
                .with_web_search(tuning.web_tools),
        ),
        // v0.0.970: the supervised Google Antigravity agent. Unlike every
        // other arm in this match, this pair is a REFUSAL, and deliberately.
        // Google's agent owns the credential inside its own `GEMINI_HOME`,
        // so an Antigravity adapter is built through the credential-free
        // `AccountProviderBuilder::build_agent_owned` seam, which the
        // resolution path takes BEFORE any secret is resolved. Reaching this
        // arm therefore means a caller resolved a secret for an account that
        // has none — a bug that must fail closed here rather than quietly
        // construct an adapter around a credential Haider does not hold.
        (GOOGLE_ANTIGRAVITY_PROVIDER_NAME, AuthMethod::OAuth) => {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "google-antigravity accounts are built without a resolved secret; \
                 the supervised agent owns its own credential",
                false,
            ));
        }
        (GEMINI_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            GeminiProvider::new(credential, model)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone())
                .with_effort(tuning.effort.clone())
                // W-B: google_search + url_context built-ins, name-gated to
                // 3.x models inside the request builder.
                .with_web_builtins(tuning.web_tools)
                .with_cache_registry(gemini_cache_registry.unwrap_or_default()),
        ),
        (DEEPSEEK_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            OpenAiCompatibleProvider::new_deepseek_api(credential, model, DEEPSEEK_BASE_URL)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(openai_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone()),
        ),
        (HAIDER_CODE_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            OpenAiCompatibleProvider::new_haider_code_api(credential, model, HAIDER_CODE_BASE_URL)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(openai_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone()),
        ),
        (XAI_PROVIDER_NAME, AuthMethod::ApiKey) => Arc::new(
            OpenAiCompatibleProvider::new_xai_api(credential, model, XAI_BASE_URL)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(openai_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone()),
        ),
        (OPENAI_COMPATIBLE_PROVIDER_NAME, AuthMethod::ApiKey) => {
            let base_url = compatible_base_url.ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "openai-compatible credential is missing base_url",
                    false,
                )
            })?;
            Arc::new(
                OpenAiCompatibleProvider::new(credential, model, base_url)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_transport_config(openai_transport)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone()),
            )
        }
        // G4a KEYLESS ARM: a chat-completions profile whose registry auth
        // requirement is None (auth_methods is empty on the wire summary).
        // Resolution supplies an internal construction handle when no key is
        // stored. The no-auth constructor never emits those bytes; the custom
        // adapter serves the profile origin under the TrustedLan matrix.
        (_, AuthMethod::ApiKey)
            if profile.is_some_and(|profile| {
                matches!(
                    profile.api_family,
                    ProviderApiFamilyWire::OpenAiChatCompletions
                ) && profile.auth_methods.is_empty()
            }) =>
        {
            let base_url = compatible_base_url.ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    format!("provider {provider} profile is missing its base_url"),
                    false,
                )
            })?;
            Arc::new(
                OpenAiCompatibleProvider::new_custom_no_auth(credential, model, base_url)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_transport_config(openai_transport)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone()),
            )
        }
        // Key-requiring custom profiles (auth requirement ApiKey). The
        // empty-auth case belongs EXCLUSIVELY to the keyless arm above so
        // that arm stays load-bearing.
        (_, AuthMethod::ApiKey)
            if profile.is_some_and(|profile| {
                matches!(
                    profile.api_family,
                    ProviderApiFamilyWire::OpenAiChatCompletions
                ) && !profile.auth_methods.is_empty()
            }) =>
        {
            let base_url = compatible_base_url.ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    format!("provider {provider} profile is missing its base_url"),
                    false,
                )
            })?;
            Arc::new(
                custom_compatible_adapter(provider, credential, model, base_url)?
                    .with_transport_config(openai_transport)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone()),
            )
        }
        (OPENAI_OAUTH_PROVIDER_NAME, AuthMethod::OAuth) => {
            let inference = sanctioned_inference(provider).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::Unauthorized,
                    "OpenAI subscription OAuth registration is unavailable",
                    false,
                )
            })?;
            if inference.auth_mode != OAuthInferenceAuthMode::Bearer
                || inference.header_set != OAuthInferenceHeaderSet::OpenAiCodexResponsesLite
            {
                return Err(HaiderError::new(
                    ErrorCode::Unauthorized,
                    "OpenAI subscription inference metadata is invalid",
                    false,
                ));
            }
            Arc::new(
                OpenAiProvider::new_subscription(credential, model, inference.base_url)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_transport_config(openai_transport)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone())
                    .with_effort(openai_effort.clone()),
            )
        }
        (ANTHROPIC_OAUTH_PROVIDER_NAME, AuthMethod::OAuth) => {
            let inference = sanctioned_inference(provider).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Anthropic subscription OAuth registration is unavailable",
                    false,
                )
            })?;
            if inference.auth_mode != OAuthInferenceAuthMode::Bearer
                || inference.header_set != OAuthInferenceHeaderSet::AnthropicOAuthBeta
            {
                return Err(HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Anthropic subscription inference metadata is invalid",
                    false,
                ));
            }
            Arc::new(
                AnthropicProvider::new_subscription(credential, model, inference.base_url)
                    .map_err(|error| adapter_construction_error(provider, error))?
                    .with_account(alias.clone())
                    .with_effort(anthropic_effort.clone())
                    .with_fast(anthropic_fast)
                    // W-B: OAuth server web tools ride the owner-accepted
                    // subscription risk posture (the notes carry the
                    // third-party caveat verbatim); a session-scoped 400
                    // degrade clears the flag upstream.
                    .with_web_tools(tuning.web_tools),
            )
        }
        (KIMI_OAUTH_PROVIDER_NAME, AuthMethod::OAuth) => {
            let inference = sanctioned_inference(provider).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Kimi OAuth registration is unavailable",
                    false,
                )
            })?;
            if inference.auth_mode != OAuthInferenceAuthMode::Bearer
                || inference.header_set != OAuthInferenceHeaderSet::KimiOpenAiChatCompletions
            {
                return Err(HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Kimi OAuth inference metadata is invalid",
                    false,
                ));
            }
            let mut adapter = OpenAiCompatibleProvider::new_kimi_subscription(
                credential,
                model,
                inference.base_url,
            )
            .map_err(|error| adapter_construction_error(provider, error))?
            .with_transport_config(openai_transport)
            .map_err(|error| adapter_construction_error(provider, error))?
            .with_account(alias.clone())
            .with_cached_catalog_model(catalog_model);
            // G3: inject ONLY what the kimi catalog declared for this model
            // (think_efforts membership), in the shape it declared: models
            // with a thinking-type toggle take `thinking.effort`; k3-style
            // always-thinking models take top-level `reasoning_effort`.
            if let Some(effort) = &tuning.effort
                && let Some(detail) = profile.and_then(|profile| {
                    profile
                        .model_details
                        .iter()
                        .find(|detail| detail.name == model)
                })
                && detail.supported_efforts.iter().any(|level| level == effort)
            {
                adapter = if detail.supports_thinking_type == Some(true) {
                    adapter
                        .with_kimi_thinking(haider_provider::KimiThinkingConfig {
                            thinking_type: haider_provider::KimiThinkingType::Enabled,
                            effort: Some(effort.clone()),
                            keep: None,
                        })
                        .map_err(|error| adapter_construction_error(provider, error))?
                } else {
                    adapter
                        .with_kimi_reasoning_effort(effort.clone())
                        .map_err(|error| adapter_construction_error(provider, error))?
                };
            }
            Arc::new(adapter)
        }
        (GROK_OAUTH_PROVIDER_NAME, AuthMethod::OAuth) => {
            let inference = sanctioned_inference(provider).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Grok OAuth registration is unavailable",
                    false,
                )
            })?;
            if inference.auth_mode != OAuthInferenceAuthMode::Bearer
                || inference.header_set != OAuthInferenceHeaderSet::GrokOpenAiChatCompletions
            {
                return Err(HaiderError::new(
                    ErrorCode::Unauthorized,
                    "Grok OAuth inference metadata is invalid",
                    false,
                ));
            }
            Arc::new(
                OpenAiCompatibleProvider::new_grok_subscription(
                    credential,
                    model,
                    inference.base_url,
                )
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_transport_config(openai_transport)
                .map_err(|error| adapter_construction_error(provider, error))?
                .with_account(alias.clone())
                .with_cached_catalog_model(catalog_model),
            )
        }
        _ => {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "no account-backed adapter for provider {provider} with {auth_method:?} authentication"
                ),
                false,
            ));
        }
    };
    Ok(adapter)
}

fn openai_transport_config(profile: Option<&ProviderSummaryWire>) -> OpenAiTransportConfig {
    let mut config = haider_provider::OPENAI_DEFAULT_TRANSPORT_CONFIG;
    if let Some(timeout_ms) = profile.and_then(|profile| profile.response_open_timeout_ms) {
        config.response_open_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(timeout_ms) = profile.and_then(|profile| profile.chunk_idle_timeout_ms) {
        config.chunk_idle_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(timeout_ms) = profile.and_then(|profile| profile.semantic_progress_timeout_ms) {
        config.semantic_progress_timeout = Duration::from_millis(timeout_ms);
    }
    config
}

fn anthropic_transport_config(profile: Option<&ProviderSummaryWire>) -> AnthropicTransportConfig {
    let mut transport = AnthropicProvider::transport_config();
    if let Some(timeout_ms) = profile.and_then(|profile| profile.response_open_timeout_ms) {
        transport.response_open_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(timeout_ms) = profile.and_then(|profile| profile.chunk_idle_timeout_ms) {
        transport.chunk_idle_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(timeout_ms) = profile.and_then(|profile| profile.semantic_progress_timeout_ms) {
        transport.semantic_progress_timeout = Duration::from_millis(timeout_ms);
    }
    transport
}

/// G3 fast gate at construction: fast is validated at TOGGLE time, but a
/// later model switch can leave a stale flag on a pair outside the static
/// gate — 4.7 hard-errors on `speed: "fast"` and 4.6 silently bills
/// standard, so an out-of-gate pair sends a standard request instead of a
/// request the API documents as broken for it.
///
/// G4b (decision 4, LE-x): FAST is Claude-API-only — `bedrock` and `vertex`
/// refuse REGARDLESS of model, because the effort-table normalization makes
/// `anthropic.claude-opus-5` pass the model gate while neither platform
/// serves the fast research preview.
pub(crate) fn anthropic_fast_for(provider: &str, tuning: &ProviderTuning, model: &str) -> bool {
    !matches!(provider, BEDROCK_PROVIDER_NAME | VERTEX_PROVIDER_NAME)
        && tuning.fast
        && haider_provider::anthropic_fast_mode_supported(model)
}

/// The endpoint an enterprise (anthropic-family) profile serves from: the
/// PROFILE origin is the authority (the card writes it there), with the
/// credential descriptor's `base_url` as the compatibility fallback.
fn enterprise_endpoint<'a>(
    profile: Option<&'a ProviderSummaryWire>,
    credential_base_url: Option<&'a str>,
) -> Option<&'a str> {
    profile
        .and_then(|profile| profile.endpoint.as_deref())
        .or(credential_base_url)
}

/// G3 effort gate at construction (review of record): effort is validated at
/// SELECTION time against the then-current pair, but a later model switch
/// can leave a stale level outside the new pair's ladder. Anthropic clamps
/// down the documented ladder (Claude Code's published fallback rule) so a
/// stale `xhigh` on a 4.6 row sends `high`, never a documented-400 request;
/// a model with no documented ladder passes the selection through verbatim.
pub(crate) fn anthropic_effort_for(tuning: &ProviderTuning, model: &str) -> Option<String> {
    haider_provider::anthropic_effort_clamp(model, tuning.effort.as_deref())
}

/// Same stale-pair gate for OpenAI pairs, sourced from the pair's CATALOG
/// ladder (the kimi-arm pattern): a declared ladder that excludes the stale
/// level drops it to `None` (provider default — vocabularies differ across
/// families, so no cross-family fallback order is invented); a pair whose
/// catalog declares NO ladder passes the selection through verbatim.
pub(crate) fn openai_effort_for(
    tuning: &ProviderTuning,
    profile: Option<&ProviderSummaryWire>,
    model: &str,
) -> Option<String> {
    let effort = tuning.effort.clone()?;
    let declared = profile.and_then(|profile| {
        profile
            .model_details
            .iter()
            .find(|detail| detail.name == model)
            .map(|detail| detail.supported_efforts.as_slice())
    });
    match declared {
        Some(ladder) if !ladder.is_empty() && !ladder.contains(&effort) => None,
        _ => Some(effort),
    }
}

fn account_openai_compatible_base_url<'a>(
    provider: &str,
    profile: Option<&'a ProviderSummaryWire>,
    credential_base_url: Option<&'a str>,
) -> Option<&'a str> {
    if provider == OPENAI_COMPATIBLE_PROVIDER_NAME {
        return credential_base_url;
    }
    profile
        .filter(|profile| {
            matches!(
                profile.api_family,
                ProviderApiFamilyWire::OpenAiChatCompletions
            )
        })
        .and_then(|profile| profile.endpoint.as_deref().or(credential_base_url))
}

/// Which compatible constructor a (provider, origin) pair routes through —
/// the ONE mapping behind [`custom_compatible_adapter`], split out so the
/// azure/builtin/custom routing is unit-pinned (G4b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompatibleAdapterRoute {
    /// Azure OpenAI v1 (G4b): `api-key` header under the Strict fence.
    Azure,
    /// A builtin id that ever routes here (defensive — none does today)
    /// keeps the Strict fence and the Bearer header.
    Builtin,
    /// Custom provenance: TrustedLan matrix, Bearer header (G4a).
    Custom,
}

pub(crate) fn compatible_adapter_route(provider: &str, base_url: &str) -> CompatibleAdapterRoute {
    if azure_openai_origin(base_url) {
        CompatibleAdapterRoute::Azure
    } else if haider_provider::BUILTIN_PROVIDER_NAMES.contains(&provider) {
        CompatibleAdapterRoute::Builtin
    } else {
        CompatibleAdapterRoute::Custom
    }
}

/// Builds the profile-routed compatible adapter under the provenance-correct
/// origin policy (G4a) and header mode (G4b): azure origins take the
/// `api-key` adapter, custom provider ids the TrustedLan matrix, and a
/// builtin id that ever routes here (defensive — none does today) keeps the
/// Strict fence.
fn custom_compatible_adapter(
    provider: &str,
    credential: haider_accounts::SecretHandle,
    model: &str,
    base_url: &str,
) -> Result<OpenAiCompatibleProvider, HaiderError> {
    match compatible_adapter_route(provider, base_url) {
        CompatibleAdapterRoute::Azure => {
            OpenAiCompatibleProvider::new_azure(credential, model, base_url)
        }
        CompatibleAdapterRoute::Builtin => {
            OpenAiCompatibleProvider::new(credential, model, base_url)
        }
        CompatibleAdapterRoute::Custom => {
            OpenAiCompatibleProvider::new_custom(credential, model, base_url)
        }
    }
    .map_err(|error| adapter_construction_error(provider, error))
}

/// True when the account's credential lives inside an EXTERNAL agent process
/// rather than Haider's vault.
///
/// Today that is exactly the supervised Google Antigravity agent: it holds its
/// own OAuth material under the account's private `GEMINI_HOME`, so there is
/// no `SecretHandle` to resolve and none may be fabricated.
pub(crate) fn agent_owned_credential(descriptor: &CredentialDescriptor) -> bool {
    descriptor.provider == GOOGLE_ANTIGRAVITY_PROVIDER_NAME
        && descriptor.auth_method == AuthMethod::OAuth
}

/// Internal construction token for auth-None profiles (G4a). Provider
/// adapters require a `SecretHandle` by type, but their no-auth constructors
/// never place these bytes in a request header or body.
pub(crate) const KEYLESS_CONSTRUCTION_TOKEN: &[u8] = b"no-auth";

/// Mints the placeholder credential through the same vault machinery every
/// real secret uses, so the handle's redaction/zeroization laws hold.
fn keyless_construction_credential() -> Result<haider_accounts::SecretHandle, HaiderError> {
    let staging = MemoryVault::default();
    let alias = CredentialAlias::new("keyless-placeholder");
    staging
        .lifecycle_put(&alias, KEYLESS_CONSTRUCTION_TOKEN)
        .and_then(|()| staging.resolve(&alias))
        .map_err(|error| {
            HaiderError::new(
                ErrorCode::Internal,
                format!(
                    "could not stage the keyless construction credential: {}",
                    error.message
                ),
                false,
            )
        })
}

fn adapter_construction_error(
    provider: &str,
    error: haider_provider::ProviderError,
) -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        format!("cannot construct {provider} adapter: {error}"),
        false,
    )
}

fn provider_tuning_with_web_degrade(
    metadata: &haider_protocol::session::SessionMetadataV1,
    web_degrade: crate::worker::WebCapabilityDegrade,
) -> ProviderTuning {
    let mut tuning = ProviderTuning::from_metadata(metadata);
    if web_degrade.disable_hosted_web_tools
        || (web_degrade.anthropic_web_tools
            && matches!(
                metadata.provider.as_str(),
                ANTHROPIC_PROVIDER_NAME | ANTHROPIC_OAUTH_PROVIDER_NAME
            ))
    {
        tuning.web_tools = false;
    }
    tuning
}

#[derive(Clone)]
pub(crate) struct AccountsProviderFactory {
    snapshot: AccountsSnapshot,
    management: Option<ManagementSnapshot>,
    model_source: Option<Arc<CachedProviderModelSource>>,
    vault: VaultProvision,
    builder: Arc<dyn AccountProviderBuilder>,
    broker: Option<CredentialBroker>,
    gemini_cache_registry: Arc<haider_provider::GeminiCacheRegistry>,
    resilience: AccountsResilienceConfig,
    resilience_catalog_scopes: HashMap<String, Option<String>>,
    // Runtime scope only; every construction still uses the current-facts
    // reader and every request derives its budget again at the outbound guard.
    quota_catalog_admitted: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AccountsResilienceConfig {
    pub fallback_chain: Vec<ProviderTargetV1>,
    pub promotion_targets: HashMap<String, ProviderTargetV1>,
}

struct ReadOnlySnapshotStore(Vec<CredentialDescriptor>);

impl StoreLike for ReadOnlySnapshotStore {
    fn reserve_incarnation(&self, _floor: u64) -> Result<u64, HaiderError> {
        Err(HaiderError::new(
            ErrorCode::StoreLocked,
            "read-only account snapshot cannot reserve an incarnation",
            false,
        ))
    }

    fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
        Ok(self.0.clone())
    }

    fn save(&self, _descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        Err(HaiderError::new(
            ErrorCode::StoreLocked,
            "read-only account snapshot cannot be mutated",
            true,
        ))
    }
}

impl AccountsProviderFactory {
    /// Unit-test constructor without a management snapshot (no catalog
    /// windows). Every daemon wiring uses `new_with_management`.
    #[cfg(test)]
    pub(crate) fn new(
        snapshot: AccountsSnapshot,
        vault: VaultProvision,
        builder: Arc<dyn AccountProviderBuilder>,
    ) -> Self {
        Self {
            snapshot,
            management: None,
            model_source: None,
            vault,
            builder,
            broker: None,
            gemini_cache_registry: Arc::default(),
            resilience: AccountsResilienceConfig::default(),
            resilience_catalog_scopes: HashMap::new(),
            quota_catalog_admitted: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_broker(
        snapshot: AccountsSnapshot,
        vault: VaultProvision,
        builder: Arc<dyn AccountProviderBuilder>,
        broker: CredentialBroker,
    ) -> Self {
        Self {
            snapshot,
            management: None,
            model_source: None,
            vault,
            builder,
            broker: Some(broker),
            gemini_cache_registry: Arc::default(),
            resilience: AccountsResilienceConfig::default(),
            resilience_catalog_scopes: HashMap::new(),
            quota_catalog_admitted: false,
        }
    }

    pub(crate) fn new_with_management(
        snapshot: AccountsSnapshot,
        management: ManagementSnapshot,
        vault: VaultProvision,
        builder: Arc<dyn AccountProviderBuilder>,
    ) -> Self {
        Self {
            snapshot,
            management: Some(management),
            model_source: None,
            vault,
            builder,
            broker: None,
            gemini_cache_registry: Arc::default(),
            resilience: AccountsResilienceConfig::default(),
            resilience_catalog_scopes: HashMap::new(),
            quota_catalog_admitted: false,
        }
    }

    pub(crate) fn with_broker_and_management(
        snapshot: AccountsSnapshot,
        management: ManagementSnapshot,
        vault: VaultProvision,
        builder: Arc<dyn AccountProviderBuilder>,
        broker: CredentialBroker,
    ) -> Self {
        Self {
            snapshot,
            management: Some(management),
            model_source: None,
            vault,
            builder,
            broker: Some(broker),
            gemini_cache_registry: Arc::default(),
            resilience: AccountsResilienceConfig::default(),
            resilience_catalog_scopes: HashMap::new(),
            quota_catalog_admitted: false,
        }
    }

    pub(crate) fn with_resilience(mut self, resilience: AccountsResilienceConfig) -> Self {
        self.resilience_catalog_scopes = resilience
            .fallback_chain
            .iter()
            .chain(resilience.promotion_targets.values())
            .map(|target| {
                (
                    target.provider.clone(),
                    self.catalog_owner_key(&target.provider),
                )
            })
            .collect();
        self.resilience = resilience;
        self
    }

    fn active_catalog_incarnation(&self, provider: &str) -> Option<(CredentialAlias, u64)> {
        self.snapshot
            .lock()
            .ok()?
            .iter()
            .find(|row| row.provider == provider && row.active)
            .map(|row| (row.alias.clone(), row.incarnation))
    }

    fn resilience_model_is_current(&self, profile: &ProviderSummaryWire, model: &str) -> bool {
        let permanent = profile.configured_models.iter().any(|row| row == model)
            || profile.static_models.iter().any(|row| row == model)
            || profile.model_details.iter().any(|row| {
                row.name == model
                    && matches!(
                        row.source,
                        Some(
                            haider_rpc::ModelDetailSourceWire::Static
                                | haider_rpc::ModelDetailSourceWire::Configured
                        )
                    )
            });
        permanent || self.resilience_scope_is_current(&profile.provider)
    }

    fn shared_summary_source_key(profile: &ProviderSummaryWire) -> Option<String> {
        let material = catalog_selection_material(
            &profile.provider,
            ProviderAuthRequirementWire::None,
            ProviderAuthRequirementWire::None,
            profile.api_family,
            profile.endpoint.as_deref(),
            None,
        )?;
        Some(blake3::hash(material.as_bytes()).to_hex().to_string())
    }

    fn catalog_owner_key(&self, provider: &str) -> Option<String> {
        let profile = self.provider_profile(provider);
        if let Some(scope) = profile
            .as_ref()
            .and_then(|profile| profile.catalog_scope.as_ref())
        {
            return Some(scope.source_key.as_ref().unwrap_or(&scope.key).clone());
        }
        self.unscoped_catalog_owner_key(provider, profile.as_ref())
    }

    fn unscoped_catalog_owner_key(
        &self,
        provider: &str,
        profile: Option<&ProviderSummaryWire>,
    ) -> Option<String> {
        if profile.is_some_and(|profile| {
            matches!(
                profile.catalog,
                haider_rpc::ProviderCatalogKindWire::Public
                    | haider_rpc::ProviderCatalogKindWire::Offline
            )
        }) {
            return Some(format!("public:{provider}"));
        }
        // Compatibility for injected/older management snapshots without the
        // additive producer key. Production scopes include origin and auth.
        self.active_catalog_incarnation(provider)
            .map(|(alias, incarnation)| format!("{alias}:{incarnation}"))
    }

    fn resilience_scope_is_current(&self, provider: &str) -> bool {
        let profile = self.provider_profile(provider);
        let current =
            if let Some(profile) = profile
                .as_ref()
                .filter(|profile| profile.catalog_scope.is_some())
            {
                if profile.catalog_scope.as_ref().is_some_and(|scope| {
                    scope.source_key.is_some() && scope.account_alias.is_none()
                }) {
                    Self::shared_summary_source_key(profile)
                } else {
                    self.snapshot.lock().ok().and_then(|rows| {
                        let descriptor = rows
                            .iter()
                            .find(|row| row.provider == provider && row.active);
                        Self::descriptor_catalog_key(profile, descriptor)
                    })
                }
            } else {
                self.unscoped_catalog_owner_key(provider, profile.as_ref())
            };
        self.resilience_catalog_scopes
            .get(provider)
            .is_some_and(|scope| scope.is_some() && *scope == current)
    }

    /// Shares the daemon's typed durable-catalog projection with per-turn
    /// adapters for capability enrichment. Turn admission separately reads
    /// the live management snapshot; a persisted selection is not proof that
    /// an authoritative remote catalog still serves that model.
    pub(crate) fn with_model_source(
        mut self,
        model_source: Arc<CachedProviderModelSource>,
    ) -> Self {
        self.model_source = Some(model_source);
        self
    }

    fn provider_profile(&self, provider: &str) -> Option<ProviderSummaryWire> {
        self.provider_profile_for_account(provider, None)
    }

    fn provider_profile_for_account(
        &self,
        provider: &str,
        alias: Option<&str>,
    ) -> Option<ProviderSummaryWire> {
        let mut view = self.management.as_ref()?.read()?;
        view.scope_catalog_for_account(provider, alias);
        view.providers
            .into_iter()
            .find(|profile| profile.provider == provider)
    }

    fn provider_profile_for_descriptor(
        &self,
        descriptor: &CredentialDescriptor,
    ) -> Option<ProviderSummaryWire> {
        let mut view = self.management.as_ref()?.read()?;
        let alias = Some(descriptor.alias.as_str());
        if view.catalog_uses_account_facts(&descriptor.provider) == Some(true)
            && view.catalog_key_for_account(&descriptor.provider, alias)
                != Some(ProviderModelCacheKey::for_account(
                    &descriptor.provider,
                    descriptor,
                ))
        {
            return None;
        }
        view.scope_catalog_for_account(&descriptor.provider, alias);
        view.providers
            .into_iter()
            .find(|profile| profile.provider == descriptor.provider)
    }

    fn serving_auth_for_summary(
        profile: &ProviderSummaryWire,
    ) -> Option<ProviderAuthRequirementWire> {
        Some(if profile.auth_methods.contains(&AuthMethod::OAuth) {
            ProviderAuthRequirementWire::OAuth
        } else if profile.auth_methods.contains(&AuthMethod::ApiKey) {
            ProviderAuthRequirementWire::ApiKey
        } else if profile.auth_methods.is_empty() {
            ProviderAuthRequirementWire::None
        } else {
            return None;
        })
    }

    /// Recompute the opaque producer coordinate for the actual credential,
    /// including inactive session-pinned aliases. Never borrow the active
    /// account's inventory just because both accounts use the same provider.
    fn descriptor_catalog_key(
        profile: &ProviderSummaryWire,
        descriptor: Option<&CredentialDescriptor>,
    ) -> Option<String> {
        profile.catalog_scope.as_ref()?;
        let auth = Self::serving_auth_for_summary(profile)?;
        let catalog_auth = if profile.catalog == haider_rpc::ProviderCatalogKindWire::Public
            || (profile.catalog == haider_rpc::ProviderCatalogKindWire::Adapter
                && profile.catalog_scope.as_ref().is_some_and(|scope| {
                    scope.source_key.is_some() && scope.account_alias.is_none()
                })
                && matches!(
                    haider_provider::provider_catalog_definition(&profile.provider),
                    haider_provider::ProviderCatalogDefinition::Public { .. }
                )) {
            ProviderAuthRequirementWire::None
        } else {
            auth
        };
        let material = catalog_selection_material(
            &profile.provider,
            catalog_auth,
            auth,
            profile.api_family,
            profile.endpoint.as_deref(),
            descriptor,
        )?;
        let derived = blake3::hash(material.as_bytes()).to_hex().to_string();
        // An injected transport may project a public catalog as Adapter. The
        // serving target is still independently derived from its descriptor.
        if profile.catalog == haider_rpc::ProviderCatalogKindWire::Adapter
            && matches!(
                haider_provider::provider_catalog_definition(&profile.provider),
                haider_provider::ProviderCatalogDefinition::Public { .. }
            )
            && profile
                .catalog_scope
                .as_ref()
                .is_some_and(|scope| scope.key != derived)
        {
            let material = catalog_selection_material(
                &profile.provider,
                ProviderAuthRequirementWire::None,
                auth,
                profile.api_family,
                profile.endpoint.as_deref(),
                descriptor,
            )?;
            let public = blake3::hash(material.as_bytes()).to_hex().to_string();
            if profile
                .catalog_scope
                .as_ref()
                .is_some_and(|scope| scope.key == public)
            {
                return Some(public);
            }
        }
        Some(derived)
    }

    fn resolved_catalog_key(&self, descriptor: &CredentialDescriptor) -> Option<String> {
        self.provider_profile_for_descriptor(descriptor)
            .and_then(|profile| Self::descriptor_catalog_key(&profile, Some(descriptor)))
    }

    fn automatic_model_selection(
        profile: &ProviderSummaryWire,
        model: &str,
        current: &haider_protocol::session::SessionMetadataV1,
    ) -> Option<(
        Option<String>,
        haider_protocol::output_budget::SessionOutputBudgetV1,
    )> {
        let authority =
            crate::model_select::ModelSelectionAuthority::new(None, Some(vec![profile.clone()]));
        // Automatic routing has already checked target availability and credentials.
        let selection = authority
            .validate_selection_with_status(&profile.provider, None, model)
            .ok()?;
        let budget = crate::session_hub::rpc::reapply_session_output_budget(current, &selection);
        let key = authority
            .model_catalog_key(&profile.provider, model)
            .or_else(|| authority.model_settings_catalog_key(&profile.provider, model, &budget))
            .or_else(|| {
                profile
                    .catalog_scope
                    .as_ref()
                    .filter(|scope| scope.source_key.is_some())
                    .and_then(|_| authority.quota_account_catalog_key(&profile.provider, model))
            });
        Some((key, budget))
    }

    fn admit_catalog_key(
        metadata: &haider_protocol::session::SessionMetadataV1,
        current: Option<String>,
    ) -> Result<(), HaiderError> {
        if metadata
            .model_catalog_key
            .as_ref()
            .is_some_and(|expected| current.as_ref() != Some(expected))
        {
            let mut error = HaiderError::new(
                ErrorCode::InvalidArgument,
                "saved catalog-derived model belongs to a retired account or endpoint; explicitly reselect a model",
                false,
            );
            error.details = Some(serde_json::json!({"requires_model_reselection": true,
                "provider": metadata.provider, "model": metadata.model}));
            return Err(error);
        }
        Ok(())
    }

    fn inventory_requires_current_producer(profile: &ProviderSummaryWire) -> bool {
        profile.catalog_scope.is_some()
            && (!profile.configured_models.is_empty()
                || (matches!(
                    profile.catalog,
                    haider_rpc::ProviderCatalogKindWire::Public
                        | haider_rpc::ProviderCatalogKindWire::Authenticated
                ) && profile.inventory_authority
                    == haider_rpc::ModelInventoryAuthorityWire::Authoritative))
    }

    /// Shared facts must match the configured source, independent of the
    /// serving account. The admitted target is checked separately by its key.
    fn inventory_source_is_current(profile: &ProviderSummaryWire, current: Option<&str>) -> bool {
        let Some(scope) = profile.catalog_scope.as_ref() else {
            return true;
        };
        if let Some(source) = scope.source_key.as_ref() {
            if scope.account_alias.is_none() {
                return Self::shared_summary_source_key(profile).as_ref() == Some(source);
            }
            return current == Some(source.as_str()) && current == Some(scope.key.as_str());
        }
        current == Some(scope.key.as_str())
    }

    fn admit_inventory_producer(
        profile: &ProviderSummaryWire,
        current: Option<&str>,
    ) -> Result<(), HaiderError> {
        if Self::inventory_requires_current_producer(profile)
            && !Self::inventory_source_is_current(profile, current)
        {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "model inventory belongs to a different account or endpoint; refresh models before using this selection",
                true,
            ));
        }
        Ok(())
    }

    /// Persistence is not catalog admission. This is shared by ordinary /
    /// recovered turns and attempt resolution, including retries that reuse
    /// an adapter. Only authoritative remote catalogs revoke a saved model;
    /// offline and custom/advisory passthrough behavior stays unchanged. Never
    /// silently canonicalize or replace the session's pinned selection.
    #[cfg(test)]
    fn admit_persisted_model(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<(), HaiderError> {
        self.admit_persisted_model_with_owner(metadata, None)
    }

    fn admit_persisted_model_with_owner(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        descriptor: Option<&CredentialDescriptor>,
    ) -> Result<(), HaiderError> {
        let summaries = match &self.management {
            Some(management) => {
                let mut view = management.read().ok_or_else(|| {
                    HaiderError::new(
                        ErrorCode::ProviderError,
                        "model inventory snapshot is unavailable",
                        true,
                    )
                })?;
                if let Some(descriptor) = descriptor
                    && view.catalog_uses_account_facts(&descriptor.provider) == Some(true)
                    && view.catalog_key_for_account(
                        &descriptor.provider,
                        Some(descriptor.alias.as_str()),
                    ) != Some(ProviderModelCacheKey::for_account(
                        &descriptor.provider,
                        descriptor,
                    ))
                {
                    return Err(HaiderError::new(
                        ErrorCode::ProviderError,
                        "model inventory belongs to a different account or endpoint; refresh models before using this selection",
                        true,
                    ));
                }
                let had_remote_rows = view.providers.iter().any(|summary| {
                    summary.provider == metadata.provider
                        && summary.inventory_authority
                            == haider_rpc::ModelInventoryAuthorityWire::Authoritative
                        && matches!(
                            summary.inventory,
                            haider_rpc::ModelInventoryWire::Fetched { .. }
                                | haider_rpc::ModelInventoryWire::Stale { .. }
                        )
                });
                view.scope_catalog_for_account(
                    &metadata.provider,
                    metadata.account_alias.as_deref(),
                );
                if had_remote_rows
                    && view.providers.iter().any(|summary| {
                        summary.provider == metadata.provider
                            && matches!(
                                summary.inventory,
                                haider_rpc::ModelInventoryWire::NeverFetched
                            )
                            && !summary.models.contains(&metadata.model)
                    })
                {
                    return Err(HaiderError::new(
                        ErrorCode::ProviderError,
                        "the saved model needs a catalog refresh for its selected account",
                        true,
                    ));
                }
                view.providers
            }
            // Test/injected factories may have no management authority.
            None => Vec::new(),
        };
        let profile = summaries
            .iter()
            .find(|summary| summary.provider == metadata.provider);
        if self.management.is_some() && profile.is_none() {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "provider was removed",
                false,
            ));
        }
        // Even an explicitly configured model can borrow fetched eligibility:
        // Configured providers share discovery availability, and authoritative
        // inventories require membership. Account and inventory snapshots are
        // published separately, so fence that eligibility against the actual
        // credential and route before using either snapshot's result.
        let borrows_inventory = profile.is_some_and(Self::inventory_requires_current_producer);
        if metadata.model_catalog_key.is_some() || borrows_inventory {
            let descriptors = self.snapshot.lock().map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "account snapshot is unavailable",
                    true,
                )
            })?;
            let descriptor = descriptors.iter().find(|row| {
                row.provider == metadata.provider
                    && metadata
                        .account_alias
                        .as_ref()
                        .map_or(row.active, |alias| row.alias.as_str() == alias)
            });
            let routed = profile.map(|profile| {
                let mut routed = profile.clone();
                if let Some(origin) = &metadata.provider_base_url {
                    routed.endpoint = Some(origin.clone());
                }
                routed
            });
            let current = routed
                .as_ref()
                .and_then(|profile| Self::descriptor_catalog_key(profile, descriptor));
            Self::admit_catalog_key(metadata, current.clone())?;
            if let Some(profile) = &routed {
                Self::admit_inventory_producer(profile, current.as_deref())?;
            }
        }

        if let Some(summary) = summaries.iter().find(|summary| {
            summary.provider == metadata.provider
                && !summary.model_is_selectable(metadata.model_coordinate())
        }) {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                summary
                    .selection_reason(Some(metadata.model_coordinate()))
                    .unwrap_or_else(|| "configured deployment requires a model-list fetch".into()),
                true,
            ));
        }
        let remote_authority = summaries.iter().any(|summary| {
            summary.provider == metadata.provider
                && matches!(
                    summary.catalog,
                    haider_rpc::ProviderCatalogKindWire::Public
                        | haider_rpc::ProviderCatalogKindWire::Authenticated
                )
                && summary.inventory_authority
                    == haider_rpc::ModelInventoryAuthorityWire::Authoritative
        });
        if !remote_authority {
            return Ok(());
        }
        let authority = crate::model_select::ModelSelectionAuthority::new(
            None,
            self.management.as_ref().map(|_| summaries),
        );
        // Only a recorded creation resolution can authorize a different saved
        // spelling. Legacy implicit aliases still require explicit reselection.
        let selection = authority
            .validate_selection_with_status(&metadata.provider, None, metadata.model_coordinate())
            .and_then(|selection| {
                if selection.model == metadata.model_coordinate() {
                    Ok(selection)
                } else {
                    Err(crate::model_select::SelectionRefusal::ModelUnknown {
                        provider: metadata.provider.clone(),
                        model: metadata.model.clone(),
                        inventory_age_ms: None,
                        suggestions: vec![selection.model],
                    })
                }
            });
        selection.map(|_| ()).map_err(|refusal| {
            let mut details = refusal.details();
            details["model"] = serde_json::json!(metadata.model);
            details["requires_model_reselection"] = serde_json::json!(true);
            let mut error = HaiderError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "Saved model `{}` for provider `{}` cannot be used: {}. \
                     Run `haider models --refresh {}`, then explicitly reselect a model \
                     with `haider session <session-id> config --model <provider/model>` \
                     or `/model` in the TUI.",
                    metadata.model,
                    metadata.provider,
                    refusal.message(),
                    metadata.provider,
                ),
                false,
            );
            error.details = Some(details);
            error
        })
    }

    /// A retry/rotation may serve a different account from the session default.
    /// This local admission scope must not change the durable session pin.
    fn admit_model_for_account(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        descriptor: &CredentialDescriptor,
    ) -> Result<(), HaiderError> {
        let mut scoped = metadata.clone();
        scoped.account_alias = Some(descriptor.alias.as_str().to_owned());
        self.admit_persisted_model_with_owner(&scoped, Some(descriptor))
    }

    fn model_context_window(
        &self,
        provider: &str,
        model: &str,
        account_alias: Option<&str>,
    ) -> Option<u64> {
        self.provider_profile_for_account(provider, account_alias)?
            .model_details
            .into_iter()
            .find(|detail| detail.name == model)
            .and_then(|detail| detail.context_window)
    }

    fn resolved_model_context_window(
        &self,
        descriptor: &CredentialDescriptor,
        model: &str,
    ) -> Option<u64> {
        self.provider_profile_for_descriptor(descriptor)?
            .model_details
            .into_iter()
            .find(|detail| detail.name == model)
            .and_then(|detail| detail.context_window)
    }

    #[cfg(test)]
    async fn resolve_compaction_promotion(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Option<haider_core::ProviderPairSwitchTarget> {
        self.resolve_compaction_promotion_with_web(
            metadata,
            None,
            crate::worker::WebCapabilityDegrade::default(),
        )
        .await
    }

    async fn resolve_compaction_promotion_with_web(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        current_account: Option<&CredentialDescriptor>,
        web_degrade: crate::worker::WebCapabilityDegrade,
    ) -> Option<haider_core::ProviderPairSwitchTarget> {
        let target = self.resilience.promotion_targets.get(&metadata.provider)?;
        if target.provider != metadata.provider {
            return None;
        }
        let model = target.model.as_ref()?.clone();
        let resolved = self
            .resolve_account(&target.provider, Some(&model), None)
            .await
            .ok()?;
        let target_profile = self.provider_profile_for_descriptor(&resolved.descriptor)?;
        if !target_profile.enabled
            || !matches!(
                target_profile.availability,
                ProviderAvailabilityWire::Available
            )
            || (matches!(
                target_profile.inventory,
                haider_rpc::ModelInventoryWire::Configured
            ) && matches!(
                target_profile.inventory_authority,
                haider_rpc::ModelInventoryAuthorityWire::Advisory
            ))
        {
            return None;
        }
        if !target_profile.models.contains(&model)
            || model == metadata.model
            || !self.resilience_model_is_current(&target_profile, &model)
        {
            return None;
        }
        let current_window = if let Some(descriptor) = current_account {
            self.resolved_model_context_window(descriptor, &metadata.model)
        } else {
            self.model_context_window(
                &metadata.provider,
                &metadata.model,
                metadata.account_alias.as_deref(),
            )
        }?;
        let has_signed_in_credential = self.snapshot.lock().ok().is_some_and(|rows| {
            rows.iter()
                .any(|row| row.provider == target.provider && row.active)
        });
        if !has_signed_in_credential {
            return None;
        }
        let target_window = self.resolved_model_context_window(&resolved.descriptor, &model)?;
        if target_window <= current_window {
            return None;
        }
        let mut target_metadata = metadata.clone();
        target_metadata.model = model.clone();
        target_metadata.resolved_model = None;
        let (model_catalog_key, output_budget) =
            Self::automatic_model_selection(&target_profile, &model, metadata)?;
        target_metadata.model_catalog_key = model_catalog_key.clone();
        target_metadata.max_tokens = output_budget.max_tokens;
        target_metadata.max_tokens_source = Some(output_budget.source);
        let tuning = provider_tuning_with_web_degrade(&target_metadata, web_degrade);
        let (provider, oauth_access_fingerprint) = self
            .build_attempt_provider(&resolved.descriptor, &target_metadata, &tuning)
            .await
            .ok()?;
        let capabilities = provider.capabilities().await;
        let provider_request_state = crate::worker::provider_derived_request_state(
            &target.provider,
            &capabilities,
            web_degrade,
        );
        let auth_scope = match provider.credential_surface() {
            haider_provider::ProviderCredentialSurface::Opaque => "opaque",
            haider_provider::ProviderCredentialSurface::ApiKey => "api_key",
            haider_provider::ProviderCredentialSurface::OAuthSubscriptionBearer => {
                "oauth_subscription"
            }
            haider_provider::ProviderCredentialSurface::CloudBearer => "cloud_bearer",
        }
        .to_owned();
        let next_resolver = AccountsAttemptResolver::new(
            self.clone(),
            target_metadata,
            tuning,
            oauth_access_fingerprint,
            false,
        )
        .with_quota_account(resolved.quota_account.clone())
        .with_web_degrade(web_degrade);
        Some(haider_core::ProviderPairSwitchTarget {
            model_catalog_key,
            output_budget: Some(output_budget),
            provider,
            account: resolved.descriptor.alias,
            account_incarnation: (resolved.descriptor.incarnation != 0)
                .then_some(resolved.descriptor.incarnation),
            quota_account: resolved.quota_account.clone(),
            provider_name: target.provider.clone(),
            model,
            context_window: Some(target_window),
            cached_input_is_subset: crate::worker::cached_input_is_subset_for_provider(
                &target.provider,
            ),
            provider_request_state,
            auth_scope,
            attempt_resolver: Some(Arc::new(next_resolver)),
            cause: haider_core::ProviderPairSwitchCause::CompactionGuard,
        })
    }

    /// Builds the adapter under an EXPLICIT tuning. W-B threads the tuning
    /// in rather than deriving it here, so one turn's web-capability degrade
    /// reaches every construction on that turn — the first attempt, an
    /// auth-refresh retry, and a rotation alike.
    fn build_provider(
        &self,
        descriptor: &CredentialDescriptor,
        credential: haider_accounts::SecretHandle,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        self.admit_model_for_account(metadata, descriptor)?;
        let mut profile = self.provider_profile_for_descriptor(descriptor);
        // Route overrides cannot transfer the original credential producer.
        let catalog_descriptor = descriptor;
        let mut routed_descriptor;
        let descriptor = if let Some(base_url) = metadata.provider_base_url.as_ref() {
            routed_descriptor = descriptor.clone();
            routed_descriptor.base_url = Some(base_url.clone());
            if let Some(profile) = profile.as_mut() {
                profile.endpoint = Some(base_url.clone());
            }
            &routed_descriptor
        } else {
            descriptor
        };
        let current = profile
            .as_ref()
            .and_then(|profile| Self::descriptor_catalog_key(profile, Some(catalog_descriptor)));
        Self::admit_catalog_key(metadata, current.clone())?;
        if let Some(profile) = &profile {
            Self::admit_inventory_producer(profile, current.as_deref())?;
        }
        let catalog_is_current = profile
            .as_ref()
            .is_none_or(|profile| Self::inventory_source_is_current(profile, current.as_deref()));
        if !catalog_is_current && let Some(profile) = profile.as_mut() {
            profile.model_details.retain(|row| {
                matches!(
                    row.source,
                    Some(
                        haider_rpc::ModelDetailSourceWire::Static
                            | haider_rpc::ModelDetailSourceWire::Configured
                    )
                )
            });
            profile
                .models
                .retain(|model| profile.model_details.iter().any(|row| &row.name == model));
            if profile
                .default_model
                .as_ref()
                .is_some_and(|model| !profile.models.contains(model))
            {
                profile.default_model = None;
            }
        }
        let catalog_model = self
            .model_source
            .as_ref()
            .filter(|_| catalog_is_current)
            .and_then(|source| {
                let inventory = source.inventory(&descriptor.provider);
                match inventory {
                    ProviderInventory::Fetched {
                        owner: Some(owner),
                        models,
                        ..
                    }
                    | ProviderInventory::Stale {
                        owner: Some(owner),
                        models,
                        ..
                    } if owner
                        == ProviderModelCacheKey::for_account(&descriptor.provider, descriptor)
                        || owner == ProviderModelCacheKey::public(&descriptor.provider) =>
                    {
                        Some(models)
                    }
                    _ => None,
                }
            })
            .and_then(|models| {
                models
                    .into_iter()
                    .find(|model| model.slug == metadata.model)
            });
        let provider = self.builder.build_tuned_with_cache(
            profile.as_ref(),
            descriptor,
            credential,
            &metadata.model,
            tuning,
            catalog_model.as_ref(),
            Arc::clone(&self.gemini_cache_registry),
        )?;
        if descriptor.provider == OPENAI_OAUTH_PROVIDER_NAME {
            let summary = descriptor.account_identity.as_ref().map_or_else(
                || {
                    let legacy = descriptor
                        .identity
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(512)
                        .collect::<String>();
                    let legacy = legacy.trim();
                    if legacy.is_empty() {
                        descriptor.alias.as_str().to_owned()
                    } else {
                        legacy.to_owned()
                    }
                },
                AccountIdentity::summary,
            );
            Ok(Arc::new(IdentityAnnotatedProvider {
                inner: provider,
                summary,
            }))
        } else {
            Ok(provider)
        }
    }

    /// G4a keyless resolution: an ENABLED custom chat-completions profile
    /// whose auth requirement is None (empty `auth_methods` on the wire
    /// summary) serves turns WITHOUT any stored credential — a synthesized
    /// descriptor at the profile origin plus a headerless construction
    /// handle. The
    /// provider id is also the synthetic account alias: custom-provider
    /// identity is the cache account scope even when no credential exists,
    /// so the v3 prompt-cache cohort has the same isolation inputs as a keyed
    /// custom provider. Default resolution uses this only after
    /// `CredentialMissing`; an admitted quota run can retain its observed
    /// credential-free target when another account becomes the default.
    fn keyless_descriptor(&self, provider: &str) -> Option<CredentialDescriptor> {
        if haider_provider::BUILTIN_PROVIDER_NAMES.contains(&provider) {
            return None;
        }
        let profile = self.provider_profile(provider)?;
        if !matches!(
            profile.api_family,
            ProviderApiFamilyWire::OpenAiChatCompletions | ProviderApiFamilyWire::AnthropicMessages
        ) || !profile.auth_methods.is_empty()
            || !profile.enabled
        {
            return None;
        }
        let base_url = profile.endpoint.clone()?;
        Some(CredentialDescriptor {
            incarnation: 0,
            credential_digest: None,
            alias: CredentialAlias::new(provider),
            provider: provider.to_owned(),
            base_url: Some(base_url),
            auth_method: AuthMethod::ApiKey,
            identity: "keyless local endpoint".to_owned(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
        })
    }

    fn keyless_account(
        &self,
        provider: &str,
    ) -> Option<(ResolvedAccount, haider_accounts::SecretHandle)> {
        let descriptor = self.keyless_descriptor(provider)?;
        let credential = keyless_construction_credential().ok()?;
        Some((
            ResolvedAccount {
                quota_account: None,
                descriptor,
                rotation: None,
            },
            credential,
        ))
    }

    fn is_captured_keyless_route(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> bool {
        if metadata.account_alias.is_some() || !metadata.resolved_route_seen {
            return false;
        }
        let Some(expected) = metadata.model_catalog_key.as_ref() else {
            return false;
        };
        if metadata
            .resolved_route_alias
            .as_deref()
            .is_some_and(|alias| alias != metadata.provider)
        {
            return false;
        }
        self.keyless_descriptor(&metadata.provider)
            .is_some_and(|descriptor| {
                self.resolved_catalog_key(&descriptor).as_ref() == Some(expected)
            })
    }

    fn resolve_keyless_provider(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
    ) -> Result<Option<ResolvedAccountProvider>, HaiderError> {
        let Some((resolved, credential)) = self.keyless_account(&metadata.provider) else {
            return Ok(None);
        };
        let model_catalog_key = self.resolved_catalog_key(&resolved.descriptor);
        let provider = self.build_provider(&resolved.descriptor, credential, metadata, tuning)?;
        Ok(Some(ResolvedAccountProvider {
            account: resolved,
            provider,
            model_catalog_key,
            oauth_access_fingerprint: None,
            active_no_auth: true,
        }))
    }

    async fn resolve_account(
        &self,
        provider: &str,
        model: Option<&str>,
        failure: Option<(CredentialAlias, RotationTrigger)>,
    ) -> Result<ResolvedAccount, HaiderError> {
        if let Some(broker) = &self.broker {
            return broker.resolve_account(provider, model, failure).await;
        }
        if failure.is_some() {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "live account rotation requires the account resolver service",
                false,
            ));
        }
        let descriptors = self
            .snapshot
            .lock()
            .map(|snapshot| snapshot.clone())
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "account snapshot is unavailable",
                    true,
                )
            })?;
        let VaultProvision::Available(vault) = &self.vault else {
            return Err(HaiderError::new(
                ErrorCode::CredentialMissing,
                "this platform has no supported secret vault",
                false,
            ));
        };
        let accounts = AccountStore::new_read_only(ReadOnlySnapshotStore(descriptors))?;
        let active = accounts
            .active_for_provider(provider)
            .cloned()
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::CredentialMissing,
                    format!("provider `{provider}` has no active credential"),
                    false,
                )
            })?;
        let policy = AutomaticAlternate {
            descriptors: accounts.list(),
            provider,
            model,
        };
        let resolver = Resolver::new(&accounts, vault.as_ref(), &policy);
        let descriptor = resolver.resolve_descriptor_for_provider_model(provider, model)?;
        let rotation = (descriptor.alias != active.alias).then(|| RotationEvent {
            provider: provider.to_owned(),
            from: active.alias,
            to: descriptor.alias.clone(),
            cause: match active.status {
                CredentialStatus::Limited { .. } => RotationCause::RateLimit,
                CredentialStatus::Expired
                | CredentialStatus::Revoked
                | CredentialStatus::Ok
                | CredentialStatus::NeedsAttention { .. } => RotationCause::Error,
            },
        });
        Ok(ResolvedAccount {
            quota_account: None,
            descriptor,
            rotation,
        })
    }

    async fn resolve_account_for_attempt(
        &self,
        provider: &str,
        model: Option<&str>,
        failure: (CredentialAlias, RotationTrigger),
        quota_account: Option<haider_core::UsageMeterAccount>,
    ) -> Result<ResolvedAccount, HaiderError> {
        match &self.broker {
            Some(broker) => {
                broker
                    .resolve_account_for_attempt(provider, model, failure, quota_account)
                    .await
            }
            None => self.resolve_account(provider, model, Some(failure)).await,
        }
    }

    async fn resolve_selected_account(
        &self,
        provider: &str,
        alias: &str,
    ) -> Result<ResolvedAccount, HaiderError> {
        if let Some(broker) = &self.broker {
            return broker.resolve_selected_account(provider, alias).await;
        }
        let descriptor = self
            .snapshot
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "account snapshot is unavailable",
                    true,
                )
            })?
            .iter()
            .find(|descriptor| descriptor.alias.as_str() == alias)
            .cloned()
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::CredentialMissing,
                    format!("selected account `{alias}` is unavailable"),
                    false,
                )
            })?;
        if descriptor.provider != provider {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "selected account does not belong to the session provider",
                false,
            ));
        }
        Ok(ResolvedAccount {
            quota_account: None,
            descriptor,
            rotation: None,
        })
    }

    /// The per-turn adapter plus its OAuth access fingerprint, taking the
    /// CREDENTIAL-FREE lane for an agent-owned account and the vault lane for
    /// every other one.
    ///
    /// Every secondary construction path — compaction promotion, rotation
    /// after a health failure, and the cross-provider fallback chain — funnels
    /// through here, so "an ACP-backed account never reaches the vault" is a
    /// property of the code rather than of one branch in `resolve_provider`.
    async fn build_attempt_provider(
        &self,
        descriptor: &CredentialDescriptor,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
    ) -> Result<(Arc<dyn Provider>, Option<[u8; 32]>), HaiderError> {
        let local = self
            .quota_construction_factory(metadata, Some(descriptor.alias.as_str()))
            .await?;
        local
            .as_ref()
            .unwrap_or(self)
            .build_attempt_provider_in_view(descriptor, metadata, tuning)
            .await
    }

    async fn build_attempt_provider_in_view(
        &self,
        descriptor: &CredentialDescriptor,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
    ) -> Result<(Arc<dyn Provider>, Option<[u8; 32]>), HaiderError> {
        self.admit_model_for_account(metadata, descriptor)?;
        if agent_owned_credential(descriptor) {
            return Ok((self.build_agent_owned_provider(descriptor, metadata)?, None));
        }
        let credential = self.resolve_secret(descriptor).await?;
        let oauth_access_fingerprint = (matches!(
            descriptor.provider.as_str(),
            KIMI_OAUTH_PROVIDER_NAME | OPENAI_OAUTH_PROVIDER_NAME | GROK_OAUTH_PROVIDER_NAME
        ) && descriptor.auth_method == AuthMethod::OAuth)
            .then(|| *blake3::hash(credential.expose_secret()).as_bytes());
        Ok((
            self.build_provider(descriptor, credential, metadata, tuning)?,
            oauth_access_fingerprint,
        ))
    }

    /// Builds the credential-free adapter for an agent-owned account.
    ///
    /// The catalog handed to the builder is the provider summary's — which is
    /// the AUTHENTICATED agent's own published list, written there by
    /// discovery. The session's workspace is part of the identity because the
    /// ACP session is opened against exactly that `cwd`.
    fn build_agent_owned_provider(
        &self,
        descriptor: &CredentialDescriptor,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        self.admit_model_for_account(metadata, descriptor)?;
        // Releasing a removed alias's supervised child is scoped by the LIVE
        // account list, so logging one Google account out drops exactly that
        // account's agent and lease and leaves every other alias's session
        // running.
        if let Ok(descriptors) = self.snapshot.lock() {
            let live = descriptors
                .iter()
                .map(|descriptor| descriptor.alias.clone())
                .collect();
            self.builder.retain_agent_owned_aliases(&live);
        }
        let profile = self.provider_profile_for_descriptor(descriptor);
        Self::admit_catalog_key(
            metadata,
            profile
                .as_ref()
                .and_then(|profile| Self::descriptor_catalog_key(profile, Some(descriptor))),
        )?;
        self.builder
            .build_agent_owned(profile.as_ref(), descriptor, &metadata.model, &metadata.cwd)
    }

    async fn resolve_secret(
        &self,
        descriptor: &CredentialDescriptor,
    ) -> Result<haider_accounts::SecretHandle, HaiderError> {
        if let Some(broker) = &self.broker {
            // The adapter sends this to the provider's real endpoint.
            broker.resolve_remote(descriptor).await
        } else if descriptor.auth_method == AuthMethod::OAuth {
            Err(HaiderError::new(
                ErrorCode::Unauthorized,
                "OAuth credential requires the auth-aware broker",
                false,
            ))
        } else {
            let VaultProvision::Available(vault) = &self.vault else {
                return Err(HaiderError::new(
                    ErrorCode::CredentialMissing,
                    "this platform has no supported secret vault",
                    false,
                ));
            };
            if !crate::oauth::api_key_descriptor_is_current(&self.snapshot, descriptor) {
                return Err(HaiderError::new(
                    ErrorCode::ProviderError,
                    "credential changed while resolving the account; retry",
                    true,
                ));
            }
            let secret = vault.resolve(&descriptor.alias)?;
            crate::oauth::validate_api_key_secret(descriptor, &secret)?;
            Ok(secret)
        }
    }

    async fn resolve_provider(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
    ) -> Result<ResolvedAccountProvider, HaiderError> {
        self.resolve_provider_in_scope(metadata, tuning, false)
            .await
    }

    async fn resolve_provider_in_scope(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: &ProviderTuning,
        quota_wait: bool,
    ) -> Result<ResolvedAccountProvider, HaiderError> {
        // Enablement is configuration, independent of the serving account.
        // Reject it before credential resolution, including keyless profiles.
        let summary = self
            .management
            .as_ref()
            .and_then(ManagementSnapshot::read)
            .and_then(|view| {
                view.providers
                    .into_iter()
                    .find(|summary| summary.provider == metadata.provider)
            });
        if summary.as_ref().is_some_and(|summary| !summary.enabled) {
            return Err(HaiderError::new(
                ErrorCode::ProviderError,
                "provider is disabled",
                true,
            ));
        }
        // Public model eligibility is also independent of credentials.
        // Authenticated catalogs wait for the actual serving account.
        if !quota_wait
            && summary.is_some_and(|summary| {
                summary.catalog == haider_rpc::ProviderCatalogKindWire::Public
            })
        {
            self.admit_persisted_model_with_owner(metadata, None)?;
        }
        if quota_wait && self.is_captured_keyless_route(metadata) {
            return self
                .resolve_keyless_provider(metadata, tuning)?
                .ok_or_else(lifecycle::pending_error);
        }
        let selected_alias = if quota_wait {
            crate::worker::quota_wait_account_alias(metadata)
        } else {
            metadata.account_alias.as_deref()
        };
        let selected = match selected_alias {
            Some(alias) => {
                self.resolve_selected_account(&metadata.provider, alias)
                    .await
            }
            None => {
                self.resolve_account(&metadata.provider, Some(&metadata.model), None)
                    .await
            }
        };
        let mut resolved = match selected {
            Ok(resolved) => resolved,
            Err(error) if error.code == ErrorCode::CredentialLimited => {
                let descriptor = self
                    .snapshot
                    .lock()
                    .ok()
                    .and_then(|snapshot| {
                        snapshot
                            .iter()
                            .find(|descriptor| {
                                descriptor.provider == metadata.provider
                                    && selected_alias.map_or(descriptor.active, |alias| {
                                        descriptor.alias.as_str() == alias
                                    })
                                    && haider_accounts::limited_usage_status_for_model(
                                        &descriptor.status,
                                        Some(&metadata.model),
                                        unix_ms_after(Duration::ZERO),
                                    )
                                    .is_some()
                            })
                            .cloned()
                    })
                    .ok_or(error)?;
                self.resolve_selected_account(&metadata.provider, descriptor.alias.as_str())
                    .await?
            }
            // G4a: no credential AT ALL for an auth-None custom profile is
            // the keyless case, not an error. Any other failure — including
            // CredentialMissing for a provider that DOES require auth —
            // propagates unchanged.
            Err(error)
                if selected_alias.is_none() && error.code == ErrorCode::CredentialMissing =>
            {
                return self
                    .resolve_keyless_provider(metadata, tuning)?
                    .ok_or(error);
            }
            Err(error) => return Err(error),
        };
        self.admit_model_for_account(metadata, &resolved.descriptor)?;
        // AGENT-OWNED CREDENTIAL. Google's Antigravity agent stores its own
        // OAuth material under this account's private `GEMINI_HOME`, so this
        // branch is taken BEFORE `resolve_secret`: there is no vault read, no
        // broker refresh, and no placeholder handle minted. Placing it after
        // the resolve would make "Haider holds no Google credential" a comment
        // instead of a property of the code path.
        if agent_owned_credential(&resolved.descriptor) {
            let model_catalog_key = self.resolved_catalog_key(&resolved.descriptor);
            let provider = self.build_agent_owned_provider(&resolved.descriptor, metadata)?;
            return Ok(ResolvedAccountProvider {
                account: resolved,
                provider,
                model_catalog_key,
                oauth_access_fingerprint: None,
                active_no_auth: false,
            });
        }
        let credential = match self.resolve_secret(&resolved.descriptor).await {
            Ok(credential) => credential,
            Err(error) => {
                if selected_alias.is_some() {
                    return Err(error);
                }
                let Some(trigger) = rotation_trigger_from_error(&error) else {
                    return Err(error);
                };
                if resolved.rotation.is_some() {
                    return Err(error);
                }
                resolved = self
                    .resolve_account_for_attempt(
                        &metadata.provider,
                        Some(&metadata.model),
                        (resolved.descriptor.alias.clone(), trigger),
                        resolved.quota_account.clone(),
                    )
                    .await?;
                self.resolve_secret(&resolved.descriptor).await?
            }
        };
        let oauth_access_fingerprint = (matches!(
            resolved.descriptor.provider.as_str(),
            KIMI_OAUTH_PROVIDER_NAME | OPENAI_OAUTH_PROVIDER_NAME | GROK_OAUTH_PROVIDER_NAME
        ) && resolved.descriptor.auth_method == AuthMethod::OAuth)
            .then(|| *blake3::hash(credential.expose_secret()).as_bytes());
        let model_catalog_key = self.resolved_catalog_key(&resolved.descriptor);
        let provider = self.build_provider(&resolved.descriptor, credential, metadata, tuning)?;
        Ok(ResolvedAccountProvider {
            account: resolved,
            provider,
            model_catalog_key,
            oauth_access_fingerprint,
            active_no_auth: false,
        })
    }
}

/// Decorates only the operator-facing ChatGPT model-entitlement rejection.
/// The summary is public descriptor metadata; token bytes never enter this
/// adapter or its error stream.
struct IdentityAnnotatedProvider {
    inner: Arc<dyn Provider>,
    summary: String,
}

impl std::fmt::Debug for IdentityAnnotatedProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IdentityAnnotatedProvider")
            .field("summary", &self.summary)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl Provider for IdentityAnnotatedProvider {
    fn idle_timeout(&self) -> Option<std::time::Duration> {
        self.inner.idle_timeout()
    }

    fn reports_raw_progress(&self) -> bool {
        self.inner.reports_raw_progress()
    }

    fn request_metadata_body_support(&self) -> haider_provider::RequestMetadataBodySupport {
        self.inner.request_metadata_body_support()
    }

    fn trusts_default_route_absence(&self) -> bool {
        self.inner.trusts_default_route_absence()
    }

    fn credential_surface(&self) -> haider_provider::ProviderCredentialSurface {
        self.inner.credential_surface()
    }

    fn usage_lane_dimensions(&self) -> haider_protocol::provider::UsageLaneDimensions {
        self.inner.usage_lane_dimensions()
    }

    fn rendered_cache_prefix_digests(
        &self,
        request: &TurnRequest,
    ) -> Option<haider_protocol::provider::PrefixDigests> {
        self.inner.rendered_cache_prefix_digests(request)
    }

    fn prepare_turn(&self, request: &TurnRequest) -> Option<PreparedTurn> {
        self.inner.prepare_turn(request)
    }

    fn prepare_turn_with_tools(
        &self,
        request: &TurnRequest,
        tools: &[ToolDefinition],
    ) -> Option<PreparedTurn> {
        self.inner.prepare_turn_with_tools(request, tools)
    }

    fn claim_prewarm(&self) -> bool {
        self.inner.claim_prewarm()
    }

    async fn prewarm(&self) {
        self.inner.prewarm().await;
    }

    async fn capabilities(&self) -> haider_protocol::provider::CapabilityDoc {
        self.inner.capabilities().await
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        annotate_provider_stream(self.inner.stream_turn(request).await, &self.summary)
    }

    async fn stream_prepared_turn(
        &self,
        request: TurnRequest,
        prepared: Option<PreparedTurn>,
    ) -> Result<ProviderStream, ProviderError> {
        annotate_provider_stream(
            self.inner.stream_prepared_turn(request, prepared).await,
            &self.summary,
        )
    }

    async fn stream_prepared_turn_ref(
        &self,
        request: &TurnRequest,
        prepared: Option<PreparedTurn>,
    ) -> Result<ProviderStream, ProviderError> {
        annotate_provider_stream(
            self.inner.stream_prepared_turn_ref(request, prepared).await,
            &self.summary,
        )
    }
}

fn annotate_provider_stream(
    result: Result<ProviderStream, ProviderError>,
    summary: &str,
) -> Result<ProviderStream, ProviderError> {
    let mut stream = result.map_err(|error| annotate_model_rejection(error, summary))?;
    let summary = summary.to_owned();
    let (sender, receiver) = mpsc::channel(32);
    let producer = tokio::spawn(async move {
        while let Some(item) = stream.recv().await {
            let item = item.map_err(|error| annotate_model_rejection(error, &summary));
            if sender.send(item).await.is_err() {
                break;
            }
        }
    });
    Ok(ProviderStream::owned(receiver, producer))
}

fn annotate_model_rejection(mut error: ProviderError, summary: &str) -> ProviderError {
    if error.message.contains("ChatGPT account") && !error.message.contains("account used:") {
        error.message = format!("{} (account used: {summary})", error.message);
    }
    error
}

struct AccountsAttemptResolver {
    factory: AccountsProviderFactory,
    metadata: haider_protocol::session::SessionMetadataV1,
    /// Trust is frozen with the turn exactly like the advertised tool pack.
    /// A cross-provider fallback cannot safely change this class mid-turn:
    /// core would otherwise retain the previous pair's capability pack.
    lockdown: bool,
    active_no_auth: bool,
    /// The tuning the turn RESOLVED with (W-B: including whether this pair
    /// may declare its provider-native web tools). A mid-turn rotation or
    /// auth-refresh rebuild must not silently re-enable a degraded
    /// capability, so the resolver replays this tuning verbatim.
    tuning: ProviderTuning,
    auth_refresh_attempted: AtomicBool,
    web_fallback_attempted: AtomicBool,
    oauth_access_fingerprint: Option<[u8; 32]>,
    web_degrade: crate::worker::WebCapabilityDegrade,
    /// Index of the chain entry that produced this lane. `None` means the
    /// turn started from session metadata and must locate that pair once.
    /// Carrying the cursor across hops makes traversal strictly no-wrap even
    /// when a provider occurs more than once with different models.
    fallback_cursor: Option<usize>,
    quota_account: StdMutex<Option<haider_core::UsageMeterAccount>>,
}

impl AccountsAttemptResolver {
    fn new(
        factory: AccountsProviderFactory,
        metadata: haider_protocol::session::SessionMetadataV1,
        tuning: ProviderTuning,
        oauth_access_fingerprint: Option<[u8; 32]>,
        active_no_auth: bool,
    ) -> Self {
        let profile = factory.provider_profile(&metadata.provider);
        let lockdown = if active_no_auth {
            crate::auto_hermetic::provider_policy_for_active(profile.as_ref(), true).is_lockdown()
        } else {
            profile.as_ref().is_some_and(|profile| {
                crate::auto_hermetic::provider_policy_for_active(Some(profile), false).is_lockdown()
            })
        };
        Self {
            factory,
            metadata,
            lockdown,
            active_no_auth,
            tuning,
            auth_refresh_attempted: AtomicBool::new(false),
            web_fallback_attempted: AtomicBool::new(false),
            oauth_access_fingerprint,
            web_degrade: crate::worker::WebCapabilityDegrade::default(),
            fallback_cursor: None,
            quota_account: StdMutex::new(None),
        }
    }

    fn with_web_degrade(mut self, web_degrade: crate::worker::WebCapabilityDegrade) -> Self {
        self.web_degrade = web_degrade;
        self
    }

    fn with_quota_account(mut self, account: Option<haider_core::UsageMeterAccount>) -> Self {
        self.quota_account = StdMutex::new(account);
        self
    }

    fn at_fallback_cursor(mut self, cursor: usize) -> Self {
        self.fallback_cursor = Some(cursor);
        self
    }

    fn current_quota_account(&self) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        self.quota_account
            .lock()
            .map(|account| account.clone())
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "request quota identity is unavailable",
                    false,
                )
            })
    }

    fn current_descriptor(&self, alias: &CredentialAlias) -> Option<CredentialDescriptor> {
        self.factory.snapshot.lock().ok().and_then(|snapshot| {
            snapshot
                .iter()
                .find(|descriptor| {
                    descriptor.alias == *alias && descriptor.provider == self.metadata.provider
                })
                .cloned()
        })
    }

    fn install_quota_account(
        &self,
        account: Option<haider_core::UsageMeterAccount>,
    ) -> Result<(), HaiderError> {
        *self.quota_account.lock().map_err(|_| {
            HaiderError::new(
                ErrorCode::Internal,
                "request quota identity is unavailable",
                false,
            )
        })? = account;
        Ok(())
    }
}

impl std::fmt::Debug for AccountsAttemptResolver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountsAttemptResolver")
            .field("provider", &self.metadata.provider)
            .field("model", &self.metadata.model)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl haider_core::ProviderAttemptResolver for AccountsAttemptResolver {
    async fn resolve(
        &self,
        current_account: &CredentialAlias,
        error: &haider_provider::ProviderError,
    ) -> Result<haider_core::ProviderAttemptDecision, HaiderError> {
        if let Some(current) = self.current_descriptor(current_account) {
            self.factory
                .admit_model_for_account(&self.metadata, &current)?;
        }
        if error.presentation.subcode.as_str() == "provider-web-tool-rejected"
            && self.tuning.web_tools
            && matches!(
                self.metadata.provider.as_str(),
                haider_provider::ANTHROPIC_PROVIDER_NAME
                    | haider_provider::ANTHROPIC_OAUTH_PROVIDER_NAME
            )
            && !self.web_fallback_attempted.swap(true, Ordering::AcqRel)
        {
            let resolved = self
                .factory
                .resolve_selected_account(&self.metadata.provider, current_account.as_str())
                .await?;
            let current = resolved.descriptor;
            let credential = self.factory.resolve_secret(&current).await?;
            let mut tuning = self.tuning.clone();
            tuning.web_tools = false;
            let provider =
                self.factory
                    .build_provider(&current, credential, &self.metadata, &tuning)?;
            self.install_quota_account(resolved.quota_account.clone())?;
            return Ok(haider_core::ProviderAttemptDecision::Fallback {
                provider,
                quota_account: resolved.quota_account,
                account: current.alias,
            });
        }
        // The no-auth endpoint alias is a construction scope, not a stored
        // credential. Its quota/rate failure cannot enter credential rotation.
        if self.active_no_auth
            && (error.kind == ProviderErrorKind::RateLimited
                || (error.kind == ProviderErrorKind::QuotaExhausted && error.usage_limit.is_some()))
        {
            return Ok(haider_core::ProviderAttemptDecision::Wait);
        }
        let trigger = match error.kind {
            ProviderErrorKind::RateLimited | ProviderErrorKind::QuotaExhausted
                if error.kind == ProviderErrorKind::RateLimited || error.usage_limit.is_some() =>
            {
                let until_ms = error
                    .usage_limit
                    .as_ref()
                    .map(|limit| {
                        limit
                            .resets_at_ms
                            .unwrap_or_else(|| unix_ms_after(Duration::from_secs(60)))
                    })
                    .or_else(|| {
                        error
                            .retry_after_ms
                            .map(|delay_ms| unix_ms_after(Duration::from_millis(delay_ms)))
                    });
                let Some(until_ms) = until_ms else {
                    return Ok(haider_core::ProviderAttemptDecision::Wait);
                };
                RotationTrigger::RateLimit {
                    until_ms,
                    window: error.usage_limit.as_ref().map(|limit| limit.window.clone()),
                    reset_unknown: error
                        .usage_limit
                        .as_ref()
                        .is_some_and(|limit| limit.resets_at_ms.is_none()),
                }
            }
            ProviderErrorKind::Authentication => {
                let resolved = self
                    .factory
                    .resolve_selected_account(&self.metadata.provider, current_account.as_str())
                    .await?;
                let current = resolved.descriptor;
                // G4b (LV2): the vertex gcloud-refresh credential recovers
                // in-turn exactly like OAuth — the broker re-mints its
                // token through the mocked/production shell-out once.
                if (current.auth_method == AuthMethod::OAuth
                    || crate::gcloud::is_gcloud_refresh_descriptor(&current))
                    && !self.auth_refresh_attempted.swap(true, Ordering::AcqRel)
                {
                    let Some(broker) = &self.factory.broker else {
                        return Ok(haider_core::ProviderAttemptDecision::Stop);
                    };
                    match broker
                        .refresh_after_auth_failure_remote(&current, self.oauth_access_fingerprint)
                        .await
                    {
                        Ok(credential) => {
                            let provider = self.factory.build_provider(
                                &current,
                                credential,
                                &self.metadata,
                                &self.tuning,
                            )?;
                            self.install_quota_account(resolved.quota_account.clone())?;
                            return Ok(haider_core::ProviderAttemptDecision::Retry {
                                provider,
                                quota_account: resolved.quota_account,
                                account: current.alias,
                            });
                        }
                        Err(refresh_error) => {
                            let Some(trigger) = rotation_trigger_from_error(&refresh_error) else {
                                return Ok(haider_core::ProviderAttemptDecision::Stop);
                            };
                            trigger
                        }
                    }
                } else {
                    RotationTrigger::AuthExpired
                }
            }
            ProviderErrorKind::RateLimited
            | ProviderErrorKind::PermissionDenied
            | ProviderErrorKind::Overloaded
            | ProviderErrorKind::ContextExceeded
            | ProviderErrorKind::InvalidRequest
            | ProviderErrorKind::NetworkUnavailable
            | ProviderErrorKind::Transport
            | ProviderErrorKind::MalformedFrame
            | ProviderErrorKind::InvalidUtf8
            | ProviderErrorKind::Internal
            | ProviderErrorKind::QuotaExhausted
            | ProviderErrorKind::StreamInterrupted
            | ProviderErrorKind::ConnectionConfiguration => {
                return Ok(haider_core::ProviderAttemptDecision::Wait);
            }
        };
        if self.metadata.account_alias.is_some() || self.metadata.provider_base_url.is_some() {
            if let RotationTrigger::RateLimit {
                until_ms,
                window,
                reset_unknown,
            } = &trigger
                && error.usage_limit.is_some()
                && let Some(broker) = &self.factory.broker
            {
                broker
                    .mark_limited(
                        current_account,
                        *until_ms,
                        window.clone(),
                        *reset_unknown,
                        self.current_quota_account()?,
                    )
                    .await?;
            }
            return Ok(haider_core::ProviderAttemptDecision::Wait);
        }
        let quota_account = self.current_quota_account()?;
        let resolution = self
            .factory
            .resolve_account_for_attempt(
                &self.metadata.provider,
                Some(&self.metadata.model),
                (current_account.clone(), trigger),
                quota_account.clone(),
            )
            .await;
        let resolved = match resolution {
            Ok(resolved) => resolved,
            // Rotation is an optimization over the provider's own failure, so
            // its bookkeeping must never be MORE fatal than the error that
            // triggered it: anything the resolver reports as retryable — a
            // limited alternate, but equally a transient descriptor-store
            // write — falls back to the ordinary retry/backoff path instead
            // of ending the turn.
            Err(error)
                if error.retryable
                    || error.code == ErrorCode::CredentialLimited
                    || error.code == ErrorCode::Unauthorized =>
            {
                return Ok(if error.retryable {
                    haider_core::ProviderAttemptDecision::Wait
                } else {
                    haider_core::ProviderAttemptDecision::Stop
                });
            }
            Err(error) => return Err(error),
        };
        if resolved.rotation.is_none()
            && haider_core::UsageMeterAccount::context_changed(
                quota_account.as_ref(),
                resolved.quota_account.as_ref(),
            )
        {
            let (provider, _) = self
                .factory
                .build_attempt_provider(&resolved.descriptor, &self.metadata, &self.tuning)
                .await?;
            self.install_quota_account(resolved.quota_account.clone())?;
            return Ok(haider_core::ProviderAttemptDecision::Retry {
                provider,
                account: resolved.descriptor.alias,
                quota_account: resolved.quota_account,
            });
        }
        let Some(rotation) = resolved.rotation else {
            return Ok(haider_core::ProviderAttemptDecision::Stop);
        };
        let (provider, _) = self
            .factory
            .build_attempt_provider(&resolved.descriptor, &self.metadata, &self.tuning)
            .await?;
        self.install_quota_account(resolved.quota_account.clone())?;
        Ok(haider_core::ProviderAttemptDecision::Rotate(
            haider_core::ResolvedProviderAttempt {
                provider,
                account: resolved.descriptor.alias,
                account_incarnation: (resolved.descriptor.incarnation != 0)
                    .then_some(resolved.descriptor.incarnation),
                quota_account: resolved.quota_account.clone(),
                rotation,
            },
        ))
    }

    async fn resolve_fallback(
        &self,
        _current_account: &CredentialAlias,
        error: &haider_provider::ProviderError,
    ) -> Result<haider_core::ProviderAttemptDecision, HaiderError> {
        if self.metadata.account_alias.is_some() || self.metadata.provider_base_url.is_some() {
            return Ok(haider_core::ProviderAttemptDecision::Stop);
        }
        if !matches!(
            error.kind,
            ProviderErrorKind::Authentication
                | ProviderErrorKind::RateLimited
                | ProviderErrorKind::Overloaded
                | ProviderErrorKind::QuotaExhausted
        ) {
            return Ok(haider_core::ProviderAttemptDecision::Stop);
        }
        // The provider identity is part of a lockdown turn's frozen
        // envelope (notably its one writable sandbox). Crossing providers
        // would either lift the ceiling or write into the wrong sandbox.
        if self.lockdown {
            return Ok(haider_core::ProviderAttemptDecision::Stop);
        }
        let chain = &self.factory.resilience.fallback_chain;
        let start = self.fallback_cursor.map_or_else(
            || {
                chain
                    .iter()
                    .position(|entry| entry.provider == self.metadata.provider)
            },
            Some,
        );
        let Some(start) = start else {
            return Ok(haider_core::ProviderAttemptDecision::Stop);
        };

        for (index, entry) in chain.iter().enumerate().skip(start.saturating_add(1)) {
            if entry.provider == self.metadata.provider {
                continue;
            }
            let resolved = match self
                .factory
                .resolve_account(&entry.provider, entry.model.as_deref(), None)
                .await
            {
                Ok(resolved) => resolved,
                Err(_) => continue,
            };
            let target_profile = self.factory.provider_profile_for_account(
                &entry.provider,
                Some(resolved.descriptor.alias.as_str()),
            );
            if target_profile.as_ref().is_some_and(|profile| {
                !profile.enabled
                    || profile.trust != haider_rpc::ProviderTrustWire::Full
                    || !matches!(profile.availability, ProviderAvailabilityWire::Available)
                    || (matches!(
                        profile.inventory,
                        haider_rpc::ModelInventoryWire::Configured
                    ) && matches!(
                        profile.inventory_authority,
                        haider_rpc::ModelInventoryAuthorityWire::Advisory
                    ))
            }) {
                continue;
            }
            let has_signed_in_credential = self.factory.snapshot.lock().ok().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.provider == entry.provider && row.active)
            });
            if !has_signed_in_credential {
                continue;
            }
            let model = match entry
                .model
                .clone()
                .filter(|model| {
                    target_profile.as_ref().map_or_else(
                        || {
                            self.factory.management.is_none()
                                && self.factory.resilience_scope_is_current(&entry.provider)
                        },
                        |profile| self.factory.resilience_model_is_current(profile, model),
                    )
                })
                .or_else(|| {
                    target_profile
                        .as_ref()
                        .and_then(|profile| profile.default_model.clone())
                }) {
                Some(model) if !model.trim().is_empty() => model,
                _ => continue,
            };
            if target_profile
                .as_ref()
                .is_some_and(|profile| !profile.models.contains(&model))
            {
                continue;
            }
            let resolved = match self
                .factory
                .resolve_account(&entry.provider, Some(&model), None)
                .await
            {
                Ok(resolved) => resolved,
                Err(_) => continue,
            };
            let target_profile = self
                .factory
                .provider_profile_for_descriptor(&resolved.descriptor);
            if target_profile
                .as_ref()
                .map_or(self.factory.management.is_some(), |profile| {
                    !profile.enabled
                        || profile.trust != haider_rpc::ProviderTrustWire::Full
                        || !matches!(profile.availability, ProviderAvailabilityWire::Available)
                        || !profile.models.contains(&model)
                        || !self.factory.resilience_model_is_current(profile, &model)
                        || (matches!(
                            profile.inventory,
                            haider_rpc::ModelInventoryWire::Configured
                        ) && matches!(
                            profile.inventory_authority,
                            haider_rpc::ModelInventoryAuthorityWire::Advisory
                        ))
                })
            {
                continue;
            }
            let mut metadata = self.metadata.clone();
            metadata.provider = entry.provider.clone();
            metadata.model = model.clone();
            metadata.resolved_model = None;
            let selection = match target_profile.as_ref() {
                Some(profile) => match AccountsProviderFactory::automatic_model_selection(
                    profile,
                    &model,
                    &self.metadata,
                ) {
                    Some(selection) => Some(selection),
                    None => continue,
                },
                None => None,
            };
            let model_catalog_key = selection.as_ref().and_then(|(key, _)| key.clone());
            let output_budget = selection.map(|(_, budget)| budget);
            metadata.model_catalog_key = model_catalog_key.clone();
            if let Some(budget) = output_budget {
                metadata.max_tokens = budget.max_tokens;
                metadata.max_tokens_source = Some(budget.source);
            }
            let tuning = provider_tuning_with_web_degrade(&metadata, self.web_degrade);
            let (provider, oauth_access_fingerprint) = match self
                .factory
                .build_attempt_provider(&resolved.descriptor, &metadata, &tuning)
                .await
            {
                Ok(built) => built,
                Err(_) => continue,
            };
            let capabilities = provider.capabilities().await;
            let provider_request_state = crate::worker::provider_derived_request_state(
                &entry.provider,
                &capabilities,
                self.web_degrade,
            );
            let auth_scope = match provider.credential_surface() {
                haider_provider::ProviderCredentialSurface::Opaque => "opaque",
                haider_provider::ProviderCredentialSurface::ApiKey => "api_key",
                haider_provider::ProviderCredentialSurface::OAuthSubscriptionBearer => {
                    "oauth_subscription"
                }
                haider_provider::ProviderCredentialSurface::CloudBearer => "cloud_bearer",
            }
            .to_owned();
            let context_window = self
                .factory
                .resolved_model_context_window(&resolved.descriptor, &model);
            let next_resolver = AccountsAttemptResolver::new(
                self.factory.clone(),
                metadata,
                tuning,
                oauth_access_fingerprint,
                false,
            )
            .with_quota_account(resolved.quota_account.clone())
            .with_web_degrade(self.web_degrade)
            .at_fallback_cursor(index);
            return Ok(haider_core::ProviderAttemptDecision::Switch(
                haider_core::ProviderPairSwitchTarget {
                    model_catalog_key,
                    output_budget,
                    provider,
                    account: resolved.descriptor.alias,
                    account_incarnation: (resolved.descriptor.incarnation != 0)
                        .then_some(resolved.descriptor.incarnation),
                    quota_account: resolved.quota_account.clone(),
                    provider_name: entry.provider.clone(),
                    model,
                    context_window,
                    cached_input_is_subset: crate::worker::cached_input_is_subset_for_provider(
                        &entry.provider,
                    ),
                    provider_request_state,
                    auth_scope,
                    attempt_resolver: Some(Arc::new(next_resolver)),
                    cause: haider_core::ProviderPairSwitchCause::FallbackChain,
                },
            ));
        }
        Ok(haider_core::ProviderAttemptDecision::Stop)
    }
}

struct ResolvedAccountProvider {
    account: ResolvedAccount,
    provider: Arc<dyn Provider>,
    model_catalog_key: Option<String>,
    oauth_access_fingerprint: Option<[u8; 32]>,
    active_no_auth: bool,
}

impl AccountsProviderFactory {
    /// Read current exact-account facts into a construction-only view. The
    /// returned retry resolver keeps the global source for its next read.
    async fn quota_construction_factory(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        alias: Option<&str>,
    ) -> Result<Option<Self>, HaiderError> {
        if !self.quota_catalog_admitted || metadata.model_catalog_key.is_none() {
            return Ok(None);
        }
        let Some(management) = &self.management else {
            return Ok(None);
        };
        let mut scoped = metadata.clone();
        scoped.account_alias = alias.map(str::to_owned);
        let current = management.for_quota_resolution(&scoped).await?;
        let mut local = self.clone();
        local.management = Some(current);
        local.quota_catalog_admitted = false;
        Ok(Some(local))
    }

    /// The one resolution body. `tuning` is the turn's explicit tuning —
    /// W-B's web-capability degrade is expressed there and nowhere else, so
    /// the native declaration, the auth-refresh rebuild, and the rotation
    /// rebuild all agree by construction.
    async fn resolve_turn_tuned(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: ProviderTuning,
        web_degrade: crate::worker::WebCapabilityDegrade,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        self.resolve_turn_tuned_in_scope(metadata, tuning, web_degrade, false)
            .await
    }

    async fn resolve_turn_tuned_in_scope(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        tuning: ProviderTuning,
        web_degrade: crate::worker::WebCapabilityDegrade,
        quota_wait: bool,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        // Admission in resolve_provider follows the actual serving account,
        // including a rotation away from the session's default account.
        // Keep the saved/public literal intact while every adapter, capability
        // lookup and retry on this turn uses the admitted catalog coordinate.
        let mut resolved_metadata = metadata.clone();
        if let Some(model) = &metadata.resolved_model {
            resolved_metadata.model = model.clone();
            resolved_metadata.resolved_model = None;
        }
        let metadata = &resolved_metadata;
        let alias = if quota_wait {
            crate::worker::quota_wait_account_alias(metadata)
        } else {
            metadata.account_alias.as_deref()
        };
        let local = self.quota_construction_factory(metadata, alias).await?;
        let construction = local.as_ref().unwrap_or(self);
        let ResolvedAccountProvider {
            account: resolved,
            provider,
            model_catalog_key,
            oauth_access_fingerprint,
            active_no_auth,
        } = if quota_wait {
            construction
                .resolve_provider_in_scope(metadata, &tuning, true)
                .await?
        } else {
            construction.resolve_provider(metadata, &tuning).await?
        };
        let rotation_budget_consumed = resolved.rotation.is_some();
        let context_window =
            construction.resolved_model_context_window(&resolved.descriptor, &metadata.model);
        let compaction_promotion =
            if metadata.account_alias.is_some() || metadata.provider_base_url.is_some() {
                None
            } else {
                let mut scoped = metadata.clone();
                scoped.account_alias = Some(resolved.descriptor.alias.as_str().to_owned());
                construction
                    .resolve_compaction_promotion_with_web(
                        &scoped,
                        Some(&resolved.descriptor),
                        web_degrade,
                    )
                    .await
            };
        Ok(crate::worker::ResolvedTurnProvider {
            model_catalog_key,
            provider,
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window,
            account_alias: Some(resolved.descriptor.alias.as_str().to_owned()),
            account_incarnation: (resolved.descriptor.incarnation != 0)
                .then_some(resolved.descriptor.incarnation),
            quota_account: resolved.quota_account.clone(),
            active_no_auth,
            initial_rotation: resolved.rotation,
            rotation_budget_consumed,
            attempt_resolver: self.broker.as_ref().map(|_| {
                Arc::new(
                    AccountsAttemptResolver::new(
                        self.clone(),
                        metadata.clone(),
                        tuning.clone(),
                        oauth_access_fingerprint,
                        active_no_auth,
                    )
                    .with_quota_account(resolved.quota_account.clone())
                    .with_web_degrade(web_degrade),
                ) as Arc<dyn haider_core::ProviderAttemptResolver>
            }),
            compaction_promotion,
        })
    }

    /// A refreshed quota record can free this model while another model is
    /// still limited. An unchanged record remains owned by the park's timer,
    /// including its jitter; unknown cooldown expiry remains a re-probe.
    fn current_quota_became_usable(
        status: &CredentialStatus,
        model: &str,
        parked_limit: Option<&haider_provider::UsageLimitInfo>,
        now_ms: u64,
    ) -> bool {
        let Some(parked_limit) = parked_limit else {
            return false;
        };
        let CredentialStatus::Limited {
            until_ms,
            window,
            reset_unknown,
            additional_windows,
        } = status
        else {
            return false;
        };
        if haider_accounts::limited_status_for_model(status, Some(model), now_ms).is_some() {
            return false;
        }
        let mut windows = std::iter::once((*until_ms, window.as_deref(), *reset_unknown)).chain(
            additional_windows
                .iter()
                .map(|extra| (extra.until_ms, extra.window.as_deref(), extra.reset_unknown)),
        );
        if windows.clone().any(|(_, window, unknown)| {
            unknown && haider_accounts::limited_window_covers_model(window, Some(model))
        }) {
            return false;
        }
        !windows.any(|(until_ms, window, unknown)| {
            window == Some(parked_limit.window.as_str())
                && match parked_limit.resets_at_ms {
                    Some(parked_until) => !unknown && until_ms == parked_until,
                    None => unknown,
                }
        })
    }
}

#[async_trait::async_trait]
impl crate::worker::ProviderFactory for AccountsProviderFactory {
    async fn quota_account(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        // A snapshot-only factory has no intake authority. Never infer a quota
        // context from its display descriptors.
        if self.broker.is_none() {
            return Ok(None);
        }
        let alias = metadata.account_alias.clone().or_else(|| {
            self.snapshot
                .lock()
                .ok()?
                .iter()
                .find(|descriptor| descriptor.provider == metadata.provider && descriptor.active)
                .map(|descriptor| descriptor.alias.as_str().to_owned())
        });
        let Some(alias) = alias else {
            return Ok(None);
        };
        Ok(self
            .resolve_selected_account(&metadata.provider, &alias)
            .await?
            .quota_account)
    }

    async fn quota_account_for_wait(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<Option<haider_core::UsageMeterAccount>, HaiderError> {
        if self.is_captured_keyless_route(metadata) {
            return Ok(None);
        }
        let mut scoped = metadata.clone();
        scoped.account_alias = crate::worker::quota_wait_account_alias(metadata).map(str::to_owned);
        self.quota_account(&scoped).await
    }

    async fn resolve_for_quota_resume(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        degrade: crate::worker::WebCapabilityDegrade,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        let mut admitted = self.clone();
        admitted.quota_catalog_admitted = metadata.model_catalog_key.is_some();
        admitted
            .resolve_turn_tuned_in_scope(
                metadata,
                provider_tuning_with_web_degrade(metadata, degrade),
                degrade,
                true,
            )
            .await
    }

    async fn record_usage_park(
        &self,
        account: &str,
        limit: &haider_provider::UsageLimitInfo,
        quota_account: Option<&haider_core::UsageMeterAccount>,
    ) -> Result<Option<CredentialStatus>, HaiderError> {
        let stored = self
            .snapshot
            .lock()
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::Internal,
                    "account snapshot is unavailable",
                    false,
                )
            })?
            .iter()
            .any(|descriptor| descriptor.alias.as_str() == account);
        if !stored {
            // A synthesized no-auth route has no account actor descriptor.
            return Ok(None);
        }
        if let Some(broker) = &self.broker {
            return broker
                .mark_limited(
                    &CredentialAlias::new(account),
                    limit
                        .resets_at_ms
                        .unwrap_or_else(|| unix_ms_after(Duration::from_secs(60))),
                    Some(limit.window.clone()),
                    limit.resets_at_ms.is_none(),
                    quota_account.cloned(),
                )
                .await;
        }
        Ok(self.snapshot.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.alias.as_str() == account)
                .map(|row| row.status.clone())
        }))
    }

    async fn parked_account_resume_cause(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        current_account: &str,
        parked_limit: Option<&haider_provider::UsageLimitInfo>,
        quota_account: Option<&haider_core::UsageMeterAccount>,
        health_at_park: Option<&CredentialStatus>,
    ) -> Option<haider_protocol::state::RunResumeCauseV1> {
        let mut descriptors = self.snapshot.lock().ok()?.clone();
        // An unstored execution route has no saved account to repair or
        // rotate. Explicit route selection is observed separately.
        if current_account == metadata.provider
            && !descriptors.iter().any(|row| {
                row.provider == metadata.provider && row.alias.as_str() == current_account
            })
        {
            return None;
        }
        let selection_changed = |rows: &[CredentialDescriptor]| {
            crate::worker::quota_wait_account_alias(metadata)
                .or_else(|| {
                    rows.iter()
                        .find(|row| row.provider == metadata.provider && row.active)
                        .map(|row| row.alias.as_str())
                })
                .is_some_and(|selected| selected != current_account)
        };
        if selection_changed(&descriptors) {
            return Some(haider_protocol::state::RunResumeCauseV1::Switch);
        }
        // A failed replacement can preserve the prior published descriptor.
        // Health-based resumption needs the current intake, not that older view.
        let quota_is_current = if self.broker.is_some() {
            let resolved = self
                .resolve_selected_account(&metadata.provider, current_account)
                .await
                .ok()?;
            descriptors = self.snapshot.lock().ok()?.clone();
            if selection_changed(&descriptors) {
                return Some(haider_protocol::state::RunResumeCauseV1::Switch);
            }
            haider_core::UsageMeterAccount::same_context(
                quota_account,
                resolved.quota_account.as_ref(),
            )
        } else {
            true
        };
        // A local re-authentication/status repair may clear the parked
        // account without changing its alias. Unknown-reset cooldown expiry
        // still belongs to the existing Reprobe timer, not this status path.
        if quota_is_current
            && descriptors.iter().any(|descriptor| {
                quota_account.is_some_and(|context| context.matches_descriptor(descriptor))
                    && health_at_park.is_none_or(|previous| previous != &descriptor.status)
                    && descriptor.provider == metadata.provider
                    && descriptor.alias.as_str() == current_account
                    && descriptor.status == CredentialStatus::Ok
            })
        {
            return Some(haider_protocol::state::RunResumeCauseV1::Reset);
        }
        if quota_is_current
            && descriptors.iter().any(|descriptor| {
                quota_account.is_some_and(|context| context.matches_descriptor(descriptor))
                    && health_at_park.is_none_or(|previous| previous != &descriptor.status)
                    && health_at_park
                        .is_none_or(|previous| matches!(previous, CredentialStatus::Limited { .. }))
                    && descriptor.provider == metadata.provider
                    && descriptor.alias.as_str() == current_account
                    && Self::current_quota_became_usable(
                        &descriptor.status,
                        &metadata.model,
                        parked_limit,
                        unix_ms_after(Duration::ZERO),
                    )
            })
        {
            return Some(haider_protocol::state::RunResumeCauseV1::Reset);
        }
        if metadata.account_alias.is_some() || metadata.provider_base_url.is_some() {
            return None;
        }
        if !descriptors
            .iter()
            .any(|row| row.provider == metadata.provider && row.alias.as_str() == current_account)
        {
            return None;
        }
        let mut confirmed = Vec::new();
        for descriptor in descriptors.iter().filter(|row| {
            row.provider == metadata.provider && row.alias.as_str() != current_account
        }) {
            if let Ok(resolved) = self
                .resolve_selected_account(&metadata.provider, descriptor.alias.as_str())
                .await
                && resolved.quota_account.is_some()
            {
                confirmed.push(resolved.descriptor);
            }
        }
        let policy = AutomaticAlternate {
            descriptors: &confirmed,
            provider: &metadata.provider,
            model: Some(&metadata.model),
        };
        matches!(
            policy.on_limited(&CredentialAlias::new(current_account), u64::MAX),
            RotationDecision::RotateTo(_)
        )
        .then_some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
    }

    fn limited_usage_limit(
        &self,
        provider: &str,
        alias: &str,
        model: &str,
    ) -> Option<haider_provider::UsageLimitInfo> {
        self.snapshot
            .lock()
            .ok()?
            .iter()
            .find(|descriptor| {
                descriptor.provider == provider && descriptor.alias.as_str() == alias
            })
            .and_then(|descriptor| {
                let now_ms = unix_ms_after(Duration::ZERO);
                let (until_ms, window, reset_unknown) =
                    haider_accounts::limited_usage_status_for_model(
                        &descriptor.status,
                        Some(model),
                        now_ms,
                    )?;
                let reset = (!reset_unknown
                    && until_ms.saturating_sub(now_ms) <= 31 * 24 * 60 * 60 * 1_000)
                    .then_some(until_ms);
                Some(haider_provider::UsageLimitInfo {
                    window: window.unwrap_or("unknown").to_owned(),
                    resets_at_ms: reset,
                    source: haider_provider::UsageLimitSource::Unknown,
                    credit_offer: false,
                })
            })
    }

    async fn resolve_for_usage_resume(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        degrade: crate::worker::WebCapabilityDegrade,
        account: &str,
        limit: &haider_provider::UsageLimitInfo,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        let same_selection = self.snapshot.lock().ok().is_some_and(|rows| {
            rows.iter().any(|row| {
                row.provider == metadata.provider && row.active && row.alias.as_str() == account
            })
        });
        if !same_selection
            || self
                .parked_account_resume_cause(metadata, account, Some(limit), None, None)
                .await
                != Some(haider_protocol::state::RunResumeCauseV1::AccountRotated)
        {
            return Err(unconfirmed_alternate_resume());
        }
        // Confirmation belongs to the alternate, regardless of whether the
        // waiting account has a committed, legacy or pending quota context.
        let Some(broker) = &self.broker else {
            return Err(unconfirmed_alternate_resume());
        };
        let Some(rotation) = broker
            .resolve_usage_alternate(metadata, account, limit)
            .await?
            .rotation
        else {
            return Err(unconfirmed_alternate_resume());
        };
        let mut resolved = self
            .resolve_turn_tuned(
                metadata,
                provider_tuning_with_web_degrade(metadata, degrade),
                degrade,
            )
            .await?;
        resolved.initial_rotation = Some(rotation);
        resolved.rotation_budget_consumed = true;
        Ok(resolved)
    }

    async fn resolve_for_turn(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        let web_degrade = crate::worker::WebCapabilityDegrade::default();
        self.resolve_turn_tuned(
            metadata,
            provider_tuning_with_web_degrade(metadata, web_degrade),
            web_degrade,
        )
        .await
    }

    /// W-B (decision 1, "local fallback on refusal"): once this session's
    /// Anthropic SERVER web tools have 400ed, the next turn on an Anthropic
    /// pair is built with `web_tools` CLEARED — no declaration, and the
    /// advertisement seam hands the model the local `web_fetch` instead. The
    /// latch is Anthropic-specific: a session that switches to another pair
    /// still gets that pair's own native web capability.
    async fn resolve_for_turn_with_web(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
        degrade: crate::worker::WebCapabilityDegrade,
    ) -> Result<crate::worker::ResolvedTurnProvider, HaiderError> {
        self.resolve_turn_tuned(
            metadata,
            provider_tuning_with_web_degrade(metadata, degrade),
            degrade,
        )
        .await
    }

    async fn reconcile_cache_scope(
        &self,
        session_id: &haider_protocol::ids::SessionId,
        provider: &str,
    ) {
        if provider != haider_provider::GEMINI_PROVIDER_NAME {
            let _ = self
                .gemini_cache_registry
                .delete_scope(session_id.as_str())
                .await;
        }
    }
}

fn rotation_trigger_from_error(error: &HaiderError) -> Option<RotationTrigger> {
    match error
        .details
        .as_ref()
        .and_then(|details| details.get("rotation_trigger"))
        .and_then(serde_json::Value::as_str)
    {
        Some("auth_expired") => Some(RotationTrigger::AuthExpired),
        Some("refresh_failed") => Some(RotationTrigger::RefreshFailed),
        _ => None,
    }
}

// ─────────────────────── startup receipt reconciliation ─────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DurableAccountMutation {
    Add,
    Remove,
}

#[derive(Debug, PartialEq, Eq)]
struct DurableAccountHead {
    command_id: String,
    revision: u64,
    mutation: DurableAccountMutation,
}

struct DurableAccountReceiptRows {
    login: Vec<LoginReceiptRow>,
    oauth_add: Vec<AccountAddReceiptRow>,
    remove: Vec<ManagementReceiptRow>,
}

impl DurableAccountReceiptRows {
    async fn load(store: &SqliteStoreHandle) -> Result<Self, HaiderError> {
        Ok(Self {
            login: store.login_receipts().await?,
            oauth_add: store.account_add_receipts().await?,
            remove: store
                .management_receipts(ACCOUNT_REMOVE_METHOD.to_owned())
                .await?,
        })
    }
}

fn record_durable_account_head(
    heads: &mut HashMap<String, DurableAccountHead>,
    alias: String,
    candidate: DurableAccountHead,
) -> Result<(), HaiderError> {
    match heads.entry(alias) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(candidate);
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let current = entry.get();
            if candidate.revision == current.revision
                && (candidate.command_id != current.command_id
                    || candidate.mutation != current.mutation)
            {
                return Err(HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "two account mutations share one management revision",
                    false,
                ));
            }
            if candidate.revision > current.revision {
                entry.insert(candidate);
            }
        }
    }
    Ok(())
}

/// Reconstructs the durable account lifecycle head for every alias.
///
/// Committed login/account.add receipts are durable adds; a committed
/// account.remove receipt is the corresponding durable tombstone. Receipts
/// remain replayable, so startup must select by the revision allocated in the
/// same transaction as each commit instead of treating every historical add
/// as current state.
async fn durable_account_heads(
    store: &SqliteStoreHandle,
) -> Result<HashMap<String, DurableAccountHead>, HaiderError> {
    let rows = DurableAccountReceiptRows::load(store).await?;
    durable_account_heads_from(store, &rows).await
}

async fn durable_account_heads_from(
    store: &SqliteStoreHandle,
    rows: &DurableAccountReceiptRows,
) -> Result<HashMap<String, DurableAccountHead>, HaiderError> {
    let mut heads = HashMap::new();
    for row in &rows.login {
        if row.state != "committed" {
            continue;
        }
        let identity: LoginIdentity = serde_json::from_str(&row.request_json).map_err(|error| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!(
                    "login receipt {} has undecodable request coordinates: {error}",
                    row.command_id
                ),
                false,
            )
        })?;
        let revision = match row.final_revision {
            Some(revision) => revision,
            None => {
                store
                    .lifecycle_ensure_committed_management_revision(
                        row.command_id.clone(),
                        "account.login_api".to_owned(),
                    )
                    .await?
            }
        };
        record_durable_account_head(
            &mut heads,
            identity.physical_alias,
            DurableAccountHead {
                command_id: row.command_id.clone(),
                revision,
                mutation: DurableAccountMutation::Add,
            },
        )?;
    }
    for row in &rows.oauth_add {
        if row.state != "committed" {
            continue;
        }
        let identity: OAuthReceiptIdentity =
            serde_json::from_str(&row.request_json).map_err(|error| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "OAuth account receipt {} has undecodable coordinates: {error}",
                        row.command_id
                    ),
                    false,
                )
            })?;
        let revision = match row.final_revision {
            Some(revision) => revision,
            None => {
                store
                    .lifecycle_ensure_committed_management_revision(
                        row.command_id.clone(),
                        "account.add".to_owned(),
                    )
                    .await?
            }
        };
        record_durable_account_head(
            &mut heads,
            committed_oauth_response(row, &identity)?
                .descriptor
                .alias
                .as_str()
                .to_owned(),
            DurableAccountHead {
                command_id: row.command_id.clone(),
                revision,
                mutation: DurableAccountMutation::Add,
            },
        )?;
    }
    for row in &rows.remove {
        if row.state != "committed" {
            continue;
        }
        let identity: RemoveIdentity =
            serde_json::from_str(&row.request_json).map_err(|error| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "account.remove receipt {} has undecodable request coordinates: {error}",
                        row.command_id
                    ),
                    false,
                )
            })?;
        let receipt: RemoveReceipt = row
            .response_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "committed account.remove receipt {} has no response",
                        row.command_id
                    ),
                    false,
                )
            })?;
        if receipt.removed_alias.as_str() != identity.alias {
            return Err(HaiderError::new(
                ErrorCode::StoreCorrupt,
                format!(
                    "committed account.remove receipt {} does not match its fenced alias",
                    row.command_id
                ),
                false,
            ));
        }
        let revision = row.final_revision.ok_or_else(|| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                "committed account.remove receipt has no final revision",
                false,
            )
        })?;
        record_durable_account_head(
            &mut heads,
            identity.alias,
            DurableAccountHead {
                command_id: row.command_id.clone(),
                revision,
                mutation: DurableAccountMutation::Remove,
            },
        )?;
    }
    Ok(heads)
}

/// The R10 step-10 `run_inner` startup phase: reconcile pending AND
/// committed login receipts against vault + descriptor truth.
///
/// - committed + descriptor present: nothing to do.
/// - committed + descriptor missing: re-add from the durable response
///   (self-heal; the Keychain may still hold the secret). Never steals the
///   provider's active slot from a later login.
/// - pending + descriptor present: finalize the receipt.
/// - pending + vault-only: resume the descriptor commit, then finalize.
/// - pending + neither: LEAVE PENDING — the same command with a fresh stage
///   completes it later ("neither waits for the same command with a fresh
///   stage"); restart wiped the staged secret by construction.
#[cfg(test)]
pub(crate) async fn reconcile_login_receipts(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
) -> Result<(), HaiderError> {
    let rows = DurableAccountReceiptRows::load(store).await?;
    let durable_heads = durable_account_heads_from(store, &rows).await?;
    let reserved = store
        .reserved_account_aliases()
        .await?
        .into_iter()
        .collect::<HashSet<_>>();
    reconcile_login_receipts_from(
        store,
        accounts,
        vault,
        &rows.login,
        &durable_heads,
        &reserved,
    )
    .await
}

async fn reconcile_login_receipts_from(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
    rows: &[LoginReceiptRow],
    durable_heads: &HashMap<String, DurableAccountHead>,
    reserved: &HashSet<String>,
) -> Result<(), HaiderError> {
    for row in rows {
        let identity: LoginIdentity = match serde_json::from_str(&row.request_json) {
            Ok(identity) => identity,
            Err(error) => {
                return Err(HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "login receipt {} has undecodable request coordinates: {error}",
                        row.command_id
                    ),
                    false,
                ));
            }
        };
        let alias = CredentialAlias::new(identity.physical_alias.clone());
        if reserved.contains(alias.as_str()) {
            continue;
        }
        match row.state.as_str() {
            "committed" => {
                if !durable_heads.get(alias.as_str()).is_some_and(|head| {
                    head.mutation == DurableAccountMutation::Add
                        && head.command_id == row.command_id
                }) {
                    continue;
                }
                let response: LoginReceiptResponse = match row
                    .response_json
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                {
                    Ok(Some(response)) => response,
                    Ok(None) | Err(_) => {
                        return Err(HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!(
                                "committed login receipt {} has no decodable response",
                                row.command_id
                            ),
                            false,
                        ));
                    }
                };
                if accounts.get(&alias).is_none() {
                    let mut descriptor = response.descriptor;
                    // Self-heal without stealing active from a later login.
                    descriptor.active =
                        accounts.active_for_provider(&descriptor.provider).is_none();
                    accounts.lifecycle_add(descriptor)?;
                }
                if row.final_revision.is_none() {
                    store
                        .lifecycle_ensure_committed_management_revision(
                            row.command_id.clone(),
                            "account.login_api".to_owned(),
                        )
                        .await?;
                }
            }
            "pending" => {
                if identity.replace_existing {
                    // An old descriptor is expected to exist throughout an
                    // in-place re-key, so neither descriptor nor vault
                    // presence proves which side of validation/replace a
                    // crash reached. Same-command retry with a fresh stage
                    // is the only unambiguous recovery.
                    continue;
                }
                if accounts.get(&alias).is_some() {
                    finalize_reconciled(store, accounts, &row.command_id, &alias).await?;
                    continue;
                }
                let VaultProvision::Available(vault) = vault else {
                    continue;
                };
                if vault.resolve(&alias).is_ok() {
                    let descriptor = descriptor_for(&identity, &alias, None, None);
                    accounts.lifecycle_add(descriptor)?;
                    finalize_reconciled(store, accounts, &row.command_id, &alias).await?;
                }
                // Neither: leave pending for a fresh-stage retry.
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn reconcile_oauth_add_receipts(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
) -> Result<(), HaiderError> {
    let rows = DurableAccountReceiptRows::load(store).await?;
    let durable_heads = durable_account_heads_from(store, &rows).await?;
    let reserved = store
        .reserved_account_aliases()
        .await?
        .into_iter()
        .collect::<HashSet<_>>();
    reconcile_oauth_add_receipts_from(
        store,
        accounts,
        vault,
        &rows.oauth_add,
        &durable_heads,
        &reserved,
    )
    .await
}

async fn reconcile_oauth_add_receipts_from(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
    rows: &[AccountAddReceiptRow],
    durable_heads: &HashMap<String, DurableAccountHead>,
    reserved: &HashSet<String>,
) -> Result<(), HaiderError> {
    for row in rows {
        let identity: OAuthReceiptIdentity =
            serde_json::from_str(&row.request_json).map_err(|error| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "OAuth account receipt {} has undecodable coordinates: {error}",
                        row.command_id
                    ),
                    false,
                )
            })?;
        let provider = identity.provider().to_owned();
        let alias = CredentialAlias::new(identity.alias());
        let target_published = matches!(&identity, OAuthReceiptIdentity::Add(identity) if identity.recovery_target.is_some());
        let is_import = matches!(identity, OAuthReceiptIdentity::Import(_));
        // Normalize an interrupted write from a build that did not publish
        // its target before staging. Keep an unwritten stage pending for BOTH
        // readers, even when the original requested row still exists. Startup
        // keeps a published target; only explicit retry may select another row.
        if row.state == "pending"
            && !target_published
            && !is_import
            && let VaultProvision::Available(vault) = vault
            && let Ok(staged) = vault.resolve(&oauth_staging_alias(&row.command_id))
        {
            let bundle = haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(
                staged.expose_secret(),
            ))?;
            let target = match staged_oauth_add_target(
                vault.as_ref(),
                accounts,
                &row.command_id,
                &provider,
                &alias,
                false,
            )? {
                StagedOAuthAdd::Wrote(target) => target,
                StagedOAuthAdd::NotYetWritten => {
                    let target = oauth_alias_for_identity(accounts, &provider, &alias, &bundle);
                    if target == alias
                        && relogin_is_different_account(accounts, &provider, &alias, &bundle)
                    {
                        next_free_account_alias_excluding(accounts, &provider, reserved)?
                    } else {
                        target
                    }
                }
                StagedOAuthAdd::NotStaged => continue,
            };
            store
                .lifecycle_prepare_account_add_target(
                    row.command_id.clone(),
                    target.as_str().to_owned(),
                )
                .await?;
            if reserved.contains(target.as_str()) {
                continue;
            }
        }
        // Pending/staged receipts still use the request and staged bundle.
        // Only a committed response proves where the write landed.
        if row.state == "pending" && reserved.contains(alias.as_str()) {
            continue;
        }
        match row.state.as_str() {
            "committed" => {
                let response = committed_oauth_response(row, &identity)?;
                let alias = &response.descriptor.alias;
                if reserved.contains(alias.as_str()) {
                    continue;
                }
                if !durable_heads.get(alias.as_str()).is_some_and(|head| {
                    head.mutation == DurableAccountMutation::Add
                        && head.command_id == row.command_id
                }) {
                    continue;
                }
                if accounts.get(alias).is_none() {
                    let mut descriptor = response.descriptor;
                    descriptor.active =
                        accounts.active_for_provider(&descriptor.provider).is_none();
                    accounts.lifecycle_add(descriptor)?;
                }
                if row.final_revision.is_none() {
                    store
                        .lifecycle_ensure_committed_management_revision(
                            row.command_id.clone(),
                            "account.add".to_owned(),
                        )
                        .await?;
                }
            }
            "pending" if accounts.get(&alias).is_some() && !is_import => {
                // A staged interactive add (identity match or different-account
                // retarget) wrote ANOTHER alias; the requested one is untouched.
                if let VaultProvision::Available(vault) = vault {
                    match staged_oauth_add_target(
                        vault.as_ref(),
                        accounts,
                        &row.command_id,
                        &provider,
                        &alias,
                        target_published,
                    )? {
                        StagedOAuthAdd::Wrote(target) => {
                            if !restore_staged_oauth_target(
                                accounts,
                                vault.as_ref(),
                                &target,
                                &provider,
                                durable_heads,
                            )? {
                                continue;
                            }
                            finalize_oauth_reconciled(store, accounts, &row.command_id, &target)
                                .await?;
                            let _ = vault.lifecycle_delete(&oauth_staging_alias(&row.command_id));
                            continue;
                        }
                        StagedOAuthAdd::NotYetWritten => continue,
                        StagedOAuthAdd::NotStaged => {}
                    }
                }
                if target_published {
                    continue;
                }
                finalize_oauth_reconciled(store, accounts, &row.command_id, &alias).await?;
            }
            // A replacement import starts with a live descriptor and bundle,
            // so startup cannot distinguish "claimed, no vault write" from
            // "new bundle durable, descriptor write pending" using the
            // deliberately secret-free `{source,alias,provider}` receipt.
            // Leave it pending for same-command retry, which compares the
            // daemon-read source against the current bundle and safely
            // completes either side of that boundary.
            "pending" if accounts.get(&alias).is_some() && is_import => {}
            "pending" => {
                let VaultProvision::Available(vault) = vault else {
                    continue;
                };
                if !is_import {
                    match staged_oauth_add_target(
                        vault.as_ref(),
                        accounts,
                        &row.command_id,
                        &provider,
                        &alias,
                        target_published,
                    )? {
                        StagedOAuthAdd::Wrote(target) => {
                            if !restore_staged_oauth_target(
                                accounts,
                                vault.as_ref(),
                                &target,
                                &provider,
                                durable_heads,
                            )? {
                                continue;
                            }
                            finalize_oauth_reconciled(store, accounts, &row.command_id, &target)
                                .await?;
                            let _ = vault.lifecycle_delete(&oauth_staging_alias(&row.command_id));
                            continue;
                        }
                        StagedOAuthAdd::NotYetWritten => continue,
                        StagedOAuthAdd::NotStaged => {}
                    }
                }
                if target_published {
                    continue;
                }
                let Ok(stored) = vault.resolve(&alias) else {
                    // Browser state and ready refs die on restart. The pending
                    // semantic command may resume only with a fresh flow.
                    continue;
                };
                let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())?;
                if bundle.provider_id != provider {
                    return Err(HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        format!(
                            "OAuth account receipt {} provider does not match vault bundle",
                            row.command_id
                        ),
                        false,
                    ));
                }
                let active = accounts.get(&alias).map_or_else(
                    || accounts.active_for_provider(&provider).is_none(),
                    |descriptor| descriptor.active,
                );
                let descriptor = oauth_descriptor_for(&provider, &alias, &bundle, active);
                if accounts.get(&alias) != Some(&descriptor) {
                    // Observation-only scans preserve the existing durable
                    // descriptor and publish no new credential generation.
                    if accounts.get(&alias).is_some() {
                        accounts.lifecycle_replace(descriptor)?;
                    } else {
                        accounts.lifecycle_add(descriptor)?;
                    }
                }
                finalize_oauth_reconciled(store, accounts, &row.command_id, &alias).await?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Where a pending interactive add that STAGED its bundle actually landed.
enum StagedOAuthAdd {
    /// No stage: the add targeted its requested alias.
    NotStaged,
    /// Staged, but no row holds the staged bundle yet: leave the receipt
    /// pending for a same-command replay (the stage sweep bounds it).
    NotYetWritten,
    /// Staged and durable in this row.
    Wrote(CredentialAlias),
}

/// Finds the row whose vaulted bundle is the one staged for `command_id`
/// using a constant-time comparison of the complete canonical payload. A
/// published target excludes other rows even when their saved values match.
/// Unfinished writes retain their stage; only secret-free aliases leave here.
fn staged_oauth_add_target(
    vault: &dyn Vault,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    command_id: &str,
    provider: &str,
    recovery_alias: &CredentialAlias,
    target_published: bool,
) -> Result<StagedOAuthAdd, HaiderError> {
    let staged = match vault.resolve(&oauth_staging_alias(command_id)) {
        Ok(staged) => staged,
        Err(error) if error.code == ErrorCode::CredentialMissing => {
            return Ok(StagedOAuthAdd::NotStaged);
        }
        Err(error) => return Err(error),
    };
    let Ok(staged) =
        haider_accounts::OAuthTokenBundleV1::decode(oauth_stage_payload(staged.expose_secret()))
    else {
        return Ok(StagedOAuthAdd::NotYetWritten);
    };
    let staged_payload = staged.encode()?;
    let missing = accounts
        .get(recovery_alias)
        .is_none()
        .then_some(recovery_alias);
    for alias in accounts
        .list()
        .iter()
        .filter(|row| row.provider == provider && row.auth_method == AuthMethod::OAuth)
        .map(|row| &row.alias)
        .chain(missing)
        .filter(|alias| !target_published || *alias == recovery_alias)
    {
        let Ok(stored) = vault.resolve(alias) else {
            continue;
        };
        let Ok(stored) = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret()) else {
            continue;
        };
        if stored.provider_id == provider
            && stored.provider_id == staged.provider_id
            // A stable identity, access value or generation can be reused by
            // another write. Only the complete staged payload proves this
            // command's refresh, lifecycle, identity and provenance data is
            // durable. Canonical encoding includes every accepted bundle field.
            && bool::from(stored.encode()?.as_slice().ct_eq(staged_payload.as_slice()))
        {
            return Ok(StagedOAuthAdd::Wrote(alias.clone()));
        }
    }
    Ok(StagedOAuthAdd::NotYetWritten)
}

/// A matching staged write can restore a missing projection, but cannot undo a
/// durable removal. Explicit same-command retry can still complete a newer add.
fn restore_staged_oauth_target(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &dyn Vault,
    alias: &CredentialAlias,
    provider: &str,
    heads: &HashMap<String, DurableAccountHead>,
) -> Result<bool, HaiderError> {
    let existing = accounts.get(alias);
    if existing.is_none()
        && heads
            .get(alias.as_str())
            .is_some_and(|head| head.mutation == DurableAccountMutation::Remove)
    {
        return Ok(false);
    }
    let active = existing.map_or_else(
        || accounts.active_for_provider(provider).is_none(),
        |row| row.active,
    );
    let stored = vault.resolve(alias)?;
    let bundle = haider_accounts::OAuthTokenBundleV1::decode(stored.expose_secret())?;
    let descriptor = oauth_descriptor_for(provider, alias, &bundle, active);
    if existing.is_some() {
        // The key may have reached disk before the old row's health/identity
        // projection. Replacement keeps its label, creation time and selection.
        accounts.lifecycle_replace(descriptor)?;
    } else {
        accounts.lifecycle_add(descriptor)?;
    }
    Ok(true)
}

async fn reconcile_remove_receipts(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
) -> Result<(), HaiderError> {
    for row in store.account_remove_receipts().await? {
        let alias = CredentialAlias::new(row.alias);
        if let Some(descriptor) = accounts.get(&alias) {
            if descriptor.provider != row.provider {
                return Err(HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!(
                        "pending remove receipt {} reserved an alias for the wrong provider",
                        row.receipt.command_id
                    ),
                    false,
                ));
            }
            accounts.lifecycle_remove(&alias)?;
        }
        let VaultProvision::Available(vault) = vault else {
            continue;
        };
        let vault = Arc::clone(vault);
        let alias_for_delete = alias.clone();
        let deleted =
            tokio::task::spawn_blocking(move || vault.lifecycle_delete(&alias_for_delete)).await;
        if !matches!(deleted, Ok(Ok(()))) {
            // Keep both the pending receipt and durable reservation. Ready may
            // proceed, but add/login stays fenced and same-command remove
            // retries this idempotent deletion.
            continue;
        }
        let replacement_active_alias = accounts
            .active_for_provider(&row.provider)
            .map(|descriptor| descriptor.alias.clone());
        store
            .lifecycle_finalize_account_remove_receipt(
                row.receipt.command_id,
                RemoveReceipt {
                    removed_alias: alias,
                    replacement_active_alias,
                },
            )
            .await?;
    }
    // The committed receipt is the durable delete paired with the add
    // receipts above. Apply only the lifecycle head: an older remove cannot
    // erase a later re-add of the same alias, and no neighboring alias is
    // selected by the revision fence.
    for (alias, head) in durable_account_heads(store).await? {
        if head.mutation == DurableAccountMutation::Remove {
            let alias = CredentialAlias::new(alias);
            if accounts.get(&alias).is_some() {
                accounts.lifecycle_remove(&alias)?;
            }
        }
    }
    Ok(())
}

async fn reconcile_set_active_receipts(
    store: &SqliteStoreHandle,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
) -> Result<(), HaiderError> {
    for row in store
        .management_receipts(ACCOUNT_SET_ACTIVE_METHOD.to_owned())
        .await?
    {
        if row.state == "committed" {
            if row.final_revision.is_none() {
                store
                    .lifecycle_ensure_committed_management_revision(
                        row.command_id,
                        ACCOUNT_SET_ACTIVE_METHOD.to_owned(),
                    )
                    .await?;
            }
            continue;
        }
        let identity: SetActiveIdentity =
            serde_json::from_str(&row.request_json).map_err(|error| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!("pending set-active identity is invalid: {error}"),
                    false,
                )
            })?;
        let recovery: SetActiveRecovery = row
            .recovery_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "pending set-active receipt has no recovery coordinates",
                    false,
                )
            })?;
        let alias = CredentialAlias::new(identity.alias);
        let Some(descriptor) = accounts.get(&alias) else {
            continue;
        };
        if descriptor.provider != recovery.provider {
            return Err(HaiderError::new(
                ErrorCode::StoreCorrupt,
                "pending set-active alias changed provider",
                false,
            ));
        }
        accounts.lifecycle_select(&alias)?;
        let descriptor = accounts.get(&alias).cloned().ok_or_else(|| {
            HaiderError::new(
                ErrorCode::StoreCorrupt,
                "set-active reconciliation lost the selected descriptor",
                false,
            )
        })?;
        store
            .lifecycle_finalize_management_receipt(
                row.command_id,
                ACCOUNT_SET_ACTIVE_METHOD.to_owned(),
                SetActiveReceipt {
                    descriptor,
                    prior_alias: recovery.prior_alias,
                },
            )
            .await?;
    }
    Ok(())
}

async fn reconcile_provider_receipts(
    store: &SqliteStoreHandle,
    profile_id: &str,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &mut ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Result<(), HaiderError> {
    let rows = store.provider_management_receipts().await?;
    let mut latest_existence_mutation = HashMap::new();
    let mut latest_removal = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let provider = match row.method.as_str() {
            PROVIDER_CONFIGURE_METHOD => {
                let identity: ProviderConfigureIdentity = serde_json::from_str(&row.request_json)
                    .map_err(|error| {
                    HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        format!("provider-configure identity is invalid: {error}"),
                        false,
                    )
                })?;
                Some(identity.input.provider)
            }
            PROVIDER_REMOVE_METHOD => {
                let identity: ProviderRemoveIdentity = serde_json::from_str(&row.request_json)
                    .map_err(|error| {
                        HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!("provider-remove identity is invalid: {error}"),
                            false,
                        )
                    })?;
                latest_removal.insert(identity.provider.clone(), index);
                Some(identity.provider)
            }
            ACCOUNT_SET_DEFAULT_MODEL_METHOD | PROVIDER_SET_TRUST_METHOD => None,
            _ => {
                return Err(HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!("unexpected provider management method `{}`", row.method),
                    false,
                ));
            }
        };
        if let Some(provider) = provider {
            latest_existence_mutation.insert(provider, index);
        }
    }

    for (index, row) in rows.into_iter().enumerate() {
        if row.state == "committed" {
            if row.final_revision.is_none() {
                store
                    .lifecycle_ensure_committed_management_revision(
                        row.command_id.clone(),
                        row.method.clone(),
                    )
                    .await?;
            }
            if row.method == PROVIDER_SET_TRUST_METHOD {
                let identity: ProviderSetTrustIdentity = serde_json::from_str(&row.request_json)
                    .map_err(|error| {
                        HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!("committed provider-trust identity is invalid: {error}"),
                            false,
                        )
                    })?;
                if latest_removal
                    .get(&identity.provider)
                    .is_none_or(|removed| *removed <= index)
                {
                    providers.lifecycle_publish_trust(&identity.provider, identity.trust);
                }
            }
            if row.method == PROVIDER_REMOVE_METHOD {
                let identity: ProviderRemoveIdentity = serde_json::from_str(&row.request_json)
                    .map_err(|error| {
                        HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!("provider-remove identity is invalid: {error}"),
                            false,
                        )
                    })?;
                if latest_existence_mutation.get(&identity.provider) == Some(&index) {
                    providers.lifecycle_reconcile_remove(&identity.provider)?;
                }
            }
            continue;
        }
        let (profile, revision_unchanged, recovered_catalog, catalog_producer, auth_change) =
            match row.method.as_str() {
                ACCOUNT_SET_DEFAULT_MODEL_METHOD => {
                    let identity: SetDefaultModelIdentity = serde_json::from_str(&row.request_json)
                        .map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("pending default-model identity is invalid: {error}"),
                                false,
                            )
                        })?;
                    let profile = if let Some(json) = row.recovery_json.as_deref() {
                        let recovery: SetDefaultModelRecovery = serde_json::from_str(json)
                            .map_err(|error| {
                                HaiderError::new(
                                    ErrorCode::StoreCorrupt,
                                    format!("pending default-model recovery is invalid: {error}"),
                                    false,
                                )
                            })?;
                        let current =
                            catalog_selection_scope(&identity.provider, accounts, providers);
                        providers.lifecycle_restore_claimed_default_model(
                            &identity.provider,
                            &identity.model,
                            recovery.catalog_selection_key,
                            current,
                        )?
                    } else {
                        providers.lifecycle_reconcile_set_default_model(
                            &identity.provider,
                            &identity.model,
                        )?
                    };
                    (profile, false, None, None, None)
                }
                PROVIDER_SET_TRUST_METHOD => {
                    let identity: ProviderSetTrustIdentity =
                        serde_json::from_str(&row.request_json).map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("pending provider-trust identity is invalid: {error}"),
                                false,
                            )
                        })?;
                    let recovery: ProviderSetTrustRecovery = row
                        .recovery_json
                        .as_deref()
                        .and_then(|json| serde_json::from_str(json).ok())
                        .ok_or_else(|| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                "pending provider-trust receipt has no recovery coordinates",
                                false,
                            )
                        })?;
                    commit_provider_trust(
                        profile_id,
                        store,
                        accounts,
                        providers,
                        &row.command_id,
                        &identity,
                        recovery.previous,
                    )
                    .await?;
                    continue;
                }
                PROVIDER_CONFIGURE_METHOD => {
                    let identity: ProviderConfigureIdentity =
                        serde_json::from_str(&row.request_json).map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("pending provider-configure identity is invalid: {error}"),
                                false,
                            )
                        })?;
                    let recovery: ProviderConfigureRecovery = row
                        .recovery_json
                        .as_deref()
                        .and_then(|json| serde_json::from_str(json).ok())
                        .ok_or_else(|| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                "pending provider-configure receipt has no recovery coordinates",
                                false,
                            )
                        })?;
                    let revision_unchanged = recovery.revision_unchanged;
                    let auth_change = recovery
                    .previous_auth_requirement
                    .zip(recovery.input.auth_requirement)
                    .filter(|(previous, current)| previous != current)
                    .map(|(previous, current)| {
                        identity
                            .expected_revision
                            .checked_add(1)
                            .map(|revision| {
                                (recovery.input.provider.clone(), previous, current, revision)
                            })
                            .ok_or_else(|| {
                                HaiderError::new(
                                    ErrorCode::StoreCorrupt,
                                    "provider auth revision space is exhausted during reconciliation",
                                    false,
                                )
                            })
                    })
                    .transpose()?;
                    let catalog_producer = recovery.catalog_producer;
                    let recovered_catalog = recovery
                        .discovered_models
                        .filter(|_| catalog_producer.is_some())
                        .map(|models| DiscoveredCatalog {
                            models,
                            etag: recovery.discovered_etag,
                        });
                    let producer_current = catalog_producer.as_ref().is_some_and(|producer| {
                        configure_catalog_producer(
                            profile_id,
                            &producer.provider,
                            producer.origin.as_deref(),
                            producer.auth,
                            accounts,
                        )
                        .as_ref()
                            == Some(producer)
                    });
                    let recovered_input = if producer_current {
                        let mut input = recovery.input;
                        // Only caller-stated rows are permanent configuration.
                        input.models = identity.input.models;
                        input
                    } else {
                        let mut input = identity.input;
                        if catalog_producer.is_some() {
                            // Fetched slugs in a retired recovery are not
                            // explicit provider configuration.
                            input.default_model = input
                                .default_model
                                .filter(|model| input.models.contains(model));
                        }
                        input
                    };
                    let profile = if revision_unchanged {
                        providers
                        .get(&recovered_input.provider)
                        .cloned()
                        .ok_or_else(|| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                "pending no-op provider configuration targets a missing provider",
                                false,
                            )
                        })?
                    } else if producer_current {
                        let slugs = recovered_catalog
                            .as_ref()
                            .map(|catalog| {
                                catalog
                                    .models
                                    .iter()
                                    .map(|row| row.slug.clone())
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        providers.lifecycle_reconcile_discovered_configure(
                            recovered_input,
                            &slugs,
                            false,
                        )?
                    } else if catalog_producer.is_some() {
                        let explicit = recovered_input.models.clone();
                        providers.lifecycle_reconcile_discovered_configure(
                            recovered_input,
                            &explicit,
                            true,
                        )?
                    } else {
                        providers.lifecycle_reconcile_configure(recovered_input)?
                    };
                    (
                        profile,
                        revision_unchanged,
                        recovered_catalog,
                        catalog_producer,
                        auth_change,
                    )
                }
                PROVIDER_REMOVE_METHOD => {
                    let identity: ProviderRemoveIdentity = serde_json::from_str(&row.request_json)
                        .map_err(|error| {
                            HaiderError::new(
                                ErrorCode::StoreCorrupt,
                                format!("provider-remove identity is invalid: {error}"),
                                false,
                            )
                        })?;
                    if latest_existence_mutation.get(&identity.provider) != Some(&index) {
                        return Err(HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!(
                                "pending provider-remove `{}` was superseded by a later mutation",
                                row.command_id
                            ),
                            false,
                        ));
                    }
                    providers.lifecycle_reconcile_remove(&identity.provider)?;
                    store
                        .lifecycle_finalize_provider_remove_receipt(
                            row.command_id,
                            identity.provider.clone(),
                            ProviderRemoveReceipt {
                                provider: identity.provider,
                            },
                        )
                        .await?;
                    continue;
                }
                _ => {
                    return Err(HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        format!(
                            "unexpected pending provider management method `{}`",
                            row.method
                        ),
                        false,
                    ));
                }
            };
        if let Some((provider, previous, auth_requirement, revision)) = auth_change {
            journal_provider_auth_changed(
                store,
                &row.command_id,
                &provider,
                previous,
                auth_requirement,
                revision,
            )
            .await?;
        }
        let producer_is_current = catalog_producer.as_ref().is_some_and(|producer| {
            configure_catalog_producer(
                profile_id,
                &profile.provider_id,
                profile.base_url.as_deref(),
                profile.auth_requirement,
                accounts,
            )
            .as_ref()
                == Some(producer)
        });
        let public_catalog = profile.provenance == ProviderProvenance::BuiltIn
            && matches!(
                haider_provider::provider_catalog_definition(&profile.provider_id),
                haider_provider::ProviderCatalogDefinition::Public { .. }
            );
        if recovered_catalog.is_some() && !producer_is_current && !public_catalog {
            providers.lifecycle_clear_discovered_models(&profile.provider_id);
        } else if (producer_is_current || public_catalog)
            && let Some(catalog) = recovered_catalog
        {
            let models_json = serde_json::to_string(&catalog.models).map_err(|error| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    format!("recovered provider model catalog is invalid: {error}"),
                    false,
                )
            })?;
            let fetched_at_ms = unix_ms_after(Duration::ZERO);
            if let Some(cache_key) =
                active_catalog_cache_key(&profile.provider_id, accounts, providers)
            {
                store
                    .lifecycle_put_provider_models(
                        cache_key.into(),
                        models_json,
                        catalog.etag,
                        fetched_at_ms,
                    )
                    .await?;
            }
            providers.lifecycle_replace_owned_discovered_models(
                profile.provider_id.clone(),
                catalog.models,
                fetched_at_ms,
                active_catalog_cache_key(&profile.provider_id, accounts, providers),
            );
        }
        let summary =
            catalog_summary(&profile.provider_id, accounts, providers).ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::StoreCorrupt,
                    "reconciled provider disappeared before receipt finalization",
                    false,
                )
            })?;
        store
            .lifecycle_finalize_management_receipt(
                row.command_id,
                row.method,
                ProviderReceipt {
                    provider: summary,
                    revision_unchanged,
                },
            )
            .await?;
    }
    Ok(())
}

async fn finalize_oauth_reconciled(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    command_id: &str,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    let Some(descriptor) = accounts.get(alias).cloned() else {
        return Ok(());
    };
    store
        .lifecycle_finalize_account_add_receipt(
            command_id.to_owned(),
            AccountAddReceiptResponse { descriptor },
        )
        .await
        .map(|_| ())
}

async fn finalize_reconciled(
    store: &SqliteStoreHandle,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    command_id: &str,
    alias: &CredentialAlias,
) -> Result<(), HaiderError> {
    let Some(descriptor) = accounts.get(alias).cloned() else {
        return Ok(());
    };
    store
        .lifecycle_finalize_login_receipt(
            command_id.to_owned(),
            LoginReceiptResponse { descriptor },
        )
        .await
        .map(|_| ())
}

fn source_alias(record: &CredentialSourceRecord) -> CredentialAlias {
    let suffix = record
        .id
        .strip_prefix("src1_")
        .unwrap_or(record.id.as_str())
        .chars()
        .take(12)
        .collect::<String>();
    let prefix = match record.kind {
        CredentialSourceKind::CodexHome => "codex",
        CredentialSourceKind::ClaudeFile => "claude",
        CredentialSourceKind::GrokHome => "grok",
        CredentialSourceKind::KimiCodeHome => "kimi",
    };
    CredentialAlias::new(format!("{prefix}-{suffix}"))
}

fn available_source_alias(
    record: &CredentialSourceRecord,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) -> Result<CredentialAlias, HaiderError> {
    let base = source_alias(record);
    if accounts.get(&base).is_none() {
        return Ok(base);
    }
    for suffix in 2..=999_u16 {
        let candidate = CredentialAlias::new(format!("{base}-{suffix}"));
        if accounts.get(&candidate).is_none() {
            return Ok(candidate);
        }
    }
    Err(HaiderError::new(
        ErrorCode::InvalidArgument,
        "credential source has no available account alias",
        false,
    ))
}

/// Operator-facing source-kind vocabulary for `haider account source add`.
/// Each kind accepts its durable `as_str()` name plus one short alias.
fn parse_source_kind(kind: &str) -> Option<CredentialSourceKind> {
    match kind {
        "codex" | "codex_home" => Some(CredentialSourceKind::CodexHome),
        "claude" | "claude_file" => Some(CredentialSourceKind::ClaudeFile),
        "grok" | "grok_home" => Some(CredentialSourceKind::GrokHome),
        "kimi" | "kimi_code_home" => Some(CredentialSourceKind::KimiCodeHome),
        _ => None,
    }
}

/// The Haider provider a linked root's account belongs to. A linked row and
/// a Haider-native login for the SAME provider are separate accounts with
/// separate aliases and separate credentials.
fn source_provider(kind: CredentialSourceKind) -> &'static str {
    match kind {
        CredentialSourceKind::CodexHome => OPENAI_OAUTH_PROVIDER_NAME,
        CredentialSourceKind::ClaudeFile => ANTHROPIC_OAUTH_PROVIDER_NAME,
        CredentialSourceKind::GrokHome => GROK_OAUTH_PROVIDER_NAME,
        CredentialSourceKind::KimiCodeHome => KIMI_OAUTH_PROVIDER_NAME,
    }
}

fn source_failure_health(
    failure: crate::device_discovery::LinkedSourceReadFailure,
) -> CredentialSourceHealth {
    use crate::device_discovery::LinkedSourceReadFailure;
    match failure {
        LinkedSourceReadFailure::SourceGone => CredentialSourceHealth::SourceGone,
        LinkedSourceReadFailure::Unreadable => CredentialSourceHealth::Unreadable,
        LinkedSourceReadFailure::SymlinkEscape => CredentialSourceHealth::SymlinkEscape,
        LinkedSourceReadFailure::Oversized => CredentialSourceHealth::Oversized,
        LinkedSourceReadFailure::PartialWrite => CredentialSourceHealth::PartialWrite,
        LinkedSourceReadFailure::MissingFields => CredentialSourceHealth::MissingFields,
        LinkedSourceReadFailure::InvalidJson => CredentialSourceHealth::InvalidJson,
        LinkedSourceReadFailure::RequiresOriginClient => {
            CredentialSourceHealth::RequiresOriginClient
        }
        LinkedSourceReadFailure::Invalid => CredentialSourceHealth::Invalid,
    }
}

fn source_attention(health: &CredentialSourceHealth) -> CredentialAttentionReason {
    match health {
        CredentialSourceHealth::SourceGone => CredentialAttentionReason::SourceGone,
        CredentialSourceHealth::RequiresOriginClient => {
            CredentialAttentionReason::OriginClientRequired
        }
        CredentialSourceHealth::Pending
        | CredentialSourceHealth::Ready
        | CredentialSourceHealth::Expired
        | CredentialSourceHealth::Revoked
        | CredentialSourceHealth::Unreadable
        | CredentialSourceHealth::SymlinkEscape
        | CredentialSourceHealth::Oversized
        | CredentialSourceHealth::PartialWrite
        | CredentialSourceHealth::MissingFields
        | CredentialSourceHealth::InvalidJson
        | CredentialSourceHealth::Invalid => CredentialAttentionReason::SourceUnreadable,
    }
}

fn reconcile_credential_sources(
    registry: &mut CredentialSourceRegistry,
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
) -> Result<(), HaiderError> {
    if crate::android_policy::enabled() {
        return Ok(());
    }
    let now = unix_ms_after(Duration::ZERO);
    let records = registry.records().to_vec();
    for mut record in records.into_iter().filter(|record| record.enabled) {
        record.last_scanned_at_ms = Some(now);
        record.store_mode = crate::device_discovery::linked_source_store_mode(&record);
        match crate::device_discovery::read_linked_source(&record) {
            Ok(material) => {
                if matches!(
                    (record.last_refreshed_at_ms, material.last_refreshed_at_ms),
                    (Some(current), Some(observed)) if observed < current
                ) {
                    // Atomic replacement can race a restored/older auth.json.
                    // Keep the newest validated generation already published.
                    registry.lifecycle_update(record)?;
                    continue;
                }
                record.health = material.health.clone();
                record.store_mode = material.store_mode;
                record.last_refreshed_at_ms = material.last_refreshed_at_ms;
                record.access_expires_at_ms = material.access_expires_at_ms;
                let alias = record
                    .account_alias
                    .as_deref()
                    .map(CredentialAlias::new)
                    .map_or_else(|| available_source_alias(&record, accounts), Ok)?;
                record.account_alias = Some(alias.as_str().to_owned());
                let status = match material.health {
                    CredentialSourceHealth::Ready => CredentialStatus::Ok,
                    CredentialSourceHealth::Expired => CredentialStatus::Expired,
                    CredentialSourceHealth::Revoked => CredentialStatus::Revoked,
                    CredentialSourceHealth::RequiresOriginClient => {
                        CredentialStatus::NeedsAttention {
                            reason: if record.kind == CredentialSourceKind::ClaudeFile {
                                CredentialAttentionReason::PolicyBlocked
                            } else {
                                CredentialAttentionReason::OriginClientRequired
                            },
                        }
                    }
                    _ => CredentialStatus::NeedsAttention {
                        reason: source_attention(&material.health),
                    },
                };
                let provider = source_provider(record.kind);
                let descriptor = CredentialDescriptor {
                    incarnation: 0,
                    credential_digest: material.credential_digest,
                    alias: alias.clone(),
                    provider: provider.to_owned(),
                    base_url: None,
                    auth_method: AuthMethod::OAuth,
                    identity: material.display_identity,
                    status,
                    active: accounts.get(&alias).map_or_else(
                        || accounts.active_for_provider(provider).is_none(),
                        |current| current.active,
                    ),
                    label: None,
                    account_identity: material.identity,
                    created_at_ms: None,
                };
                accounts.prepare_source_replacement(&descriptor)?;
                if accounts.get(&alias).is_some() {
                    accounts.lifecycle_replace(descriptor)?;
                } else {
                    accounts.lifecycle_add(descriptor)?;
                }
            }
            Err(failure) => {
                if let Some(alias) = record.account_alias.as_deref().map(CredentialAlias::new)
                    && accounts.get(&alias).is_some_and(|current| {
                        (matches!(failure, crate::device_discovery::LinkedSourceReadFailure::SourceGone)
                            && record.health != CredentialSourceHealth::SourceGone)
                            || (matches!(failure, crate::device_discovery::LinkedSourceReadFailure::RequiresOriginClient)
                                && record.kind == CredentialSourceKind::KimiCodeHome
                                && current.credential_digest.is_some())
                    })
                {
                    // Removal retires the source. A partial/unreadable write
                    // retains its proof until it can be compared on recovery.
                    accounts.lifecycle_invalidate_incarnation(&alias)?;
                }
                record.health = source_failure_health(failure);
                if let Some(alias) = record.account_alias.as_deref().map(CredentialAlias::new)
                    && accounts.get(&alias).is_some()
                {
                    accounts.lifecycle_set_status(
                        &alias,
                        CredentialStatus::NeedsAttention {
                            reason: source_attention(&record.health),
                        },
                    )?;
                }
            }
        }
        registry.lifecycle_update(record)?;
    }
    Ok(())
}

fn mask_identity(value: &str) -> String {
    let Some((local, domain)) = value.split_once('@') else {
        let suffix = value.chars().rev().take(6).collect::<Vec<_>>();
        return format!("…{}", suffix.into_iter().rev().collect::<String>());
    };
    let first = local.chars().next().unwrap_or('•');
    format!("{first}***@{domain}")
}

fn account_source_wires(
    registry: &CredentialSourceRegistry,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) -> Vec<AccountSourceWire> {
    let mut external_aliases = HashSet::new();
    let mut sources = registry
        .records()
        .iter()
        .map(|record| {
            let descriptor = record
                .account_alias
                .as_deref()
                .and_then(|alias| accounts.get(&CredentialAlias::new(alias)));
            if let Some(alias) = record.account_alias.as_deref() {
                external_aliases.insert(alias.to_owned());
            }
            let identity = descriptor.and_then(|descriptor| descriptor.account_identity.as_ref());
            AccountSourceWire {
                source_id: record.id.clone(),
                account_alias: record.account_alias.as_deref().map(CredentialAlias::new),
                kind: record.kind.as_str().to_owned(),
                label: record.label.clone(),
                path: Some(record.root.to_string_lossy().into_owned()),
                credential_store: record.store_mode.as_str().to_owned(),
                refresh_owner: record.refresh_owner.as_str().to_owned(),
                health: if record.enabled {
                    record.health.as_str().to_owned()
                } else {
                    "disabled".to_owned()
                },
                last_seen_at_ms: record
                    .health
                    .eq(&CredentialSourceHealth::Ready)
                    .then_some(record.last_scanned_at_ms)
                    .flatten()
                    .or_else(|| {
                        matches!(
                            record.health,
                            CredentialSourceHealth::Expired
                                | CredentialSourceHealth::RequiresOriginClient
                        )
                        .then_some(record.last_scanned_at_ms)
                        .flatten()
                    }),
                last_refreshed_at_ms: record.last_refreshed_at_ms,
                access_expires_at_ms: record.access_expires_at_ms,
                plan: identity.and_then(|identity| identity.plan.clone()),
                masked_identity: identity
                    .and_then(|identity| {
                        identity
                            .email
                            .as_deref()
                            .or(identity.account_id.as_deref())
                            .or(identity.display_name.as_deref())
                    })
                    .map(mask_identity),
            }
        })
        .collect::<Vec<_>>();
    for descriptor in accounts.list().iter().filter(|descriptor| {
        !external_aliases.contains(descriptor.alias.as_str())
            && descriptor.auth_method == AuthMethod::OAuth
    }) {
        let identity = descriptor.account_identity.as_ref();
        sources.push(AccountSourceWire {
            source_id: format!("haider_oauth:{}", descriptor.alias),
            account_alias: Some(descriptor.alias.clone()),
            kind: "haider_oauth".to_owned(),
            label: "Haider OAuth".to_owned(),
            path: None,
            credential_store: "haider_vault".to_owned(),
            refresh_owner: "haider".to_owned(),
            health: match descriptor.status {
                CredentialStatus::Ok => "ready",
                CredentialStatus::Expired => "expired",
                CredentialStatus::Revoked => "revoked",
                CredentialStatus::Limited { .. } => "limited",
                CredentialStatus::NeedsAttention { .. } => "relogin_required",
            }
            .to_owned(),
            last_seen_at_ms: descriptor.created_at_ms,
            last_refreshed_at_ms: identity.map(|identity| identity.captured_at),
            access_expires_at_ms: None,
            plan: identity.and_then(|identity| identity.plan.clone()),
            masked_identity: identity
                .and_then(|identity| {
                    identity
                        .email
                        .as_deref()
                        .or(identity.account_id.as_deref())
                        .or(identity.display_name.as_deref())
                })
                .map(mask_identity),
        });
    }
    sources.sort_by(|left, right| left.source_id.cmp(&right.source_id));
    sources
}

fn publish_source_snapshot(
    snapshot: &AccountSourcesSnapshot,
    registry: &CredentialSourceRegistry,
    accounts: &AccountStore<Box<dyn StoreLike>>,
) {
    if let Ok(mut view) = snapshot.lock() {
        *view = account_source_wires(registry, accounts);
    }
}

fn source_metadata_changed(before: &[AccountSourceWire], after: &[AccountSourceWire]) -> bool {
    if before.len() != after.len() {
        return true;
    }
    before.iter().zip(after).any(|(before, after)| {
        let mut before = before.clone();
        let mut after = after.clone();
        // Successful scans update observation time, but that alone is not a
        // credential generation and must not churn account-list revisions.
        before.last_seen_at_ms = None;
        after.last_seen_at_ms = None;
        before != after
    })
}

/// File-vault plus access-only source read-through. Only Codex sources can
/// yield bytes; Claude file entries are deliberately policy-blocked.
struct SourceLinkedVault {
    inner: Arc<dyn Vault>,
    registry: Arc<StdMutex<CredentialSourceRegistry>>,
}

struct StrictNoNativeCredentialStore;

impl ClaudeNativeCredentialStore for StrictNoNativeCredentialStore {
    fn read(
        &self,
        _event: ClaudeNativeReadEvent,
    ) -> Result<crate::oauth::ClaudeCredentialInput, ClaudeNativeCredentialFailure> {
        Err(ClaudeNativeCredentialFailure::Missing)
    }
}

impl SourceLinkedVault {
    fn new(inner: Arc<dyn Vault>, registry: Arc<StdMutex<CredentialSourceRegistry>>) -> Self {
        Self { inner, registry }
    }
}

impl Vault for SourceLinkedVault {
    fn put(&self, alias: &CredentialAlias, secret: &[u8]) -> Result<(), HaiderError> {
        self.inner.lifecycle_put(alias, secret)
    }

    fn resolve(&self, alias: &CredentialAlias) -> Result<SecretHandle, HaiderError> {
        if crate::android_policy::enabled() {
            return self.inner.resolve(alias);
        }
        let source = self
            .registry
            .lock()
            .ok()
            .and_then(|registry| registry.find_by_alias(alias.as_str()).cloned());
        let Some(source) = source else {
            return self.inner.resolve(alias);
        };
        let material = crate::device_discovery::read_linked_source(&source).map_err(|failure| {
            HaiderError::new(
                ErrorCode::CredentialMissing,
                format!(
                    "linked credential source `{}` is unavailable: {}",
                    source.id,
                    source_failure_health(failure).as_str()
                ),
                false,
            )
        })?;
        if matches!(
            (source.last_refreshed_at_ms, material.last_refreshed_at_ms),
            (Some(current), Some(observed)) if observed < current
        ) {
            return Err(HaiderError::new(
                ErrorCode::CredentialMissing,
                "linked credential source exposed an older generation",
                true,
            ));
        }
        let Some(encoded) = material.encoded_bundle else {
            return Err(HaiderError::new(
                ErrorCode::Unauthorized,
                format!(
                    "linked credential source `{}` exposes no usable access token; the {} client owns this login",
                    source.id,
                    source.refresh_owner.as_str().replace('_', "-")
                ),
                false,
            ));
        };
        let temporary = MemoryVault::new();
        temporary.lifecycle_put(alias, &encoded)?;
        temporary.resolve(alias)
    }

    fn delete(&self, alias: &CredentialAlias) -> Result<(), HaiderError> {
        self.inner.lifecycle_delete(alias)
    }

    fn list(&self) -> Result<Vec<CredentialAlias>, HaiderError> {
        self.inner.list()
    }

    fn try_refresh_lock(
        &self,
        alias: &CredentialAlias,
    ) -> Result<Option<VaultRefreshLock>, HaiderError> {
        self.inner.try_refresh_lock(alias)
    }
}

// ───────────────────────────── runtime wiring ───────────────────────────────

/// Everything `run_inner` owns for accounts: built after turn recovery,
/// drained with the workers.
pub(crate) struct AccountsRuntime {
    pub facade: AccountsFacade,
    pub actor: Option<AccountActorHandle>,
    /// Typed projection of the durable provider catalog, shared with the
    /// turn factory so pinned adapters never need to refetch capability
    /// metadata.
    pub model_source: Arc<CachedProviderModelSource>,
    /// The vault provision the production provider factory shares.
    pub vault: VaultProvision,
    pub broker: Option<CredentialBroker>,
    /// Immutable, startup-validated resilience selection captured from the
    /// registry plus one-shot environment overrides.
    pub resilience: AccountsResilienceConfig,
}

/// The environment variable AWS documents for Bedrock bearer keys; the
/// startup env bridge (G4b, LA-x) imports it once when set.
pub(crate) const BEDROCK_ENV_BEARER_VAR: &str = "AWS_BEARER_TOKEN_BEDROCK";

/// One-shot startup import of `AWS_BEARER_TOKEN_BEDROCK` through the
/// accounts env bridge (G4b, LA-x): when the variable is set AND no bedrock
/// descriptor exists yet, the value is vaulted under the deterministic
/// `bedrock-env` alias and a descriptor lands active. An explicit login or
/// removal is never fought — any existing bedrock descriptor (any status)
/// suppresses the import entirely. Best-effort by design: a malformed value
/// or vault failure skips the import rather than failing daemon boot, and
/// resolution never consults the environment again (the bridge contract).
fn import_bedrock_env_bearer(
    accounts: &mut AccountStore<Box<dyn StoreLike>>,
    vault: &VaultProvision,
) {
    if std::env::var_os(BEDROCK_ENV_BEARER_VAR).is_none()
        || accounts
            .list()
            .iter()
            .any(|descriptor| descriptor.provider == BEDROCK_PROVIDER_NAME)
    {
        return;
    }
    let VaultProvision::Available(vault) = vault else {
        return;
    };
    let alias = CredentialAlias::new(format!("{BEDROCK_PROVIDER_NAME}-env"));
    if accounts.get(&alias).is_some() {
        return;
    }
    let Ok(alias) = lifecycle::import_env(
        vault.as_ref(),
        BEDROCK_PROVIDER_NAME,
        BEDROCK_ENV_BEARER_VAR,
    ) else {
        return;
    };
    let account_identity = vault
        .resolve(&alias)
        .ok()
        .map(|secret| api_key_identity(BEDROCK_PROVIDER_NAME, secret.expose_secret()));
    let descriptor = CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: alias.clone(),
        provider: BEDROCK_PROVIDER_NAME.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: format!("{BEDROCK_ENV_BEARER_VAR} (env import)"),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity,
        created_at_ms: None,
    };
    if accounts.lifecycle_add(descriptor).is_err() {
        // The descriptor store refused (never a duplicate — checked above);
        // drop the orphaned vault entry so the next boot retries cleanly.
        let _ = vault.lifecycle_delete(&alias);
    }
}

impl AccountsRuntime {
    /// Loads the descriptor store, runs receipt reconciliation, and starts
    /// the account actor (vault-supported platforms only).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn initialize(
        store: &SqliteStoreHandle,
        dependencies: &AccountsDependencies,
        store_dir: &std::path::Path,
        profile_id: &str,
        instance_id: &str,
        default_model: &str,
        provider_names: &std::collections::BTreeSet<String>,
        discovery_disabled: bool,
        injected_provider_names: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<Self, HaiderError> {
        let schema_bootstrapped_from_zero = store.schema_bootstrapped_from_zero();
        let descriptor_store: Box<dyn StoreLike> = match &dependencies.descriptor_store {
            Some(injected) => Box::new(DescriptorStore::Injected(Arc::clone(injected))),
            None => Box::new(DescriptorStore::Json(JsonFileStore::new(store_dir))),
        };
        let mut accounts = lifecycle::load_accounts(descriptor_store)?;
        let mut source_registry = CredentialSourceRegistry::load(store_dir)?;
        if !crate::device_discovery::discovery_is_disabled(discovery_disabled) {
            if let Some(home) = crate::oauth::oauth_home_dir().map(std::path::PathBuf::from) {
                source_registry.lifecycle_ensure_default(
                    CredentialSourceKind::CodexHome,
                    home.join(".codex"),
                    "Codex default",
                )?;
                #[cfg(not(target_os = "macos"))]
                source_registry.lifecycle_ensure_default(
                    CredentialSourceKind::ClaudeFile,
                    home.join(".claude"),
                    "Claude Code default",
                )?;
                source_registry.lifecycle_ensure_default(
                    CredentialSourceKind::GrokHome,
                    home.join(".grok"),
                    "Grok CLI default",
                )?;
                source_registry.lifecycle_ensure_default(
                    CredentialSourceKind::KimiCodeHome,
                    home.join(".kimi-code"),
                    "Kimi Code default",
                )?;
                source_registry.lifecycle_ensure_default(
                    CredentialSourceKind::KimiCodeHome,
                    home.join(".kimi"),
                    "Kimi Code legacy default",
                )?;
            }
            // Each origin CLI's own data-root override, honoured exactly as
            // `CODEX_HOME` is: absolute paths only, never a relative or empty
            // value. `XDG_CONFIG_HOME` is honoured by none of them.
            for (variable, kind, label) in [
                (
                    "CODEX_HOME",
                    CredentialSourceKind::CodexHome,
                    "Codex current environment",
                ),
                (
                    "GROK_HOME",
                    CredentialSourceKind::GrokHome,
                    "Grok CLI current environment",
                ),
                (
                    "KIMI_CODE_HOME",
                    CredentialSourceKind::KimiCodeHome,
                    "Kimi Code current environment",
                ),
                (
                    "KIMI_SHARE_DIR",
                    CredentialSourceKind::KimiCodeHome,
                    "Kimi Code legacy environment",
                ),
            ] {
                if let Some(root) = std::env::var_os(variable).filter(|root| !root.is_empty()) {
                    let root = std::path::PathBuf::from(root);
                    if root.is_absolute() {
                        source_registry.lifecycle_ensure_default(kind, root, label)?;
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            if let Some(root) =
                std::env::var_os("CLAUDE_CONFIG_DIR").filter(|root| !root.is_empty())
            {
                let root = std::path::PathBuf::from(root);
                if root.is_absolute() {
                    source_registry.lifecycle_ensure_default(
                        CredentialSourceKind::ClaudeFile,
                        root,
                        "Claude Code current environment",
                    )?;
                }
            }
        }
        // Explicit enrollments are independent of ambient discovery. The
        // discovery switch suppresses only auto-enrollment of default roots.
        let startup_before = accounts.list().to_vec();
        let source_registry = Arc::new(StdMutex::new(source_registry));
        let source_snapshot: AccountSourcesSnapshot = Arc::new(StdMutex::new(
            source_registry
                .lock()
                .map(|registry| account_source_wires(&registry, &accounts))
                .unwrap_or_default(),
        ));
        let provider_store: Box<dyn ProviderRegistryStoreLike> =
            Box::new(JsonProviderRegistryStore::new(store_dir));
        let model_source = Arc::new(CachedProviderModelSource::default());
        let mut providers = lifecycle::load_providers(
            provider_store,
            initial_provider_profiles(provider_names, default_model),
            model_source.clone(),
        )?;
        if let Some(names) = injected_provider_names {
            providers = providers.with_injected_factory(names);
        }
        let (guarded_accounts, guarded_providers, startup_lifecycle) =
            lifecycle::wrap(profile_id.to_owned(), store.clone(), accounts, providers);
        accounts = guarded_accounts;
        providers = guarded_providers;
        {
            let mut registry = source_registry
                .lock()
                .map_err(|_| lifecycle::pending_error())?;
            reconcile_credential_sources(&mut registry, &mut accounts)?;
            publish_source_snapshot(&source_snapshot, &registry, &accounts);
        }
        let mut startup_catalog_discoveries = HashSet::new();
        // R10: every daemon vault consumer funnels through this ONE wrap.
        // Global aliases are the descriptor coordinate, but the Keychain is
        // machine-global — the physical key must stay profile-scoped so two
        // profiles' identical aliases can never collide (see profile_vault.rs).
        // Resolve the SOURCE secret store first: an injected vault (tests,
        // an explicit override) is used as-is; the platform default is the
        // profile's own file vault under the store dir (W5f-4); `Unsupported`
        // stays an explicit opt-out that rejects login. `PlatformDefault` is
        // consumed HERE and never reaches the matches below.
        let source: Option<Arc<dyn Vault>> = match &dependencies.vault {
            VaultProvision::Available(inner) => Some(Arc::clone(inner)),
            VaultProvision::PlatformDefault if crate::android_policy::enabled() => {
                return Err(crate::android_policy::denied());
            }
            VaultProvision::PlatformDefault => Some(Arc::new(haider_accounts::FileVault::new(
                store_dir.join("vault"),
            )) as Arc<dyn Vault>),
            VaultProvision::Unsupported => None,
        };
        // R10: every daemon vault consumer funnels through this ONE wrap.
        // Global aliases are the descriptor coordinate, but the physical key
        // must stay profile-scoped so two profiles' identical aliases can
        // never collide (see profile_vault.rs).
        let vault = match source {
            Some(inner) => {
                let scoped = Arc::new(crate::profile_vault::ProfileVault::new(inner, profile_id))
                    as Arc<dyn Vault>;
                VaultProvision::Available(startup_lifecycle.guard_vault(Arc::new(
                    SourceLinkedVault::new(scoped, Arc::clone(&source_registry)),
                )
                    as Arc<dyn Vault>))
            }
            None => VaultProvision::Unsupported,
        };
        let reserved_aliases = if schema_bootstrapped_from_zero {
            HashSet::new()
        } else {
            reconcile_remove_receipts(store, &mut accounts, &vault).await?;
            // Removal reconciliation can finalize a reservation, so hydrate only
            // after it completes. Login and OAuth then share one coherent receipt
            // snapshot and the actor reuses the same post-removal alias fence.
            // This is a single-writer pre-Ready window: no concurrent account
            // command can invalidate the snapshot between these consumers.
            let receipt_rows = DurableAccountReceiptRows::load(store).await?;
            let durable_heads = durable_account_heads_from(store, &receipt_rows).await?;
            let reserved_aliases = store
                .reserved_account_aliases()
                .await?
                .into_iter()
                .collect::<HashSet<_>>();
            reconcile_login_receipts_from(
                store,
                &mut accounts,
                &vault,
                &receipt_rows.login,
                &durable_heads,
                &reserved_aliases,
            )
            .await?;
            reconcile_oauth_add_receipts_from(
                store,
                &mut accounts,
                &vault,
                &receipt_rows.oauth_add,
                &durable_heads,
                &reserved_aliases,
            )
            .await?;
            reconcile_set_active_receipts(store, &mut accounts).await?;
            let pending_configurations = store
                .management_receipts(PROVIDER_CONFIGURE_METHOD.to_owned())
                .await?
                .into_iter()
                .filter(|row| row.state == "pending")
                .filter_map(|row| row.recovery_json)
                .filter_map(|json| serde_json::from_str::<ProviderConfigureRecovery>(&json).ok())
                .collect::<Vec<_>>();
            // Fence an accepted configure while its receipt is still pending.
            // Finalizing first leaves a crash window in which the next
            // restart could hydrate the prior account key for a new origin.
            for recovery in pending_configurations {
                let Some(profile) = providers.get(&recovery.input.provider) else {
                    continue;
                };
                let target_origin = recovery.input.origin.as_ref().or(profile.base_url.as_ref());
                let target_auth = recovery
                    .input
                    .auth_requirement
                    .unwrap_or(profile.auth_requirement);
                let boundary = recovery.previous_origin.as_ref() != target_origin
                    || recovery
                        .previous_auth_requirement
                        .is_some_and(|auth| auth != target_auth);
                if boundary {
                    let provider = profile.provider_id.clone();
                    mint_provider_incarnations(&mut accounts, &provider)?;
                    providers.lifecycle_clear_discovered_models(&provider);
                    store
                        .lifecycle_delete_provider_models(provider.clone())
                        .await?;
                    startup_catalog_discoveries.insert(provider);
                }
            }
            reconcile_provider_receipts(store, profile_id, &accounts, &mut providers).await?;
            reserved_aliases
        };
        if !crate::android_policy::enabled() {
            import_bedrock_env_bearer(&mut accounts, &vault);
        }
        let startup_backfilled_identity = if let VaultProvision::Available(vault) = &vault {
            backfill_oauth_identities(&mut accounts, vault.as_ref()).await
        } else {
            false
        };
        let startup_providers = startup_before
            .iter()
            .chain(accounts.list())
            .map(|row| row.provider.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        for provider in startup_providers {
            let Some((_, auth)) = catalog_source(provider, &providers) else {
                continue;
            };
            let previous_active = startup_before
                .iter()
                .find(|row| row.provider == provider && row.active);
            let previous = catalog_cache_key(provider, auth, previous_active);
            let current = catalog_cache_key(provider, auth, accounts.active_for_provider(provider));
            if previous != current && current.is_some() {
                startup_catalog_discoveries.insert(provider.to_owned());
            }
        }
        // Restore pending scopes before any positive catalog can be hydrated.
        // Include inactive exact accounts; a provider-wide refresh could choose
        // another account and leave this producer permanently unproven.
        let pending = store.pending_account_catalog_updates().await?;
        for scope in &pending {
            providers.lifecycle_begin_catalog_update(scope);
        }
        let catalog_refreshes = store.pending_account_catalog_refreshes().await?;
        let mut pending_catalog_discoveries = std::collections::BTreeMap::new();
        for profile in providers.catalog_profiles().into_values() {
            for descriptor in std::iter::once(None).chain(accounts.list().iter().map(Some)) {
                if let Some(producer) =
                    catalog_producer_for_profile(profile_id, &profile, descriptor)
                    && catalog_refreshes.contains(&catalog_evidence_scope(&producer))
                {
                    pending_catalog_discoveries.insert(
                        catalog_evidence_scope(&producer),
                        (producer.provider, producer.alias),
                    );
                }
            }
        }
        let startup_catalog_discoveries = if discovery_disabled {
            Vec::new()
        } else {
            let mut providers = startup_catalog_discoveries.into_iter().collect::<Vec<_>>();
            providers.sort();
            providers
        };
        if !schema_bootstrapped_from_zero {
            let provider_ids = providers
                .summaries(&|_| false)
                .into_iter()
                .map(|summary| summary.provider)
                .collect::<Vec<_>>();
            for provider in provider_ids {
                let Some(cache_key) = active_catalog_cache_key(&provider, &accounts, &providers)
                else {
                    continue;
                };
                if let Some(cached) = store.provider_models(cache_key.clone().into()).await? {
                    let models = serde_json::from_str(&cached.models_json).map_err(|error| {
                        HaiderError::new(
                            ErrorCode::StoreCorrupt,
                            format!(
                                "cached model catalog for provider `{provider}` is invalid: {error}"
                            ),
                            false,
                        )
                    })?;
                    model_source.lifecycle_replace(
                        provider.clone(),
                        ProviderInventory::Fetched {
                            owner: Some(cache_key),
                            models,
                            fetched_at_ms: cached.fetched_at_ms,
                        },
                    );
                }
            }
        }
        for provider in providers
            .summaries(&|_| false)
            .into_iter()
            .map(|row| row.provider)
        {
            if catalog_source(&provider, &providers).is_some() {
                let key = catalog_selection_scope(&provider, &accounts, &providers);
                providers.lifecycle_reconcile_startup_catalog_scope(&provider, key)?;
                if let Some(producer) =
                    catalog_producer(profile_id, &provider, &accounts, &providers)
                {
                    providers.lifecycle_restore_catalog_evidence(
                        &provider,
                        &catalog_evidence_scope(&producer),
                    )?;
                }
            }
        }
        prune_catalog_cache(store, &accounts, &providers).await;
        let snapshot: AccountsSnapshot = Arc::new(StdMutex::new(accounts.list().to_vec()));
        let management_revision = if schema_bootstrapped_from_zero {
            0
        } else if startup_backfilled_identity {
            store.lifecycle_advance_management_revision().await?
        } else {
            store.management_revision().await?
        };
        let management = ManagementSnapshot::new(
            management_revision,
            accounts.list().to_vec(),
            catalog_summaries(&accounts, &providers),
        );
        management.publish(
            management_revision,
            accounts.list().to_vec(),
            catalog_summaries(&accounts, &providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
        *management
            .catalog_evidence
            .lock()
            .map_err(|_| lifecycle::pending_error())? = Some(CatalogEvidenceContext {
            profile: profile_id.to_owned(),
            cache: providers.catalog_evidence_cache(),
            lifecycle: Some(startup_lifecycle),
        });
        let device_discovery = DeviceDiscoverySnapshot::new(discovery_disabled);
        let promotion_targets = management
            .read()
            .map(|view| {
                view.providers
                    .into_iter()
                    .filter_map(|summary| {
                        providers
                            .compaction_promotion(&summary.provider)
                            .filter(|target| target.provider == summary.provider)
                            .map(|target| (summary.provider, target))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let resilience = AccountsResilienceConfig {
            fallback_chain: providers.fallback_chain().to_vec(),
            promotion_targets,
        };
        let actor_vault: Arc<dyn Vault> = match &vault {
            VaultProvision::Available(vault) => Arc::clone(vault),
            VaultProvision::Unsupported => Arc::new(MemoryVault::default()),
            VaultProvision::PlatformDefault => {
                unreachable!("PlatformDefault is resolved to a concrete vault above")
            }
        };
        let refresh_fences = RefreshFenceRegistry::default();
        let actor_config = AccountActorConfig {
            store: store.clone(),
            accounts,
            vault: actor_vault,
            validator: Arc::clone(&dependencies.validator),
            snapshot: Arc::clone(&snapshot),
            management: Some(management.clone()),
            device_discovery: device_discovery.clone(),
            profile_id: profile_id.to_owned(),
            default_model: default_model.to_owned(),
            providers,
            provider_endpoint_validator: Arc::clone(&dependencies.provider_endpoint_validator),
            reserved_aliases,
            refresh_fences: refresh_fences.clone(),
            source_registry: Arc::clone(&source_registry),
            source_snapshot: Arc::clone(&source_snapshot),
        };
        match &vault {
            VaultProvision::Available(scoped) => {
                let oauth = OAuthCoordinator::new_with_vault(
                    instance_id.to_owned(),
                    dependencies.oauth_catalog.clone(),
                    dependencies.oauth_coordinator,
                    Arc::clone(scoped),
                )
                .map_err(crate::oauth::oauth_error)?;
                let gcloud = Arc::clone(&dependencies.gcloud);
                let (actor, broker) = start_account_actor_with_services(
                    actor_config,
                    |commands| {
                        CredentialBroker::new_with_fences(
                            Arc::clone(scoped),
                            dependencies.oauth_catalog.clone(),
                            Arc::clone(&snapshot),
                            commands,
                            refresh_fences,
                        )?
                        .with_gcloud_source(Arc::clone(&gcloud))
                    },
                    dependencies
                        .model_discoverer
                        .clone()
                        .unwrap_or_else(|| Arc::new(ProductionProviderModelDiscoverer)),
                    Arc::clone(&gcloud),
                    Arc::new(StrictNoNativeCredentialStore),
                )?;
                let commands = actor.commands();
                for (provider, account_alias) in startup_catalog_discoveries
                    .into_iter()
                    .map(|provider| (provider, None))
                    .chain(pending_catalog_discoveries.into_values())
                {
                    let _ = commands
                        .send(AccountCommand::RefreshProviderModels {
                            provider,
                            account_alias,
                            completed: ProviderModelsRefreshCompletion::Automatic,
                        })
                        .await;
                }
                Ok(Self {
                    facade: AccountsFacade {
                        login: Some(commands),
                        oauth: Some(oauth),
                        snapshot,
                        management,
                        vault_supported: true,
                        discovery_disabled,
                        device_discovery,
                        sources: Arc::clone(&source_snapshot),
                        vault: Some(Arc::clone(scoped)),
                    },
                    actor: Some(actor),
                    model_source: Arc::clone(&model_source),
                    vault,
                    broker: Some(broker),
                    resilience,
                })
            }
            VaultProvision::PlatformDefault => {
                unreachable!("PlatformDefault is resolved to a concrete vault above")
            }
            VaultProvision::Unsupported => {
                let actor = start_account_actor(actor_config);
                let commands = actor.commands();
                for (provider, account_alias) in startup_catalog_discoveries
                    .into_iter()
                    .map(|provider| (provider, None))
                    .chain(pending_catalog_discoveries.into_values())
                {
                    let _ = commands
                        .send(AccountCommand::RefreshProviderModels {
                            provider,
                            account_alias,
                            completed: ProviderModelsRefreshCompletion::Automatic,
                        })
                        .await;
                }
                Ok(Self {
                    facade: AccountsFacade {
                        login: Some(commands),
                        oauth: None,
                        snapshot,
                        management,
                        vault_supported: false,
                        discovery_disabled,
                        device_discovery,
                        sources: Arc::clone(&source_snapshot),
                        vault: None,
                    },
                    actor: Some(actor),
                    model_source: Arc::clone(&model_source),
                    vault: VaultProvision::Unsupported,
                    broker: None,
                    resilience,
                })
            }
        }
    }
}

#[cfg(test)]
#[path = "accounts_persisted_model_tests.rs"]
mod persisted_model_tests;

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod accounts_tests;

#[cfg(test)]
#[path = "account_wait_consistency_tests.rs"]
mod account_wait_consistency_tests;

#[cfg(test)]
#[path = "account_receipt_publication_tests.rs"]
mod account_receipt_publication_tests;

#[cfg(test)]
#[path = "accounts_catalog_ownership_tests.rs"]
mod catalog_ownership;

#[cfg(test)]
#[path = "quota_catalog_freshness/mod.rs"]
mod quota_catalog_freshness;

#[cfg(test)]
#[path = "accounts_partial_write_tests.rs"]
mod partial_write_tests;

#[cfg(all(test, feature = "android-standalone"))]
#[path = "android_accounts_tests.rs"]
mod android_accounts_tests;

#[cfg(test)]
#[path = "accounts_provider_rebind_tests.rs"]
mod provider_rebind_tests;
