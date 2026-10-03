//! Loopback-only, synthetic OAuth fixture for real CLI park/rotation probes.
//! Run with a private HAIDER_PROFILE_DIR containing synthetic accounts.json.
//! The production account actor, broker, factory, core and recovery paths run
//! unchanged; only credential storage and the inference adapter are injected.
use std::collections::BTreeSet;
use std::sync::Arc;

use haider_accounts::{
    JsonFileStore, MemoryVault, OAuthIdentityV1, OAuthTokenBundleV1, StoreLike, Vault,
};
use haider_daemon::{
    AccountProviderBuilder, AccountsDependencies, DaemonConfig, DaemonDependencies,
    OAuthIdentityExpectation, OAuthIdentityVerifier, OAuthProviderCatalog,
    OAuthProviderRegistration, OAuthPublicError, ProviderFactoryConfig, VaultProvision,
    run_with_signals_and_dependencies,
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
            origin.clone(),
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
        origin.clone(),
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
