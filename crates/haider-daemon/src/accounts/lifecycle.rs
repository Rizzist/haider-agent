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
    prepared: Arc<StdMutex<HashMap<CredentialAlias, PreparedIntake>>>,
    vault: Arc<StdMutex<Option<VaultBoundary>>>,
    #[cfg(test)]
    reconciliation_attempts: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
struct VaultBoundary {
    source: std::sync::Weak<dyn Vault>,
    guarded: std::sync::Weak<dyn Vault>,
}

#[derive(Clone)]
struct Membership {
    descriptors: Vec<CredentialDescriptor>,
    profiles: HashMap<String, ProviderProfileV1>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct AccountChangeState {
    provider: String,
    alias: String,
    expected: Option<String>,
    // Credential intake is independent of later status/configuration writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    intake: Option<String>,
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

const UNPROVEN_INTAKE: &str = "unproven credential write";

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntakeKind {
    Vault,
    Source,
    Metadata,
}

#[derive(Clone)]
struct PreparedIntake {
    state: String,
    kind: IntakeKind,
    value_hash: Option<String>,
}

impl Authority {
    pub(super) fn guard_vault(&self, inner: Arc<dyn Vault>) -> Arc<dyn Vault> {
        let mut boundary = self
            .vault
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = boundary.as_ref()
            && let Some(guarded) = existing.guarded.upgrade()
            && (Arc::ptr_eq(&guarded, &inner)
                || existing
                    .source
                    .upgrade()
                    .is_some_and(|source| Arc::ptr_eq(&source, &inner)))
        {
            return guarded;
        }
        let guarded = Arc::new(Credentials {
            inner: inner.clone(),
            authority: self.clone(),
        }) as Arc<dyn Vault>;
        *boundary = Some(VaultBoundary {
            source: Arc::downgrade(&inner),
            guarded: Arc::downgrade(&guarded),
        });
        guarded
    }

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
        let mut account = account.cloned();
        if let Some(account) = account.as_mut()
            && account.intake.is_none()
        {
            for change in self
                .store
                .pending_account_lifecycle_change_states_blocking()?
            {
                if change.scope == scope {
                    let prior = change
                        .account_state
                        .as_deref()
                        .map(serde_json::from_str::<AccountChangeState>)
                        .transpose()
                        .map_err(|_| pending_error())?;
                    account.intake = prior.and_then(|prior| prior.intake);
                    break;
                }
            }
        }
        let account = account
            .as_ref()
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

    fn credential_state(descriptor: &CredentialDescriptor) -> String {
        let mut coordinate = descriptor.clone();
        coordinate.incarnation = 0;
        blake3::hash(serde_json::json!({
            "account": String::from(ProviderModelCacheKey::for_account(&coordinate.provider, &coordinate)),
            "digest": coordinate.credential_digest,
            "subject": coordinate.account_identity.as_ref().and_then(|identity| identity.subject_hash.as_deref()),
        }).to_string().as_bytes()).to_hex().to_string()
    }

    pub(super) fn confirm_credential_intakes(
        &self,
        descriptor: Option<&CredentialDescriptor>,
        changes: &[haider_store::AccountLifecycleChangeState],
    ) -> Result<(), HaiderError> {
        let Some(descriptor) = descriptor else {
            return Ok(());
        };
        for change in changes {
            let account = change
                .account_state
                .as_deref()
                .map(serde_json::from_str::<AccountChangeState>)
                .transpose()
                .map_err(|_| pending_error())?;
            if let Some(account) = account
                && account.provider == descriptor.provider
                && account.alias == descriptor.alias.as_str()
                && let Some(expected) = account.intake
            {
                let current = self.current.lock().map_err(|_| pending_error())?;
                let current = current
                    .descriptors
                    .iter()
                    .find(|row| {
                        row.alias == descriptor.alias && row.provider == descriptor.provider
                    })
                    .ok_or_else(pending_error)?;
                if expected != Self::credential_state(current) {
                    return Err(pending_error());
                }
            }
        }
        Ok(())
    }

    fn set_intake_state(&self, alias: &CredentialAlias, state: &str) -> Result<(), HaiderError> {
        for change in self
            .store
            .pending_account_lifecycle_change_states_blocking()?
        {
            let account = change
                .account_state
                .as_deref()
                .map(serde_json::from_str::<AccountChangeState>)
                .transpose()
                .map_err(|_| pending_error())?;
            if let Some(mut account) = account.filter(|account| account.alias == alias.as_str()) {
                account.intake = Some(state.into());
                self.begin(change.scope, Some(&account), None)?;
            }
        }
        Ok(())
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

    fn present_scopes(&self, current: &Membership, provider: Option<&str>) -> HashSet<String> {
        let mut scopes = HashSet::new();
        for profile in current
            .profiles
            .values()
            .filter(|profile| provider.is_none_or(|provider| profile.provider_id == provider))
        {
            if profile.auth_requirement == ProviderAuthRequirementWire::None {
                scopes.insert(self.scope(profile, None));
            }
            for descriptor in current
                .descriptors
                .iter()
                .filter(|row| row.provider == profile.provider_id)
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
        if let Some(account) = account.as_ref()
            && let Some(descriptor) = current
                .descriptors
                .iter()
                .find(|row| row.provider == account.provider && row.alias.as_str() == account.alias)
            && account
                .intake
                .as_ref()
                .is_some_and(|expected| expected != &Self::credential_state(descriptor))
        {
            return Ok(false);
        }
        if !self.present_scopes(&current, None).contains(&change.scope) {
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
                .present_scopes(&current, Some(&provider.provider))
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
                    intake: None,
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
                        intake: None,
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
impl Descriptors {
    fn check_refresh(&self, next: &CredentialDescriptor) -> Result<(), HaiderError> {
        let changes = self
            .authority
            .store
            .pending_account_lifecycle_change_states_blocking()?;
        let plan = self
            .authority
            .prepared
            .lock()
            .map_err(|_| pending_error())?
            .get(&next.alias)
            .cloned();
        if let Some(plan) = plan.filter(|plan| plan.state == Authority::credential_state(next)) {
            if plan.kind == IntakeKind::Source {
                return Ok(());
            }
            if plan.kind == IntakeKind::Vault && plan.value_hash.is_some() {
                let mut acknowledged = true;
                for change in &changes {
                    let account = change
                        .account_state
                        .as_deref()
                        .map(serde_json::from_str::<AccountChangeState>)
                        .transpose()
                        .map_err(|_| pending_error())?;
                    if let Some(account) = account.filter(|account| {
                        account.provider == next.provider && account.alias == next.alias.as_str()
                    }) {
                        acknowledged &= account.intake.as_deref() == Some(plan.state.as_str());
                    }
                }
                if acknowledged {
                    return Ok(());
                }
            }
        }
        self.authority
            .confirm_credential_intakes(Some(next), &changes)
    }
    fn prepare_intake(
        &self,
        next: &CredentialDescriptor,
        kind: IntakeKind,
    ) -> Result<(), HaiderError> {
        let mut future = self
            .authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .descriptors
            .clone();
        if let Some(row) = future.iter_mut().find(|row| row.alias == next.alias) {
            *row = next.clone();
        }
        self.authority.changing_accounts(&future)?;
        let current = self
            .authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .clone();
        let intended = Membership {
            descriptors: future,
            profiles: current.profiles.clone(),
        };
        if let Some(profile) = current.profiles.get(&next.provider) {
            let scope = self.authority.scope(profile, Some(next));
            let changes = self
                .authority
                .store
                .pending_account_lifecycle_change_states_blocking()?;
            for change in changes {
                let prior = change
                    .account_state
                    .as_deref()
                    .map(serde_json::from_str::<AccountChangeState>)
                    .transpose()
                    .map_err(|_| pending_error())?;
                if let Some(mut prior) = prior.filter(|prior| {
                    prior.provider == next.provider && prior.alias == next.alias.as_str()
                }) {
                    prior.intake = Some(if kind == IntakeKind::Vault {
                        UNPROVEN_INTAKE.into()
                    } else {
                        Authority::credential_state(next)
                    });
                    if change.scope == scope {
                        prior.expected = Some(Authority::account_state(
                            &intended,
                            &next.provider,
                            next.alias.as_str(),
                        ));
                    }
                    self.authority.begin(change.scope, Some(&prior), None)?;
                }
            }
        }

        self.authority
            .prepared
            .lock()
            .map_err(|_| pending_error())?
            .insert(
                next.alias.clone(),
                PreparedIntake {
                    state: Authority::credential_state(next),
                    kind,
                    value_hash: None,
                },
            );
        Ok(())
    }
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
                intake: None,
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
    fn before_identity_refresh(&self, next: &CredentialDescriptor) -> Result<(), HaiderError> {
        self.check_refresh(next)?;
        self.prepare_intake(next, IntakeKind::Vault)?;
        self.inner.before_identity_refresh(next)
    }
    fn before_credential_intake(&self, next: &CredentialDescriptor) -> Result<(), HaiderError> {
        self.prepare_intake(next, IntakeKind::Vault)?;
        self.inner.before_credential_intake(next)
    }
    fn before_identity_update(&self, next: &CredentialDescriptor) -> Result<(), HaiderError> {
        self.check_refresh(next)?;
        self.prepare_intake(next, IntakeKind::Metadata)?;
        self.inner.before_identity_update(next)
    }
    fn before_source_identity(&self, next: &CredentialDescriptor) -> Result<(), HaiderError> {
        self.prepare_intake(next, IntakeKind::Source)?;
        self.inner.before_source_identity(next)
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
        prepared: Arc::default(),
        vault: Arc::default(),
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
        config.vault = authority.guard_vault(config.vault);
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
    config.vault = authority.guard_vault(config.vault);
    (config, authority)
}

// A committed removal supersedes earlier configuration receipts for the same
// provider. They remain in the journal so restart reconciliation preserves
// ordering, but cannot make that completed removal an unfinished change.
fn pending_provider_work(rows: &[haider_store::ManagementReceiptRow]) -> Result<bool, HaiderError> {
    let mut removed = HashSet::new();
    for row in rows.iter().rev() {
        if row.state == "committed" && row.method == PROVIDER_REMOVE_METHOD {
            let identity: ProviderRemoveIdentity =
                serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
            removed.insert(identity.provider);
        } else if row.state == "pending" {
            if row.method == PROVIDER_CONFIGURE_METHOD {
                let identity: ProviderConfigureIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                if removed.contains(&identity.input.provider) {
                    continue;
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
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
    // A committed receipt is not proof that its staged credential was removed.
    // A later intake/heal must not complete that unfinished cleanup either.
    let vault = authority
        .vault
        .lock()
        .map_err(|_| pending_error())?
        .as_ref()
        .and_then(|boundary| boundary.source.upgrade());
    if let Some(vault) = vault {
        let aliases = tokio::task::spawn_blocking(move || vault.list())
            .await
            .map_err(|_| pending_error())??;
        if aliases
            .iter()
            .any(|alias| alias.as_str().starts_with("__oauth_stage_"))
        {
            return Err(pending_error());
        }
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
        || pending_provider_work(&store.provider_management_receipts().await?)?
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
    pub(super) fn wrap_vault(&self, inner: Arc<dyn Vault>) -> Arc<dyn Vault> {
        self.guard_vault(inner)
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
        authority
            .prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        authority.failed.store(false, Ordering::Release);
    }
}

/// A fresh source read may attest an earlier pending change without changing
/// its descriptor again. Such work still needs a successful publication retry.
pub(super) fn has_command_changes(management: Option<&ManagementSnapshot>) -> bool {
    management
        .and_then(|m| m.catalog_evidence.lock().ok()?.as_ref()?.lifecycle.clone())
        .is_some_and(|authority| {
            authority
                .dirty
                .lock()
                .map_or(true, |dirty| !dirty.is_empty())
        })
}

/// Successful replies require both publication and retirement of every scope
/// touched by this command. `finish` can conservatively retain a record; that is
/// a refusal, never an advertised success.
pub(super) async fn complete_command(
    store: &SqliteStoreHandle,
    management: Option<&ManagementSnapshot>,
    accounts: &AccountStore<Box<dyn StoreLike>>,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
) -> Result<(), HaiderError> {
    let authority =
        management.and_then(|m| m.catalog_evidence.lock().ok()?.as_ref()?.lifecycle.clone());
    if let Some(authority) = authority {
        let dirty = authority.dirty.lock().map_err(|_| pending_error())?.clone();
        if dirty.is_empty() {
            return Ok(());
        }
        finish(store, management, accounts, providers, false).await?;
        if store
            .pending_account_lifecycle_changes()
            .await?
            .iter()
            .any(|(scope, _)| dirty.contains(scope))
        {
            return Err(pending_error());
        }
    }
    Ok(())
}

/// Final persistence port: a new caller that forgets to declare its intended
/// account can never replace a retained route's credential without a fence.
struct Credentials {
    inner: Arc<dyn Vault>,
    authority: Authority,
}
impl Credentials {
    fn before_write(&self, alias: &CredentialAlias) -> Result<(), HaiderError> {
        if self
            .authority
            .prepared
            .lock()
            .map_err(|_| pending_error())?
            .get(alias)
            .is_some_and(|plan| plan.kind == IntakeKind::Vault)
        {
            return Ok(());
        }
        let current = self
            .authority
            .current
            .lock()
            .map_err(|_| pending_error())?
            .clone();
        if let Some(previous) = current.descriptors.iter().find(|row| &row.alias == alias)
            && let Some(profile) = current.profiles.get(&previous.provider)
        {
            let state = AccountChangeState {
                provider: previous.provider.clone(),
                alias: alias.as_str().into(),
                intake: Some(UNPROVEN_INTAKE.into()),
                expected: None,
            };
            self.authority.begin(
                self.authority.scope(profile, Some(previous)),
                Some(&state),
                None,
            )?;
        }
        Ok(())
    }
}
impl Vault for Credentials {
    fn put(&self, alias: &CredentialAlias, bytes: &[u8]) -> Result<(), HaiderError> {
        let unchanged = self
            .inner
            .resolve(alias)
            .ok()
            .is_some_and(|old| bool::from(old.expose_secret().ct_eq(bytes)));
        if !unchanged {
            self.before_write(alias)?;
        }
        let value_hash = blake3::hash(bytes).to_hex().to_string();
        let acknowledged = {
            let mut prepared = self
                .authority
                .prepared
                .lock()
                .map_err(|_| pending_error())?;
            prepared
                .get_mut(alias)
                .filter(|plan| plan.kind == IntakeKind::Vault)
                .and_then(|plan| {
                    let expected = plan.value_hash.get_or_insert_with(|| value_hash.clone());
                    (*expected == value_hash).then(|| plan.state.clone())
                })
        };
        self.authority.set_intake_state(alias, UNPROVEN_INTAKE)?;
        self.inner
            .put(alias, bytes)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))?;
        // Rollback writes are not the intended replacement. Their successful
        // persistence must not acknowledge the failed intake.
        if let Some(state) = acknowledged {
            self.authority.set_intake_state(alias, &state)?;
        }
        Ok(())
    }
    fn resolve(&self, alias: &CredentialAlias) -> Result<SecretHandle, HaiderError> {
        self.inner.resolve(alias)
    }
    fn delete(&self, alias: &CredentialAlias) -> Result<(), HaiderError> {
        self.before_write(alias)?;
        self.inner
            .delete(alias)
            .inspect_err(|_| self.authority.failed.store(true, Ordering::Release))
    }
    fn list(&self) -> Result<Vec<CredentialAlias>, HaiderError> {
        self.inner.list()
    }
    fn try_refresh_lock(
        &self,
        alias: &CredentialAlias,
    ) -> Result<Option<haider_accounts::VaultRefreshLock>, HaiderError> {
        self.inner.try_refresh_lock(alias)
    }
}
