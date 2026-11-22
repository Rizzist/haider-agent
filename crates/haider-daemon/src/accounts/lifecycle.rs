//! Account lifecycle authority, independent of management publication.
use super::*;
use crate::provider_registry::{CatalogEvidenceCache, ProviderRegistryDocumentV1};

pub(super) fn pending_error() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog is unavailable or its account has a lifecycle change pending; finish the change or reselect the account and model",
        true,
    )
}

#[derive(Clone)]
pub(super) struct Authority {
    profile: String,
    store: SqliteStoreHandle,
    cache: CatalogEvidenceCache,
    current: Arc<StdMutex<Membership>>,
    dirty: Arc<StdMutex<HashSet<String>>>,
    failed: Arc<AtomicBool>,
    #[cfg(test)]
    reconciliation_attempts: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
struct Membership {
    descriptors: Vec<CredentialDescriptor>,
    profiles: HashMap<String, ProviderProfileV1>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AccountChangeState {
    provider: String,
    alias: String,
    expected: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ProviderChangeState {
    provider: String,
    expected: String,
}

#[cfg(test)]
struct ReconciliationAttempt(Option<Arc<std::sync::atomic::AtomicUsize>>);

#[cfg(test)]
impl Drop for ReconciliationAttempt {
    fn drop(&mut self) {
        if let Some(attempts) = &self.0 {
            attempts.fetch_add(1, Ordering::Release);
        }
    }
}

impl Authority {
    pub(super) fn catalog_store(&self) -> SqliteStoreHandle {
        self.store.clone()
    }

    pub(super) fn producer(
        &self,
        provider: &str,
        alias: Option<&str>,
        published_profile: &ProviderProfileV1,
        published_descriptor: Option<&CredentialDescriptor>,
    ) -> Result<(Option<CatalogProducer>, String), HaiderError> {
        let current = self.current.lock().map_err(|_| pending_error())?;
        let profile = current
            .profiles
            .get(provider)
            .filter(|p| p.enabled)
            .ok_or_else(pending_error)?;
        let descriptor = current.descriptors.iter().find(|row| {
            row.provider == provider
                && alias.map_or(row.active, |alias| row.alias.as_str() == alias)
        });
        if descriptor.is_some_and(|row| !usable(&row.status))
            || (matches!(
                profile.auth_requirement,
                ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth
            ) && descriptor.is_none())
        {
            return Err(pending_error());
        }
        if !same_dispatch_profile(profile, published_profile)
            || descriptor.map(|row| ProviderModelCacheKey::for_account(provider, row))
                != published_descriptor.map(|row| ProviderModelCacheKey::for_account(provider, row))
        {
            return Err(pending_error());
        }
        let producer = catalog_producer_for_profile(&self.profile, profile, descriptor);
        let scope = self.scope(profile, descriptor);
        let catalog_scope = producer.as_ref().map(catalog_evidence_scope);
        if catalog_scope.as_deref() != Some(scope.as_str())
            && matches!(
                self.cache
                    .lock()
                    .map_err(|_| pending_error())?
                    .facts
                    .get(&scope),
                Some(crate::provider_registry::AccountCatalogFacts::Updating)
            )
        {
            return Err(pending_error());
        }
        Ok((producer, scope))
    }

    fn scope(
        &self,
        profile: &ProviderProfileV1,
        descriptor: Option<&CredentialDescriptor>,
    ) -> String {
        if let Some(producer) = catalog_producer_for_profile(&self.profile, profile, descriptor)
            && (producer.alias.is_some() || descriptor.is_none())
        {
            return catalog_evidence_scope(&producer);
        }
        blake3::hash(serde_json::json!({
            "v": 1, "profile": self.profile, "provider": profile.provider_id,
            "origin": profile.base_url, "auth": profile.auth_requirement, "api_family": profile.api_family,
            "account": descriptor.map(|row| String::from(ProviderModelCacheKey::for_account(&row.provider, row))),
        }).to_string().as_bytes()).to_hex().to_string()
    }

    fn begin(
        &self,
        scope: String,
        account: Option<&AccountChangeState>,
        provider: Option<&ProviderChangeState>,
    ) -> Result<(), HaiderError> {
        let account = account
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| pending_error())?;
        let provider = provider
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| pending_error())?;
        self.dirty
            .lock()
            .map_err(|_| pending_error())?
            .insert(scope.clone());
        {
            let mut evidence = self.cache.lock().map_err(|_| pending_error())?;
            evidence.generation = evidence.generation.wrapping_add(1);
            evidence.facts.insert(
                scope.clone(),
                crate::provider_registry::AccountCatalogFacts::Updating,
            );
        }
        // This port is used only inside the existing synchronous descriptor /
        // registry persistence boundary. Commit the fence before touching either
        // file; a failed fence write aborts the mutation.
        self.store
            .begin_account_lifecycle_change_with_state_blocking(
                &scope,
                account.as_deref(),
                provider.as_deref(),
            )
            .inspect_err(|_| self.failed.store(true, Ordering::Release))
    }

    fn account_state(current: &Membership, provider: &str, alias: &str) -> String {
        let descriptor = current
            .descriptors
            .iter()
            .find(|row| row.provider == provider && row.alias.as_str() == alias);
        let state = serde_json::json!({
            "provider": provider, "alias": alias,
            "descriptor": descriptor.map(|row| serde_json::json!({
                "identity": String::from(ProviderModelCacheKey::for_account(provider, row)),
                "usable": usable(&row.status),
            })),
        });
        blake3::hash(state.to_string().as_bytes())
            .to_hex()
            .to_string()
    }

    fn provider_state(current: &Membership, provider: &str) -> String {
        let state = serde_json::json!({
            "provider": provider,
            "profile": current.profiles.get(provider).map(|profile| serde_json::json!({
                "origin": profile.base_url, "auth": profile.auth_requirement,
                "api_family": profile.api_family, "enabled": profile.enabled,
                "models": profile.configured_models,
            })),
        });
        blake3::hash(state.to_string().as_bytes())
            .to_hex()
            .to_string()
    }

    fn usable_scopes(&self, current: &Membership, provider: Option<&str>) -> HashSet<String> {
        let mut scopes = HashSet::new();
        for profile in current.profiles.values().filter(|profile| {
            profile.enabled && provider.is_none_or(|provider| profile.provider_id == provider)
        }) {
            if profile.auth_requirement == ProviderAuthRequirementWire::None {
                scopes.insert(self.scope(profile, None));
            }
            for descriptor in current
                .descriptors
                .iter()
                .filter(|row| row.provider == profile.provider_id && usable(&row.status))
            {
                scopes.insert(self.scope(profile, Some(descriptor)));
            }
        }
        scopes
    }

    /// Publication cannot turn an unchanged old target into a completed write.
    /// Retired scopes are already unusable; current scopes must satisfy every
    /// recorded account and provider obligation independently.
    fn confirms(
        &self,
        change: &haider_store::AccountLifecycleChangeState,
    ) -> Result<bool, HaiderError> {
        let account = change
            .account_state
            .as_deref()
            .map(serde_json::from_str::<AccountChangeState>)
            .transpose()
            .map_err(|_| pending_error())?;
        let provider = change
            .provider_state
            .as_deref()
            .map(serde_json::from_str::<ProviderChangeState>)
            .transpose()
            .map_err(|_| pending_error())?;
        let current = self.current.lock().map_err(|_| pending_error())?;
        if !self.usable_scopes(&current, None).contains(&change.scope) {
            return Ok(true);
        }
        if account.is_none() && provider.is_none() {
            return Ok(false);
        }
        if let Some(account) = account {
            let descriptor = current.descriptors.iter().find(|row| {
                row.provider == account.provider && row.alias.as_str() == account.alias
            });
            let target_matches = current
                .profiles
                .get(&account.provider)
                .zip(descriptor)
                .is_some_and(|(profile, descriptor)| {
                    self.scope(profile, Some(descriptor)) == change.scope
                });
            if !target_matches
                || account.expected.as_ref()
                    != Some(&Self::account_state(
                        &current,
                        &account.provider,
                        &account.alias,
                    ))
            {
                return Ok(false);
            }
        }
        if let Some(provider) = provider
            && (!self
                .usable_scopes(&current, Some(&provider.provider))
                .contains(&change.scope)
                || provider.expected != Self::provider_state(&current, &provider.provider))
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn changing_accounts(&self, next: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        let current = self.current.lock().map_err(|_| pending_error())?.clone();
        let future = Membership {
            descriptors: next.to_vec(),
            profiles: current.profiles.clone(),
        };
        for old in &current.descriptors {
            let new = next.iter().find(|row| row.alias == old.alias);
            if new.is_none_or(|new| invalidates(old, new))
                && let Some(profile) = current.profiles.get(&old.provider)
            {
                let state = AccountChangeState {
                    provider: old.provider.clone(),
                    alias: old.alias.as_str().into(),
                    expected: Some(Self::account_state(
                        &future,
                        &old.provider,
                        old.alias.as_str(),
                    )),
                };
                self.begin(self.scope(profile, Some(old)), Some(&state), None)?;
                if let Some(new) = new {
                    let state = AccountChangeState {
                        provider: new.provider.clone(),
                        alias: new.alias.as_str().into(),
                        expected: Some(Self::account_state(
                            &future,
                            &new.provider,
                            new.alias.as_str(),
                        )),
                    };
                    if let Some(profile) = current.profiles.get(&new.provider) {
                        self.begin(self.scope(profile, Some(new)), Some(&state), None)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn changing_profiles(&self, next: &[ProviderProfileV1]) -> Result<(), HaiderError> {
        let current = self.current.lock().map_err(|_| pending_error())?.clone();
        let future = Membership {
            descriptors: current.descriptors.clone(),
            profiles: next
                .iter()
                .cloned()
                .map(|profile| (profile.provider_id.clone(), profile))
                .collect(),
        };
        for old in current.profiles.values() {
            let new = next.iter().find(|row| row.provider_id == old.provider_id);
            if new.is_some_and(|new| same_dispatch_profile(old, new)) {
                continue;
            }
            let state = ProviderChangeState {
                provider: old.provider_id.clone(),
                expected: Self::provider_state(&future, &old.provider_id),
            };
            for descriptor in std::iter::once(None).chain(current.descriptors.iter().map(Some)) {
                if descriptor.is_none_or(|row| row.provider == old.provider_id) {
                    self.begin(self.scope(old, descriptor), None, Some(&state))?;
                    if let Some(new) = new {
                        self.begin(self.scope(new, descriptor), None, Some(&state))?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn usable(status: &CredentialStatus) -> bool {
    matches!(
        status,
        CredentialStatus::Ok | CredentialStatus::Limited { .. }
    )
}

fn invalidates(old: &CredentialDescriptor, new: &CredentialDescriptor) -> bool {
    old.provider != new.provider
        || old.incarnation != new.incarnation
        || old.auth_method != new.auth_method
        || old.base_url != new.base_url
        || ProviderModelCacheKey::for_account(&old.provider, old)
            != ProviderModelCacheKey::for_account(&new.provider, new)
        || (usable(&old.status) != usable(&new.status))
}

fn same_dispatch_profile(old: &ProviderProfileV1, new: &ProviderProfileV1) -> bool {
    old.base_url == new.base_url
        && old.auth_requirement == new.auth_requirement
        && old.api_family == new.api_family
        && old.enabled == new.enabled
        && old.configured_models == new.configured_models
}

struct Descriptors {
    inner: Box<dyn StoreLike>,
    authority: Authority,
}
impl StoreLike for Descriptors {
    fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
        self.inner.load()
    }
    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        self.inner
            .reserve_incarnation(floor)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))
    }
    fn before_replace(&self, previous: &CredentialDescriptor) -> Result<(), HaiderError> {
        let current = self
            .authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .clone();
        if let Some(profile) = current.profiles.get(&previous.provider) {
            let state = AccountChangeState {
                provider: previous.provider.clone(),
                alias: previous.alias.as_str().into(),
                expected: None,
            };
            self.authority.begin(
                self.authority.scope(profile, Some(previous)),
                Some(&state),
                None,
            )?;
        }
        self.inner
            .before_replace(previous)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))
    }
    fn save(&self, next: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        self.authority.changing_accounts(next)?;
        self.inner
            .save(next)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))?;
        self.authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .descriptors = next.to_vec();
        Ok(())
    }
}

struct Profiles {
    inner: Box<dyn ProviderRegistryStoreLike>,
    authority: Authority,
}
impl ProviderRegistryStoreLike for Profiles {
    fn load(&self) -> Result<Vec<ProviderProfileV1>, HaiderError> {
        self.inner.load()
    }
    fn load_document(&self) -> Result<ProviderRegistryDocumentV1, HaiderError> {
        self.inner.load_document()
    }
    fn save(&self, next: &[ProviderProfileV1]) -> Result<(), HaiderError> {
        self.authority.changing_profiles(next)?;
        self.inner
            .save(next)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))?;
        self.authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .profiles = next
            .iter()
            .map(|p| (p.provider_id.clone(), p.clone()))
            .collect();
        Ok(())
    }
    fn save_bootstrap(&self, next: &[ProviderProfileV1]) -> Result<(), HaiderError> {
        self.save(next)
    }
    fn set_catalog_evidence(
        &self,
        scope: &str,
        evidence: Option<crate::provider_registry::CatalogEvidenceV1>,
    ) -> Result<(), HaiderError> {
        self.inner.set_catalog_evidence(scope, evidence)
    }
}

type Accounts = AccountStore<Box<dyn StoreLike>>;
type Providers = ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>;

pub(super) fn wrap(
    profile: String,
    store: SqliteStoreHandle,
    accounts: AccountStore<Box<dyn StoreLike>>,
    providers: ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> (Accounts, Providers, Authority) {
    let authority = Authority {
        profile,
        store,
        cache: providers.catalog_evidence_cache(),
        dirty: Arc::new(StdMutex::new(HashSet::new())),
        failed: Arc::new(AtomicBool::new(false)),
        #[cfg(test)]
        reconciliation_attempts: Arc::default(),
        current: Arc::new(StdMutex::new(Membership {
            descriptors: accounts.list().to_vec(),
            profiles: providers.catalog_profiles(),
        })),
    };
    let accounts = accounts.map_store(|inner| {
        Box::new(Descriptors {
            inner,
            authority: authority.clone(),
        }) as Box<dyn StoreLike>
    });
    let providers = providers.map_store(|inner| {
        Box::new(Profiles {
            inner,
            authority: authority.clone(),
        }) as Box<dyn ProviderRegistryStoreLike>
    });
    (accounts, providers, authority)
}

pub(super) fn install(mut config: AccountActorConfig) -> (AccountActorConfig, Authority) {
    let existing = config.management.as_ref().and_then(|management| {
        management
            .catalog_evidence
            .lock()
            .ok()?
            .as_ref()?
            .lifecycle
            .clone()
    });
    if let Some(authority) = existing {
        return (config, authority);
    }
    let (accounts, providers, authority) = wrap(
        config.profile_id.clone(),
        config.store.clone(),
        config.accounts,
        config.providers,
    );
    config.accounts = accounts;
    config.providers = providers;
    (config, authority)
}

/// Roll forward pending lifecycle changes only after all receipts, pruning and
/// publication succeeded. A failed revision cannot qualify through a fallback
/// publication at the old revision. Restarts run the same reconciliation.
pub(super) async fn finish(
    store: &SqliteStoreHandle,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    reconciling: bool,
) -> Result<(), HaiderError> {
    let Some(management) = management else {
        return Ok(());
    };
    let authority = management
        .catalog_evidence
        .lock()
        .map_err(|_| pending_error())?
        .as_ref()
        .and_then(|context| context.lifecycle.clone());
    let Some(authority) = authority else {
        return Ok(());
    };
    #[cfg(test)]
    let _observed_attempt =
        ReconciliationAttempt(reconciling.then(|| Arc::clone(&authority.reconciliation_attempts)));
    if authority.failed.load(Ordering::Acquire) {
        return Err(pending_error());
    }
    let dirty = authority.dirty.lock().map_err(|_| pending_error())?.clone();
    let pending = store
        .pending_account_lifecycle_change_states()
        .await?
        .into_iter()
        .filter(|change| reconciling || dirty.contains(&change.scope))
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return Ok(());
    }
    let mut published = management.read().ok_or_else(pending_error)?;
    if published.descriptors != accounts.list()
        || published.catalog_profiles != providers.catalog_profiles()
    {
        return Ok(());
    }
    if store
        .login_receipts()
        .await?
        .iter()
        .any(|r| r.state == "pending")
        || store
            .account_add_receipts()
            .await?
            .iter()
            .any(|r| r.state == "pending")
        || store
            .provider_management_receipts()
            .await?
            .iter()
            .any(|r| r.state == "pending")
        || store
            .management_receipts(ACCOUNT_REMOVE_METHOD.into())
            .await?
            .iter()
            .any(|r| r.state == "pending")
    {
        return Ok(());
    }
    let keep = accounts
        .list()
        .iter()
        .filter(|d| catalog_is_account_scoped(&d.provider, providers))
        .map(|d| ProviderModelCacheKey::for_account(&d.provider, d).into())
        .collect();
    let private = providers
        .catalog_profiles()
        .keys()
        .filter(|p| catalog_is_account_scoped(p, providers))
        .cloned()
        .collect();
    store.prune_provider_model_caches(keep, private).await?;
    // Source/status changes have no management receipt to advance their
    // revision after a crash. Publish the reconciled durable state explicitly;
    // any failed transaction or publication leaves the lifecycle record intact.
    if reconciling
        && pending
            .iter()
            .any(|change| published.revision <= change.started_revision)
    {
        let revision = store.advance_management_revision().await?;
        management.publish(
            revision,
            accounts.list().to_vec(),
            catalog_summaries(accounts, providers),
            providers.catalog_owners(),
            providers.catalog_profiles(),
        );
        published = management.read().ok_or_else(pending_error)?;
        if published.revision != revision
            || published.descriptors != accounts.list()
            || published.catalog_profiles != providers.catalog_profiles()
        {
            return Err(pending_error());
        }
    }
    for change in pending {
        if published.revision <= change.started_revision || !authority.confirms(&change)? {
            continue;
        }
        let scope = change.scope;
        store
            .complete_account_lifecycle_change(scope.clone())
            .await?;
        if let Some(context) = management
            .catalog_evidence
            .lock()
            .map_err(|_| pending_error())?
            .as_ref()
        {
            let mut evidence = context.cache.lock().map_err(|_| pending_error())?;
            evidence.facts.remove(&scope);
            evidence.generation = evidence.generation.wrapping_add(1);
        }
    }
    Ok(())
}

#[cfg(test)]
impl Authority {
    pub(super) fn reconciliation_attempts(&self) -> usize {
        self.reconciliation_attempts.load(Ordering::Acquire)
    }
    pub(super) fn scope_for_account(
        &self,
        profile: &ProviderProfileV1,
        descriptor: Option<&CredentialDescriptor>,
    ) -> String {
        self.scope(profile, descriptor)
    }
    pub(super) fn wrap_descriptors(&self, inner: Box<dyn StoreLike>) -> Box<dyn StoreLike> {
        Box::new(Descriptors {
            inner,
            authority: self.clone(),
        })
    }
    pub(super) fn wrap_profiles(
        &self,
        inner: Box<dyn ProviderRegistryStoreLike>,
    ) -> Box<dyn ProviderRegistryStoreLike> {
        Box::new(Profiles {
            inner,
            authority: self.clone(),
        })
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) enum RemovalFailure {
    VaultDeletion,
    LostWorker,
}

#[cfg(test)]
pub(super) struct RemovalProbe {
    pub reached: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
    failure: Option<RemovalFailure>,
}

#[cfg(test)]
static REMOVAL_PROBES: StdMutex<Vec<(ManagementSnapshot, Arc<RemovalProbe>)>> =
    StdMutex::new(Vec::new());

#[cfg(test)]
pub(super) fn install_removal_probe(
    management: &ManagementSnapshot,
    failure: Option<RemovalFailure>,
) -> Arc<RemovalProbe> {
    let probe = Arc::new(RemovalProbe {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        failure,
    });
    REMOVAL_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((management.clone(), probe.clone()));
    probe
}

#[cfg(test)]
pub(super) async fn pause_removal(
    management: Option<&ManagementSnapshot>,
) -> Result<(), HaiderError> {
    let Some(management) = management else {
        return Ok(());
    };
    let probe = {
        let mut probes = REMOVAL_PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        probes
            .iter()
            .position(|(candidate, _)| Arc::ptr_eq(&candidate.inner, &management.inner))
            .map(|i| probes.remove(i).1)
    };
    if let Some(probe) = probe {
        probe.reached.notify_one();
        probe.release.notified().await;
        if let Some(failure) = probe.failure {
            return Err(HaiderError::new(
                ErrorCode::Internal,
                format!("synthetic account removal {failure:?}"),
                true,
            ));
        }
    }
    Ok(())
}

/// The actor serializes operations; only scopes touched by this operation may
/// retire after its explicit successful completion. Failed older work is retained.
pub(super) fn begin_command(management: Option<&ManagementSnapshot>) {
    if let Some(authority) =
        management.and_then(|m| m.catalog_evidence.lock().ok()?.as_ref()?.lifecycle.clone())
    {
        authority
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        authority.failed.store(false, Ordering::Release);
    }
}
