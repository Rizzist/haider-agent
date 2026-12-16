//! Loopback-only, synthetic OAuth fixture for real CLI park/rotation probes.
//! Run with a private HAIDER_PROFILE_DIR containing synthetic accounts.json.
//! The production account actor, broker, factory, core and recovery paths run
//! unchanged; credential storage, catalog discovery and inference are injected.
use std::collections::BTreeSet;
use std::sync::Arc;

use haider_accounts::{
    JsonFileStore, MemoryVault, OAuthIdentityV1, OAuthTokenBundleV1, StoreLike, Vault,
};
use haider_daemon::{
    AccountProviderBuilder, AccountsDependencies, DaemonConfig, DaemonDependencies,
    OAuthIdentityExpectation, OAuthIdentityVerifier, OAuthProviderCatalog,
    OAuthProviderRegistration, OAuthPublicError, ProviderFactoryConfig,
    SANCTIONED_PROVIDER_REGISTRATIONS, VaultProvision, run_with_signals_and_dependencies,
};
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::CredentialAlias;
use haider_provider::{OpenAiCompatibleProvider, Provider};
use zeroize::Zeroizing;

const PROVIDER: &str = haider_provider::OPENAI_OAUTH_PROVIDER_NAME;

struct NeverVerify;
#[async_trait::async_trait]
impl OAuthIdentityVerifier for NeverVerify {
    async fn verify(
        &self,
        _: &[u8],
        _: OAuthIdentityExpectation<'_>,
    ) -> Result<OAuthIdentityV1, OAuthPublicError> {
        Err(OAuthPublicError::new(
            "fixture_has_no_authorization_flow",
            false,
        ))
    }
}

struct LoopbackBuilder(String);
impl AccountProviderBuilder for LoopbackBuilder {
    fn providers(&self) -> BTreeSet<String> {
        BTreeSet::from([PROVIDER.into()])
    }
    fn build(
        &self,
        _: &str,
        credential: haider_accounts::SecretHandle,
        model: &str,
        alias: &CredentialAlias,
    ) -> Result<Arc<dyn Provider>, HaiderError> {
        let endpoint = format!("{}/{}/v1", self.0, alias.as_str());
        OpenAiCompatibleProvider::new(credential, model, endpoint)
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>)
            .map_err(|_| {
                HaiderError::new(
                    ErrorCode::ProviderError,
                    "cannot construct loopback fixture",
                    false,
                )
            })
    }
}

/// Optional account-specific catalog for this synthetic fixture only. Reading
/// a local fixture keeps catalog checks on loopback without a real provider.
struct FixtureCatalog(Option<std::path::PathBuf>);
#[async_trait::async_trait]
impl haider_daemon::ProviderModelDiscoverer for FixtureCatalog {
    async fn discover(
        &self,
        _: haider_provider::CatalogSource,
        _: haider_daemon::CatalogDestination,
        access_token: Option<&str>,
        _: Option<&str>,
    ) -> Result<haider_provider::DiscoveredCatalog, haider_provider::CatalogError> {
        let Some(path) = self.0.as_ref() else {
            return Err(haider_provider::CatalogError::Unsupported {
                reason: "synthetic fixture has no account catalog file".into(),
            });
        };
        let unavailable = |reason: String| haider_provider::CatalogError::Unavailable { reason };
        let alias = access_token
            .and_then(|token| token.strip_prefix("synthetic-limit-wait-access-"))
            .filter(|alias| ["lw-a", "lw-b", "lw-c"].contains(alias))
            .ok_or(haider_provider::CatalogError::Unauthorized)?;
        // A local barrier lets restart probes hold a scheduled synthetic refresh.
        while path.with_extension("hold").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let bytes = std::fs::read(path).map_err(|error| unavailable(error.to_string()))?;
        let mut document: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| unavailable(error.to_string()))?;
        let entry = document[alias].take();
        if entry
            .get("unsupported")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return Err(haider_provider::CatalogError::Unsupported {
                reason: "synthetic account listing became unsupported".into(),
            });
        }
        let models =
            serde_json::from_value(entry).map_err(|error| unavailable(error.to_string()))?;
        Ok(haider_provider::DiscoveredCatalog { models, etag: None })
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "Synthetic loopback fixture only: mint lw-a/lw-b/lw-c test bundles into a temporary MemoryVault before account startup."
)]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let origin = std::env::args()
        .nth(1)
        .ok_or("numeric loopback origin required")?;
    let url = url::Url::parse(&origin)?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none_or(|port| port == 0)
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("fixture requires http://127.0.0.1:<port>".into());
    }
    let origin = origin.trim_end_matches('/').to_owned();
    // The broker requires this public issuer label for the provider. Every
    // token below is synthetic and held only in MemoryVault; LoopbackBuilder
    // fixes inference to the validated numeric-loopback origin above.
    let issuer = SANCTIONED_PROVIDER_REGISTRATIONS
        .iter()
        .find(|row| row.provider_id == PROVIDER)
        .ok_or("fixture provider registration is unavailable")?
        .issuer;
    let profile = haider_client::resolve_profile(&haider_client::ProfileEnv::capture())?;
    let store = JsonFileStore::new(&profile.store_dir);
    let vault = Arc::new(MemoryVault::new());
    // These are intentionally minted test bundles, never loaded from a vault.
    for descriptor in store.load()? {
        if descriptor.provider != PROVIDER
            || !["lw-a", "lw-b", "lw-c"].contains(&descriptor.alias.as_str())
        {
            return Err("only synthetic lw-a/lw-b/lw-c descriptors are allowed".into());
        }
        let alias = descriptor.alias.as_str();
        let bundle = OAuthTokenBundleV1::new(
            PROVIDER.into(),
            issuer.to_owned(),
            "fixture".into(),
            None,
            "Bearer".into(),
            Zeroizing::new(format!("synthetic-limit-wait-access-{alias}").into_bytes()),
            None,
            4_102_444_800_000,
            None,
            vec!["inference".into()],
            OAuthIdentityV1 {
                subject_hash: format!("synthetic-subject-{alias}"),
                display_identity: descriptor.identity,
            },
            1,
        )?;
        vault.put(&descriptor.alias, &bundle.encode()?)?;
    }
    let registration = OAuthProviderRegistration::new(
        PROVIDER,
        issuer.to_owned(),
        format!("{origin}/authorize"),
        format!("{origin}/token"),
        "fixture",
        ["inference".to_owned()],
        "fixture",
        None,
        false,
        Arc::new(NeverVerify),
    )
    .map_err(|error| error.code)?;
    let dependencies = DaemonDependencies {
        provider_factory: ProviderFactoryConfig::AccountsWith(Arc::new(LoopbackBuilder(origin))),
        accounts: AccountsDependencies {
            vault: VaultProvision::Available(vault),
            model_discoverer: Some(Arc::new(FixtureCatalog(
                std::env::args().nth(2).map(Into::into),
            ))),
            oauth_catalog: OAuthProviderCatalog::with_test_registrations([registration])
                .map_err(|error| error.code)?,
            ..AccountsDependencies::default()
        },
        ..DaemonDependencies::default()
    };
    let config = DaemonConfig::new(profile.profile_id, profile.store_dir, profile.runtime_dir);
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()?;
            runtime.block_on(run_with_signals_and_dependencies(config, dependencies))?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        })?
        .join()
        .map_err(|_| "fixture daemon panicked")??;
    Ok(())
}
