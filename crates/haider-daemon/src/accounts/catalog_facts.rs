//! Dispatch reads exact-account facts, independently of management publication.
use super::*;
use crate::provider_registry::{AccountCatalogFacts, ProviderInventory};

fn unavailable() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog is unavailable; refresh models for the selected account",
        true,
    )
}

fn updating() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog is being refreshed; refresh or reselect the account",
        true,
    )
}

pub(super) async fn begin_update(
    store: &SqliteStoreHandle,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    scope: &str,
) -> Result<(), HaiderError> {
    providers.begin_catalog_update(scope);
    store
        .set_account_catalog_update_pending(scope.to_owned(), true)
        .await
}

pub(super) async fn complete_update(
    store: &SqliteStoreHandle,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    scope: &str,
    management: Option<&ManagementSnapshot>,
    inventory: ProviderInventory,
) -> Result<(), HaiderError> {
    // A poisoned management view cannot publish. Keep the durable record even
    // though the publication API cannot report that failure to its caller.
    if management.is_some_and(|snapshot| snapshot.inspect(|_| ()).is_none()) {
        return Err(updating());
    }
    store
        .set_account_catalog_update_pending(scope.to_owned(), false)
        .await?;
    providers.complete_catalog_update(scope, inventory);
    Ok(())
}

pub(crate) enum AccountCatalogRead {
    Inventory(ProviderInventory, u64),
    #[cfg(test)]
    Declared(Box<ProviderSummaryWire>, u64),
}

impl ManagementSnapshot {
    #[cfg(test)]
    pub(crate) fn with_declared_catalogs(
        revision: u64,
        descriptors: Vec<CredentialDescriptor>,
        providers: Vec<ProviderSummaryWire>,
    ) -> Self {
        let declared = providers
            .iter()
            .map(|row| (row.provider.clone(), row.clone()))
            .collect();
        let snapshot = Self::new(revision, descriptors, providers);
        *snapshot
            .catalog_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CatalogEvidenceContext {
            profile: "declared-test-catalog".into(),
            cache: Arc::new(StdMutex::new(
                crate::provider_registry::CatalogEvidenceState {
                    declared,
                    ..Default::default()
                },
            )),
        });
        snapshot
    }

    pub(super) fn catalog_generation(&self) -> Option<u64> {
        let context = self.catalog_evidence.lock().ok()?.clone()?;
        let generation = context.cache.lock().ok()?.generation;
        Some(generation)
    }

    /// The sole catalog-facts read for quota admission and dispatch. Management
    /// contributes identity and endpoint configuration, never model membership,
    /// visibility, limits or rejection evidence. Cold/restarted readers hydrate
    /// this exact producer from durable rows only while its evidence is unchanged.
    pub(crate) async fn account_catalog(
        &self,
        view: &ManagementView,
        provider: &str,
        alias: Option<&str>,
        store: &SqliteStoreHandle,
    ) -> Result<Option<AccountCatalogRead>, HaiderError> {
        let context = self
            .catalog_evidence
            .lock()
            .ok()
            .and_then(|value| value.clone())
            .ok_or_else(unavailable)?;
        #[cfg(test)]
        {
            let evidence = context
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(declared) = evidence.declared.get(provider) {
                return Ok(Some(AccountCatalogRead::Declared(
                    Box::new(declared.clone()),
                    evidence.generation,
                )));
            }
        }
        let profile = view
            .catalog_profiles
            .get(provider)
            .ok_or_else(unavailable)?;
        let descriptor = view.descriptors.iter().find(|row| {
            row.provider == provider
                && alias.map_or(row.active, |alias| row.alias.as_str() == alias)
        });
        let Some(producer) = catalog_producer_for_profile(&context.profile, profile, descriptor)
        else {
            // Offline built-in catalogs have maintained facts rather than a
            // discovered account catalog. Custom catalogs must declare limits.
            return if profile.provenance == crate::provider_registry::ProviderProvenance::BuiltIn
                && crate::provider_registry::catalog_source_for_profile(profile).is_none()
            {
                Ok(None)
            } else {
                Err(unavailable())
            };
        };
        let scope = catalog_evidence_scope(&producer);
        loop {
            let generation = {
                let evidence = context
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(negative) = evidence
                    .negative
                    .get(&scope)
                    .filter(|row| row.is_for_provider(provider))
                {
                    return Ok(Some(AccountCatalogRead::Inventory(
                        negative.inventory(),
                        evidence.generation,
                    )));
                }
                match evidence.facts.get(&scope) {
                    Some(AccountCatalogFacts::Updating) => return Err(updating()),
                    Some(AccountCatalogFacts::Ready(inventory)) => {
                        if matches!(inventory,
                            ProviderInventory::Fetched { owner, .. } | ProviderInventory::Stale { owner, .. }
                            if owner.as_ref() != Some(&producer.cache_key))
                        {
                            return Err(unavailable());
                        }
                        return Ok(Some(AccountCatalogRead::Inventory(
                            inventory.clone(),
                            evidence.generation,
                        )));
                    }
                    None => evidence.generation,
                }
            };
            let pending = store
                .pending_account_catalog_updates()
                .await?
                .contains(&scope);
            let cached = store
                .provider_models(producer.cache_key.clone().into())
                .await?;
            let mut evidence = context
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if evidence.generation != generation {
                continue;
            }
            if pending {
                evidence
                    .facts
                    .insert(scope.clone(), AccountCatalogFacts::Updating);
                return Err(updating());
            }
            let cached = cached.ok_or_else(unavailable)?;
            let inventory = ProviderInventory::Fetched {
                owner: Some(producer.cache_key.clone()),
                models: serde_json::from_str(&cached.models_json).map_err(|error| {
                    HaiderError::new(
                        ErrorCode::StoreCorrupt,
                        format!("quota wait account catalog is invalid: {error}"),
                        false,
                    )
                })?,
                fetched_at_ms: cached.fetched_at_ms,
            };
            evidence
                .facts
                .insert(scope.clone(), AccountCatalogFacts::Ready(inventory.clone()));
            return Ok(Some(AccountCatalogRead::Inventory(inventory, generation)));
        }
    }
}

// Scheduling and fault injection are scoped to a specific facade/account so
// concurrently running tests cannot consume another test's pause or failure.
#[cfg(test)]
pub(super) struct PublicationProbe {
    pub(super) reached: Arc<tokio::sync::Notify>,
    pub(super) release: Arc<tokio::sync::Notify>,
    pub(super) fail: bool,
}

#[cfg(test)]
static PUBLICATION_PROBES: StdMutex<Vec<(ManagementSnapshot, Arc<PublicationProbe>)>> =
    StdMutex::new(Vec::new());
#[cfg(test)]
static DELETION_FAILURES: StdMutex<Vec<ProviderModelCacheKey>> = StdMutex::new(Vec::new());

#[cfg(test)]
pub(super) fn install_publication_probe(
    management: &ManagementSnapshot,
    fail: bool,
) -> Arc<PublicationProbe> {
    let probe = Arc::new(PublicationProbe {
        reached: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail,
    });
    PUBLICATION_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((management.clone(), probe.clone()));
    probe
}

#[cfg(test)]
pub(super) async fn pause_catalog_publication(management: &ManagementSnapshot) -> bool {
    let probe = {
        let mut probes = PUBLICATION_PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        probes
            .iter()
            .position(|(candidate, _)| Arc::ptr_eq(&candidate.inner, &management.inner))
            .map(|index| probes.remove(index).1)
    };
    if let Some(probe) = probe {
        probe.reached.notify_one();
        probe.release.notified().await;
        return !probe.fail;
    }
    true
}

#[cfg(test)]
pub(super) fn install_deletion_failure(key: ProviderModelCacheKey) {
    DELETION_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(key);
}

#[cfg(test)]
pub(super) fn fail_catalog_deletion(key: &ProviderModelCacheKey) -> bool {
    let mut failures = DELETION_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    failures
        .iter()
        .position(|candidate| candidate == key)
        .map(|index| failures.remove(index))
        .is_some()
}

#[cfg(test)]
static UPDATE_PROBES: StdMutex<Vec<(ManagementSnapshot, Arc<PublicationProbe>)>> =
    StdMutex::new(Vec::new());

#[cfg(test)]
pub(super) fn install_update_probe(
    management: &ManagementSnapshot,
    fail: bool,
) -> Arc<PublicationProbe> {
    let probe = Arc::new(PublicationProbe {
        reached: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail,
    });
    UPDATE_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((management.clone(), probe.clone()));
    probe
}

#[cfg(test)]
pub(super) async fn pause_catalog_update(management: &ManagementSnapshot) -> bool {
    let probe = {
        let mut probes = UPDATE_PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        probes
            .iter()
            .position(|(candidate, _)| Arc::ptr_eq(&candidate.inner, &management.inner))
            .map(|index| probes.remove(index).1)
    };
    if let Some(probe) = probe {
        probe.reached.notify_one();
        probe.release.notified().await;
        return !probe.fail;
    }
    true
}
