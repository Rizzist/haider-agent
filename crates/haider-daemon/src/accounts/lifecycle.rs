//! Account lifecycle authority, independent of management publication.
#![allow(
    clippy::disallowed_methods,
    reason = "Sole daemon account mutation boundary: persistence adapters fence before writes and command completion follows publication."
)]
use super::*;
use crate::provider_registry::{CatalogEvidenceCache, ProviderRegistryDocumentV1};

pub(super) fn pending_error() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog has a pending account change. Finish the change or select another account",
        true,
    )
}

#[derive(Clone)]
pub(super) struct Authority {
    profile: String,
    store: SqliteStoreHandle,
    cache: CatalogEvidenceCache,
    injected_providers: std::collections::BTreeSet<String>,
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

    pub(super) fn injected_route_without_account(
        &self,
        provider: &str,
        alias: Option<&str>,
        descriptor: Option<&CredentialDescriptor>,
    ) -> bool {
        alias.is_none() && descriptor.is_none() && self.injected_providers.contains(provider)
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
            .ok_or_else(|| {
                catalog_facts::refusal(
                    "provider was removed or disabled. Choose an enabled provider",
                )
            })?;
        let descriptor = current.descriptors.iter().find(|row| {
            row.provider == provider
                && alias.map_or(row.active, |alias| row.alias.as_str() == alias)
        });
        // An explicitly registered factory owns credential resolution. Its
        // unnamed route needs no stored account; named routes and lifecycle
        // fences below still require their ordinary account evidence.
        let injected_keyless = self.injected_route_without_account(provider, alias, descriptor);
        if descriptor.is_some_and(|row| !usable(&row.status)) {
            return Err(catalog_facts::refusal(
                "account is unavailable. Restore account access or select another account",
            ));
        }
        if matches!(
            profile.auth_requirement,
            ProviderAuthRequirementWire::ApiKey | ProviderAuthRequirementWire::OAuth
        ) && descriptor.is_none()
            && !injected_keyless
        {
            return Err(catalog_facts::account_missing());
        }
        if !same_dispatch_profile(profile, published_profile)
            || descriptor.map(|row| ProviderModelCacheKey::for_account(provider, row))
                != published_descriptor.map(|row| ProviderModelCacheKey::for_account(provider, row))
        {
            return Err(catalog_facts::account_changed());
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
        injected_providers: providers.injected_providers().clone(),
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

// A later committed configuration or removal supersedes earlier configuration
// work for that provider. Other pending operations retain their own fences.
fn pending_provider_work(
    rows: &[haider_store::ManagementReceiptRow],
) -> Result<HashSet<String>, HaiderError> {
    let mut configured = HashSet::new();
    let mut pending = HashSet::new();
    for row in rows.iter().rev() {
        let provider = match row.method.as_str() {
            PROVIDER_CONFIGURE_METHOD => {
                let identity: ProviderConfigureIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                if row.state == "pending" && configured.contains(&identity.input.provider) {
                    continue;
                }
                identity.input.provider
            }
            PROVIDER_REMOVE_METHOD => {
                let identity: ProviderRemoveIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                identity.provider
            }
            ACCOUNT_SET_DEFAULT_MODEL_METHOD => {
                let identity: SetDefaultModelIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                identity.provider
            }
            PROVIDER_SET_TRUST_METHOD => {
                let identity: ProviderSetTrustIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                identity.provider
            }
            _ => return Err(pending_error()),
        };
        if row.state == "committed"
            && matches!(
                row.method.as_str(),
                PROVIDER_CONFIGURE_METHOD | PROVIDER_REMOVE_METHOD
            )
        {
            configured.insert(provider);
        } else if row.state == "pending" {
            pending.insert(provider);
        }
    }
    Ok(pending)
}

#[derive(Default)]
struct UnfinishedWork {
    accounts: HashSet<(String, String)>,
    providers: HashSet<String>,
    orphaned_stage: bool,
}

impl UnfinishedWork {
    async fn read(store: &SqliteStoreHandle, authority: &Authority) -> Result<Self, HaiderError> {
        let vault = authority
            .vault
            .lock()
            .map_err(|_| pending_error())?
            .as_ref()
            .and_then(|boundary| boundary.source.upgrade());
        let mut staged = HashSet::new();
        if let Some(vault) = vault {
            let aliases = tokio::task::spawn_blocking(move || vault.list())
                .await
                .map_err(|_| pending_error())??;
            staged.extend(
                aliases
                    .into_iter()
                    .filter(|alias| alias.as_str().starts_with("__oauth_stage_"))
                    .map(|alias| alias.as_str().to_owned()),
            );
        }
        let mut work = Self {
            providers: pending_provider_work(&store.provider_management_receipts().await?)?,
            ..Self::default()
        };
        for row in store.login_receipts().await? {
            if row.state == "pending" {
                let identity: LoginIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                work.accounts
                    .insert((identity.provider, identity.physical_alias));
            }
        }
        for row in store.account_add_receipts().await? {
            let has_stage = staged.remove(oauth_staging_alias(&row.command_id).as_str());
            if row.state == "pending" || has_stage {
                let identity: OAuthReceiptIdentity =
                    serde_json::from_str(&row.request_json).map_err(|_| pending_error())?;
                work.accounts
                    .insert((identity.provider().to_owned(), identity.alias().to_owned()));
                // Pending receipts retain their intended target. Matching can
                // publish at another alias; its committed descriptor then owns
                // cleanup, independently of the caller's proposed alias.
                if has_stage && row.state == "committed" {
                    let response = row
                        .response_json
                        .as_deref()
                        .and_then(|json| {
                            serde_json::from_str::<AccountAddReceiptResponse>(json).ok()
                        })
                        .filter(|response| {
                            response.descriptor.provider.as_str() == identity.provider()
                        });
                    if let Some(response) = response {
                        work.accounts.insert((
                            response.descriptor.provider.clone(),
                            response.descriptor.alias.as_str().to_owned(),
                        ));
                    } else {
                        work.orphaned_stage = true;
                    }
                }
            }
        }
        for row in store.account_remove_receipts().await? {
            if row.receipt.state == "pending" {
                work.accounts.insert((row.provider, row.alias));
            }
        }
        // Unknown staged writes have no account proof, so remain conservative.
        work.orphaned_stage |= !staged.is_empty();
        Ok(work)
    }

    fn blocks(
        &self,
        change: &haider_store::AccountLifecycleChangeState,
    ) -> Result<bool, HaiderError> {
        if self.orphaned_stage {
            return Ok(true);
        }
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
        if let Some(account) = &account
            && (self.providers.contains(&account.provider)
                || self
                    .accounts
                    .contains(&(account.provider.clone(), account.alias.clone())))
        {
            return Ok(true);
        }
        if let Some(provider) = &provider
            && (self.providers.contains(&provider.provider)
                || self
                    .accounts
                    .iter()
                    .any(|(name, _)| name == &provider.provider))
        {
            return Ok(true);
        }
        Ok(account.is_none()
            && provider.is_none()
            && (!self.accounts.is_empty() || !self.providers.is_empty()))
    }
}

/// Track this provider's proven saved changes as work owned by the command.
/// A retry owning such work needs a revision and publication, even when its
/// profile is unchanged. Intake and completion checks still run in `finish`.
pub(super) async fn confirm_provider_configuration(
    management: Option<&ManagementSnapshot>,
    provider: &str,
) -> Result<bool, HaiderError> {
    let Some(management) = management else {
        return Ok(false);
    };
    let authority = management
        .catalog_evidence
        .lock()
        .map_err(|_| pending_error())?
        .as_ref()
        .and_then(|context| context.lifecycle.clone());
    let Some(authority) = authority else {
        return Ok(false);
    };
    let mut confirmed = false;
    for change in authority
        .store
        .pending_account_lifecycle_change_states()
        .await?
    {
        let state = change
            .provider_state
            .as_deref()
            .map(serde_json::from_str::<ProviderChangeState>)
            .transpose()
            .map_err(|_| pending_error())?;
        if state.is_some_and(|state| state.provider == provider) && authority.confirms(&change)? {
            authority
                .dirty
                .lock()
                .map_err(|_| pending_error())?
                .insert(change.scope);
            confirmed = true;
        }
    }
    Ok(confirmed)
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
    let unfinished = UnfinishedWork::read(store, &authority).await?;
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
        if unfinished.blocks(&change)?
            || published.revision <= change.started_revision
            || !authority.confirms(&change)?
        {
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

// Typed mutation ports. These delegate to the existing guarded stores; they do
// not add a second lifecycle or change the actor completion protocol.
use haider_accounts::AccountsResult;
use haider_protocol::envelope::RawEnvelope;

pub(crate) trait CredentialWrites {
    fn lifecycle_put(
        &self,
        alias: &CredentialAlias,
        secret: &[u8],
    ) -> haider_accounts::AccountsResult<()>;
    fn lifecycle_delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()>;
}
impl<V: Vault + ?Sized> CredentialWrites for V {
    fn lifecycle_put(
        &self,
        alias: &CredentialAlias,
        secret: &[u8],
    ) -> haider_accounts::AccountsResult<()> {
        self.put(alias, secret)
    }
    fn lifecycle_delete(&self, alias: &CredentialAlias) -> haider_accounts::AccountsResult<()> {
        self.delete(alias)
    }
}

pub(crate) trait AccountWrites {
    fn lifecycle_add(&mut self, descriptor: CredentialDescriptor) -> AccountsResult<()>;
    fn lifecycle_set_label(
        &mut self,
        alias: &CredentialAlias,
        label: Option<String>,
    ) -> AccountsResult<CredentialDescriptor>;
    fn lifecycle_backfill_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: AccountIdentity,
    ) -> AccountsResult<bool>;
    fn lifecycle_set_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: Option<AccountIdentity>,
    ) -> AccountsResult<CredentialDescriptor>;
    fn lifecycle_reconcile_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: Option<AccountIdentity>,
        credential_digest: Option<String>,
    ) -> AccountsResult<CredentialDescriptor>;
    fn lifecycle_invalidate_incarnation(&mut self, alias: &CredentialAlias) -> AccountsResult<()>;
    fn lifecycle_mint_incarnation(&mut self, alias: &CredentialAlias) -> AccountsResult<()>;
    fn lifecycle_replace(&mut self, descriptor: CredentialDescriptor) -> AccountsResult<()>;
    fn lifecycle_replace_and_select(
        &mut self,
        descriptor: CredentialDescriptor,
    ) -> AccountsResult<()>;
    fn lifecycle_select(&mut self, alias: &CredentialAlias) -> AccountsResult<()>;
    fn lifecycle_remove(&mut self, alias: &CredentialAlias)
    -> AccountsResult<CredentialDescriptor>;
    fn lifecycle_set_status(
        &mut self,
        alias: &CredentialAlias,
        status: CredentialStatus,
    ) -> AccountsResult<()>;
}
impl<S: StoreLike> AccountWrites for AccountStore<S> {
    fn lifecycle_add(&mut self, descriptor: CredentialDescriptor) -> AccountsResult<()> {
        self.add(descriptor)
    }
    fn lifecycle_set_label(
        &mut self,
        alias: &CredentialAlias,
        label: Option<String>,
    ) -> AccountsResult<CredentialDescriptor> {
        self.set_label(alias, label)
    }
    fn lifecycle_backfill_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: AccountIdentity,
    ) -> AccountsResult<bool> {
        self.backfill_identity(alias, identity)
    }
    fn lifecycle_set_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: Option<AccountIdentity>,
    ) -> AccountsResult<CredentialDescriptor> {
        self.set_identity(alias, identity)
    }
    fn lifecycle_reconcile_identity(
        &mut self,
        alias: &CredentialAlias,
        identity: Option<AccountIdentity>,
        credential_digest: Option<String>,
    ) -> AccountsResult<CredentialDescriptor> {
        self.reconcile_identity(alias, identity, credential_digest)
    }
    fn lifecycle_invalidate_incarnation(&mut self, alias: &CredentialAlias) -> AccountsResult<()> {
        self.invalidate_incarnation(alias)
    }
    fn lifecycle_mint_incarnation(&mut self, alias: &CredentialAlias) -> AccountsResult<()> {
        self.mint_incarnation(alias)
    }
    fn lifecycle_replace(&mut self, descriptor: CredentialDescriptor) -> AccountsResult<()> {
        self.replace(descriptor)
    }
    fn lifecycle_replace_and_select(
        &mut self,
        descriptor: CredentialDescriptor,
    ) -> AccountsResult<()> {
        self.replace_and_select(descriptor)
    }
    fn lifecycle_select(&mut self, alias: &CredentialAlias) -> AccountsResult<()> {
        self.select(alias)
    }
    fn lifecycle_remove(
        &mut self,
        alias: &CredentialAlias,
    ) -> AccountsResult<CredentialDescriptor> {
        self.remove(alias)
    }
    fn lifecycle_set_status(
        &mut self,
        alias: &CredentialAlias,
        status: CredentialStatus,
    ) -> AccountsResult<()> {
        self.set_status(alias, status)
    }
}

pub(crate) trait ProviderWrites {
    fn lifecycle_reconcile_discovered_configure(
        &mut self,
        input: ProviderConfigureInput,
        discovered: &[String],
        retired: bool,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_configure(
        &mut self,
        input: ProviderConfigureInput,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_configure_with_inventory(
        &mut self,
        input: ProviderConfigureInput,
        discovered_models: &[String],
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_remove_custom(&mut self, provider: &str) -> Result<(), HaiderError>;
    fn lifecycle_reconcile_remove(&mut self, provider: &str) -> Result<(), HaiderError>;
    fn lifecycle_reconcile_configure(
        &mut self,
        input: ProviderConfigureInput,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_set_default_model(
        &mut self,
        provider: &str,
        model: &str,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_restore_claimed_default_model(
        &mut self,
        provider: &str,
        model: &str,
        expected: Option<String>,
        current: Option<String>,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_reconcile_set_default_model(
        &mut self,
        provider: &str,
        model: &str,
    ) -> Result<ProviderProfileV1, HaiderError>;
    fn lifecycle_publish_trust(&mut self, provider: &str, trust: ProviderTrustWire);
    fn lifecycle_models_rejected(&self, provider: &str, reason: String);

    fn lifecycle_persist_catalog_evidence(
        &self,
        provider: &str,
        scope: &str,
        reason: String,
        unsupported: bool,
    ) -> Result<(), HaiderError>;
    fn lifecycle_restore_catalog_evidence(
        &self,
        provider: &str,
        scope: &str,
    ) -> Result<bool, HaiderError>;
    fn lifecycle_clear_catalog_evidence(&self, scope: &str) -> Result<(), HaiderError>;
    fn lifecycle_begin_catalog_update(&self, scope: &str);
    fn lifecycle_complete_catalog_update(&self, scope: &str, inventory: ProviderInventory);
    fn lifecycle_replace_owned_discovered_models(
        &self,
        provider: String,
        models: Vec<DiscoveredModel>,
        fetched_at_ms: u64,
        owner: Option<haider_store::ProviderModelCacheKey>,
    );
    fn lifecycle_reconcile_catalog_scope(
        &mut self,
        provider: &str,
        key: Option<String>,
    ) -> Result<(), HaiderError>;
    fn lifecycle_reconcile_startup_catalog_scope(
        &mut self,
        provider: &str,
        key: Option<String>,
    ) -> Result<(), HaiderError>;
    fn lifecycle_clear_discovered_models(&self, provider: &str);
    fn lifecycle_models_unsupported(&self, provider: &str, reason: String);
    fn lifecycle_models_unavailable(&self, provider: &str, reason: String);
}
impl<S: ProviderRegistryStoreLike> ProviderWrites for ProviderRegistry<S> {
    fn lifecycle_reconcile_discovered_configure(
        &mut self,
        input: ProviderConfigureInput,
        discovered: &[String],
        retired: bool,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.reconcile_discovered_configure(input, discovered, retired)
    }
    fn lifecycle_configure(
        &mut self,
        input: ProviderConfigureInput,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.configure(input)
    }
    fn lifecycle_configure_with_inventory(
        &mut self,
        input: ProviderConfigureInput,
        discovered_models: &[String],
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.configure_with_inventory(input, discovered_models)
    }
    fn lifecycle_remove_custom(&mut self, provider: &str) -> Result<(), HaiderError> {
        self.remove_custom(provider)
    }
    fn lifecycle_reconcile_remove(&mut self, provider: &str) -> Result<(), HaiderError> {
        self.reconcile_remove(provider)
    }
    fn lifecycle_reconcile_configure(
        &mut self,
        input: ProviderConfigureInput,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.reconcile_configure(input)
    }
    fn lifecycle_set_default_model(
        &mut self,
        provider: &str,
        model: &str,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.set_default_model(provider, model)
    }
    fn lifecycle_restore_claimed_default_model(
        &mut self,
        provider: &str,
        model: &str,
        expected: Option<String>,
        current: Option<String>,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.restore_claimed_default_model(provider, model, expected, current)
    }
    fn lifecycle_reconcile_set_default_model(
        &mut self,
        provider: &str,
        model: &str,
    ) -> Result<ProviderProfileV1, HaiderError> {
        self.reconcile_set_default_model(provider, model)
    }
    fn lifecycle_publish_trust(&mut self, provider: &str, trust: ProviderTrustWire) {
        self.publish_trust(provider, trust)
    }
    fn lifecycle_models_rejected(&self, provider: &str, reason: String) {
        self.models_rejected(provider, reason)
    }

    fn lifecycle_persist_catalog_evidence(
        &self,
        provider: &str,
        scope: &str,
        reason: String,
        unsupported: bool,
    ) -> Result<(), HaiderError> {
        self.persist_catalog_evidence(provider, scope, reason, unsupported)
    }
    fn lifecycle_restore_catalog_evidence(
        &self,
        provider: &str,
        scope: &str,
    ) -> Result<bool, HaiderError> {
        self.restore_catalog_evidence(provider, scope)
    }
    fn lifecycle_clear_catalog_evidence(&self, scope: &str) -> Result<(), HaiderError> {
        self.clear_catalog_evidence(scope)
    }
    fn lifecycle_begin_catalog_update(&self, scope: &str) {
        self.begin_catalog_update(scope)
    }
    fn lifecycle_complete_catalog_update(&self, scope: &str, inventory: ProviderInventory) {
        self.complete_catalog_update(scope, inventory)
    }
    fn lifecycle_replace_owned_discovered_models(
        &self,
        provider: String,
        models: Vec<DiscoveredModel>,
        fetched_at_ms: u64,
        owner: Option<haider_store::ProviderModelCacheKey>,
    ) {
        self.replace_owned_discovered_models(provider, models, fetched_at_ms, owner)
    }
    fn lifecycle_reconcile_catalog_scope(
        &mut self,
        provider: &str,
        key: Option<String>,
    ) -> Result<(), HaiderError> {
        self.reconcile_catalog_scope(provider, key)
    }
    fn lifecycle_reconcile_startup_catalog_scope(
        &mut self,
        provider: &str,
        key: Option<String>,
    ) -> Result<(), HaiderError> {
        self.reconcile_startup_catalog_scope(provider, key)
    }
    fn lifecycle_clear_discovered_models(&self, provider: &str) {
        self.clear_discovered_models(provider)
    }
    fn lifecycle_models_unsupported(&self, provider: &str, reason: String) {
        self.models_unsupported(provider, reason)
    }
    fn lifecycle_models_unavailable(&self, provider: &str, reason: String) {
        self.models_unavailable(provider, reason)
    }
}

pub(crate) trait CatalogWrites {
    async fn lifecycle_login_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::LoginClaim, HaiderError>;
    async fn lifecycle_finalize_login_receipt(
        &self,
        command_id: String,
        response: haider_store::LoginReceiptResponse,
    ) -> Result<u64, HaiderError>;
    async fn lifecycle_fail_login_receipt(
        &self,
        command_id: String,
        failure: haider_store::LoginReceiptFailure,
    ) -> Result<(), HaiderError>;

    async fn lifecycle_set_account_catalog_update_pending(
        &self,
        scope: String,
        pending: bool,
    ) -> Result<(), HaiderError>;

    async fn lifecycle_prune_provider_model_caches(
        &self,
        keep_account_keys: Vec<String>,
        authenticated_providers: Vec<String>,
    ) -> Result<(), HaiderError>;
    async fn lifecycle_delete_provider_models(&self, provider: String) -> Result<(), HaiderError>;
    async fn lifecycle_put_provider_models(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<(), HaiderError>;
    async fn lifecycle_put_provider_models_and_advance_management_revision(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<u64, HaiderError>;
    async fn lifecycle_advance_management_revision(&self) -> Result<u64, HaiderError>;
    async fn lifecycle_ensure_committed_management_revision(
        &self,
        command_id: String,
        method: String,
    ) -> Result<u64, HaiderError>;
    async fn lifecycle_account_add_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::AccountAddClaim, HaiderError>;
    async fn lifecycle_prepare_account_add_target(
        &self,
        command_id: String,
        alias: String,
    ) -> Result<(), HaiderError>;
    async fn lifecycle_finalize_account_add_receipt(
        &self,
        command_id: String,
        response: haider_store::AccountAddReceiptResponse,
    ) -> Result<u64, HaiderError>;
    async fn lifecycle_management_claim_receipt<T>(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
        recovery_json: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static;
    #[allow(clippy::too_many_arguments)]
    async fn lifecycle_account_remove_claim_receipt<T>(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
        recovery_json: String,
        expected_revision: Option<u64>,
        alias: String,
        provider: String,
        was_active: bool,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static;
    async fn lifecycle_finalize_management_receipt<T>(
        &self,
        command_id: String,
        method: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static;
    async fn lifecycle_finalize_provider_trust_receipt<T>(
        &self,
        command_id: String,
        response: T,
        expected_revision: u64,
        request: (String, String),
        envelopes: Vec<RawEnvelope>,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static;
    async fn lifecycle_finalize_account_remove_receipt<T>(
        &self,
        command_id: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static;
    async fn lifecycle_finalize_provider_remove_receipt<T>(
        &self,
        command_id: String,
        provider: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static;
}
impl CatalogWrites for SqliteStoreHandle {
    async fn lifecycle_login_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::LoginClaim, HaiderError> {
        self.login_claim_receipt(command_id, request_digest, request_json)
            .await
    }
    async fn lifecycle_finalize_login_receipt(
        &self,
        command_id: String,
        response: haider_store::LoginReceiptResponse,
    ) -> Result<u64, HaiderError> {
        self.finalize_login_receipt(command_id, response).await
    }
    async fn lifecycle_fail_login_receipt(
        &self,
        command_id: String,
        failure: haider_store::LoginReceiptFailure,
    ) -> Result<(), HaiderError> {
        self.fail_login_receipt(command_id, failure).await
    }

    async fn lifecycle_set_account_catalog_update_pending(
        &self,
        scope: String,
        pending: bool,
    ) -> Result<(), HaiderError> {
        self.set_account_catalog_update_pending(scope, pending)
            .await
    }

    async fn lifecycle_prune_provider_model_caches(
        &self,
        keep_account_keys: Vec<String>,
        authenticated_providers: Vec<String>,
    ) -> Result<(), HaiderError> {
        self.prune_provider_model_caches(keep_account_keys, authenticated_providers)
            .await
    }
    async fn lifecycle_delete_provider_models(&self, provider: String) -> Result<(), HaiderError> {
        self.delete_provider_models(provider).await
    }
    async fn lifecycle_put_provider_models(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<(), HaiderError> {
        self.put_provider_models(provider, models_json, etag, fetched_at_ms)
            .await
    }
    async fn lifecycle_put_provider_models_and_advance_management_revision(
        &self,
        provider: String,
        models_json: String,
        etag: Option<String>,
        fetched_at_ms: u64,
    ) -> Result<u64, HaiderError> {
        self.put_provider_models_and_advance_management_revision(
            provider,
            models_json,
            etag,
            fetched_at_ms,
        )
        .await
    }
    async fn lifecycle_advance_management_revision(&self) -> Result<u64, HaiderError> {
        self.advance_management_revision().await
    }
    async fn lifecycle_ensure_committed_management_revision(
        &self,
        command_id: String,
        method: String,
    ) -> Result<u64, HaiderError> {
        self.ensure_committed_management_revision(command_id, method)
            .await
    }
    async fn lifecycle_account_add_claim_receipt(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
    ) -> Result<haider_store::AccountAddClaim, HaiderError> {
        self.account_add_claim_receipt(command_id, request_digest, request_json)
            .await
    }
    async fn lifecycle_prepare_account_add_target(
        &self,
        command_id: String,
        alias: String,
    ) -> Result<(), HaiderError> {
        self.prepare_account_add_target(command_id, alias).await
    }
    async fn lifecycle_finalize_account_add_receipt(
        &self,
        command_id: String,
        response: haider_store::AccountAddReceiptResponse,
    ) -> Result<u64, HaiderError> {
        self.finalize_account_add_receipt(command_id, response)
            .await
    }
    async fn lifecycle_management_claim_receipt<T>(
        &self,
        command_id: String,
        method: String,
        request_digest: String,
        request_json: String,
        recovery_json: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        self.management_claim_receipt(
            command_id,
            method,
            request_digest,
            request_json,
            recovery_json,
            expected_revision,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn lifecycle_account_remove_claim_receipt<T>(
        &self,
        command_id: String,
        request_digest: String,
        request_json: String,
        recovery_json: String,
        expected_revision: Option<u64>,
        alias: String,
        provider: String,
        was_active: bool,
    ) -> Result<haider_store::ManagementClaim<T>, HaiderError>
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        self.account_remove_claim_receipt(
            command_id,
            request_digest,
            request_json,
            recovery_json,
            expected_revision,
            alias,
            provider,
            was_active,
        )
        .await
    }
    async fn lifecycle_finalize_management_receipt<T>(
        &self,
        command_id: String,
        method: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        self.finalize_management_receipt(command_id, method, response)
            .await
    }
    async fn lifecycle_finalize_provider_trust_receipt<T>(
        &self,
        command_id: String,
        response: T,
        expected_revision: u64,
        request: (String, String),
        envelopes: Vec<RawEnvelope>,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        self.finalize_provider_trust_receipt(
            command_id,
            response,
            expected_revision,
            request,
            envelopes,
        )
        .await
    }
    async fn lifecycle_finalize_account_remove_receipt<T>(
        &self,
        command_id: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        self.finalize_account_remove_receipt(command_id, response)
            .await
    }
    async fn lifecycle_finalize_provider_remove_receipt<T>(
        &self,
        command_id: String,
        provider: String,
        response: T,
    ) -> Result<u64, HaiderError>
    where
        T: serde::Serialize + Send + 'static,
    {
        self.finalize_provider_remove_receipt(command_id, provider, response)
            .await
    }
}

pub(crate) trait SourceWrites {
    fn lifecycle_enroll(
        &mut self,
        kind: CredentialSourceKind,
        root: impl AsRef<std::path::Path>,
        label: Option<&str>,
    ) -> AccountsResult<CredentialSourceRecord>;
    fn lifecycle_ensure_default(
        &mut self,
        kind: CredentialSourceKind,
        root: impl AsRef<std::path::Path>,
        label: &str,
    ) -> AccountsResult<CredentialSourceRecord>;
    fn lifecycle_update(&mut self, updated: CredentialSourceRecord) -> AccountsResult<()>;
}
impl SourceWrites for haider_accounts::CredentialSourceRegistry {
    fn lifecycle_enroll(
        &mut self,
        kind: CredentialSourceKind,
        root: impl AsRef<std::path::Path>,
        label: Option<&str>,
    ) -> AccountsResult<CredentialSourceRecord> {
        self.enroll(kind, root, label)
    }
    fn lifecycle_ensure_default(
        &mut self,
        kind: CredentialSourceKind,
        root: impl AsRef<std::path::Path>,
        label: &str,
    ) -> AccountsResult<CredentialSourceRecord> {
        self.ensure_default(kind, root, label)
    }
    fn lifecycle_update(&mut self, updated: CredentialSourceRecord) -> AccountsResult<()> {
        self.update(updated)
    }
}

pub(crate) trait ModelWrites {
    fn lifecycle_replace(&self, provider: String, inventory: ProviderInventory);
}
impl<V: crate::provider_registry::ProviderModelSourceLike + ?Sized> ModelWrites for V {
    fn lifecycle_replace(&self, provider: String, inventory: ProviderInventory) {
        self.replace(provider, inventory)
    }
}

impl StoreLike for DescriptorStore {
    fn load(&self) -> Result<Vec<CredentialDescriptor>, HaiderError> {
        match self {
            Self::Json(store) => store.load(),
            Self::Injected(store) => store.load(),
        }
    }

    fn save(&self, descriptors: &[CredentialDescriptor]) -> Result<(), HaiderError> {
        match self {
            Self::Json(store) => store.save(descriptors),
            Self::Injected(store) => store.save(descriptors),
        }
    }

    fn before_replace(&self, previous: &CredentialDescriptor) -> Result<(), HaiderError> {
        match self {
            Self::Json(store) => store.before_replace(previous),
            Self::Injected(store) => store.before_replace(previous),
        }
    }

    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        match self {
            Self::Json(store) => store.reserve_incarnation(floor),
            Self::Injected(store) => store.reserve_incarnation(floor),
        }
    }
}

pub(super) fn import_env(
    vault: &dyn Vault,
    provider: &str,
    env_var: &str,
) -> AccountsResult<CredentialAlias> {
    haider_accounts::import_env(vault, provider, env_var)
}

// Bootstrap persistence runs before publication/admissions, then wrap installs
// the same durable lifecycle authority used by every subsequent mutation.
pub(super) fn load_accounts<S: StoreLike>(store: S) -> AccountsResult<AccountStore<S>> {
    AccountStore::new(store)
}
pub(super) fn load_providers<S: ProviderRegistryStoreLike>(
    store: S,
    initial: Vec<ProviderProfileV1>,
    model_source: Arc<dyn crate::provider_registry::ProviderModelSourceLike>,
) -> Result<ProviderRegistry<S>, HaiderError> {
    ProviderRegistry::new(store, initial, model_source)
}
