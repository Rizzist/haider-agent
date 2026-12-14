//! Dispatch reads exact-account facts, independently of management publication.
use super::*;
use crate::provider_registry::{AccountCatalogFacts, ProviderInventory};

pub(crate) fn unavailable() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog is unavailable; refresh models for the selected account",
        true,
    )
}

fn updating() -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        "quota wait account catalog update is pending. Finish the update or refresh models for this account",
        true,
    )
}

pub(super) async fn begin_update(
    store: &SqliteStoreHandle,
    providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    scope: &str,
) -> Result<(), HaiderError> {
    providers.lifecycle_begin_catalog_update(scope);
    store
        .lifecycle_set_account_catalog_update_pending(scope.to_owned(), true)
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
        .lifecycle_set_account_catalog_update_pending(scope.to_owned(), false)
        .await?;
    providers.lifecycle_complete_catalog_update(scope, inventory);
    Ok(())
}

pub(crate) enum AccountCatalogRead {
    Inventory(ProviderInventory, u64),
    Maintained(u64),
    #[cfg(test)]
    Declared(Box<ProviderSummaryWire>, u64),
}

pub(crate) fn refusal(reason: &str) -> HaiderError {
    HaiderError::new(
        ErrorCode::ProviderError,
        format!("quota wait account catalog {reason}"),
        false,
    )
}

pub(crate) fn model_unlisted() -> HaiderError {
    refusal("no longer lists the selected model. Choose a listed model for this account")
}

pub(crate) fn account_missing() -> HaiderError {
    refusal("has no matching account. Select an available account and model")
}

pub(crate) fn account_changed() -> HaiderError {
    refusal(
        "changed because the account, credential or endpoint no longer matches. Select the current account and model again",
    )
}

impl ManagementSnapshot {
    pub(crate) async fn project_quota_catalog(
        &self,
        view: &mut crate::accounts::ManagementView,
        metadata: &haider_protocol::session::SessionMetadataV1,
        store: &SqliteStoreHandle,
    ) -> Result<(), HaiderError> {
        let provider = &metadata.provider;
        let alias = metadata.account_alias.as_deref();
        view.scope_catalog_for_account(provider, alias);
        let Some(facts) = self.account_catalog(view, provider, alias, store).await? else {
            return Ok(());
        };
        let (inventory, generation) = match facts {
            AccountCatalogRead::Maintained(generation) => {
                view.catalog_generation = Some(generation);
                return Ok(());
            }
            AccountCatalogRead::Inventory(inventory, generation) => (inventory, generation),
            #[cfg(test)]
            AccountCatalogRead::Declared(summary, generation) => {
                view.catalog_generation = Some(generation);
                *view
                    .providers
                    .iter_mut()
                    .find(|row| row.provider == *provider)
                    .ok_or_else(unavailable)? = *summary;
                return Ok(());
            }
        };
        view.catalog_generation = Some(generation);
        let models = match &inventory {
            ProviderInventory::Fetched { models, .. } | ProviderInventory::Stale { models, .. } => {
                models
            }
            ProviderInventory::Rejected { .. } => {
                return Err(refusal(
                    "request was rejected. Check account access and refresh models",
                ));
            }
            ProviderInventory::Unsupported { .. } => {
                return Err(refusal(
                    "is unsupported at this endpoint. Choose an account that can list models",
                ));
            }
            _ => return Err(unavailable()),
        };
        let profile = view
            .catalog_profiles
            .get(provider)
            .ok_or_else(unavailable)?;
        let descriptor = view.descriptors.iter().find(|row| {
            row.provider == *provider
                && alias.map_or(row.active, |alias| row.alias.as_str() == alias)
        });
        let ready = descriptor.is_some_and(|row| {
            matches!(
                row.status,
                haider_protocol::credential::CredentialStatus::Ok
                    | haider_protocol::credential::CredentialStatus::Limited { .. }
            )
        });
        let mut summary =
            crate::provider_registry::project_inventory_summary(profile, inventory.clone(), ready);
        let selected = summary.canonical_model_selector(metadata.model_coordinate());
        // The summary may also contain maintained or configured models. Only
        // the serving account's raw listing proves remote membership. Missing
        // fields use ordinary model selection defaults, just as on the first turn.
        let model = models
            .iter()
            .find(|row| row.slug == selected && row.visible)
            .ok_or_else(model_unlisted)?;
        if model.max_output_tokens == Some(0)
            || model.context_window.is_some_and(|window| window <= 1)
        {
            return Err(refusal(
                "reports no usable output or context space. Choose a model with a larger budget",
            ));
        }
        summary.catalog_scope = crate::accounts::catalog_scope_for_descriptor(profile, descriptor);
        *view
            .providers
            .iter_mut()
            .find(|row| row.provider == *provider)
            .ok_or_else(unavailable)? = summary;
        Ok(())
    }

    /// A construction-only view of the same exact-account facts used by the
    /// request guard. It never changes the published default or stores a budget.
    pub(super) async fn for_quota_resolution(
        &self,
        metadata: &haider_protocol::session::SessionMetadataV1,
    ) -> Result<Self, HaiderError> {
        let store = self
            .catalog_evidence
            .lock()
            .map_err(|_| unavailable())?
            .as_ref()
            .and_then(|context| {
                context
                    .lifecycle
                    .as_ref()
                    .map(lifecycle::Authority::catalog_store)
            });
        let Some(store) = store else {
            return Ok(self.clone());
        };
        loop {
            let mut view = self.read().ok_or_else(unavailable)?;
            let projected = self
                .project_quota_catalog(&mut view, metadata, &store)
                .await;
            if !self.is_current(&view) {
                continue;
            }
            projected?;
            let mut local = self.clone();
            local.inner = Arc::new(StdMutex::new(view));
            return Ok(local);
        }
    }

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
            lifecycle: None,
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

    /// Transport-only fixtures explicitly declare their synthetic limits for
    /// the account selected by the real factory. Production readers never use
    /// this path: they require the persistence authority and durable cache.
    #[cfg(test)]
    #[allow(clippy::expect_used)]
    pub(crate) fn scope_declared_catalog(&self, resolved: &crate::worker::ResolvedTurnProvider) {
        let context = self
            .catalog_evidence
            .lock()
            .expect("declared context")
            .clone()
            .expect("declared catalog");
        assert!(
            context.lifecycle.is_none(),
            "cannot replace lifecycle authority"
        );
        let mut evidence = context.cache.lock().expect("declared evidence");
        let summary = evidence
            .declared
            .get_mut(&resolved.provider_name)
            .expect("declared provider");
        let scope =
            resolved
                .model_catalog_key
                .as_ref()
                .map(|key| haider_rpc::ProviderCatalogScopeWire {
                    key: key.clone(),
                    source_key: Some("declared-transport-fixture".into()),
                    account_alias: None,
                    account_incarnation: None,
                    // This fixture has no descriptor store; its opaque coordinate is
                    // the real resolver's target key, rather than a claimed fact owner.
                    target_incarnation: None,
                });
        if summary.catalog_scope == scope {
            return;
        }
        summary.catalog_scope = scope;
        let summary = summary.clone();
        evidence.generation = evidence.generation.wrapping_add(1);
        let mut view = self.inner.lock().expect("declared view");
        *view
            .providers
            .iter_mut()
            .find(|row| row.provider == resolved.provider_name)
            .expect("declared provider view") = summary;
        view.publication = view.publication.wrapping_add(1);
    }

    pub(super) fn catalog_generation(&self) -> Option<u64> {
        let context = self.catalog_evidence.lock().ok()?.clone()?;
        let generation = context.cache.lock().ok()?.generation;
        Some(generation)
    }

    /// The sole catalog-facts read for quota admission and dispatch. Management
    /// is a publication witness. Current membership, identity and endpoint come
    /// from the persistence authority, never an older management view. Cold/restarted readers hydrate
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
        let published = catalog_producer_for_profile(&context.profile, profile, descriptor);
        loop {
            let observed = self.catalog_generation().ok_or_else(unavailable)?;
            let (current, lifecycle_scope) = match &context.lifecycle {
                Some(authority) => {
                    let (producer, scope) =
                        authority.producer(provider, alias, profile, descriptor)?;
                    (producer, Some(scope))
                }
                None => (published.clone(), None),
            };
            if current != published {
                return Err(account_changed());
            }
            let pending_scopes = store.pending_account_catalog_updates().await?;
            let lifecycle_changes = store.pending_account_lifecycle_change_states().await?;
            if self.catalog_generation() != Some(observed) {
                continue;
            }
            if let Some(authority) = context.lifecycle.as_ref() {
                authority.confirm_credential_intakes(descriptor, &lifecycle_changes)?;
            }
            #[cfg(test)]
            pause_catalog_read(self).await;
            let catalog_scope = current.as_ref().map(catalog_evidence_scope);
            if lifecycle_scope
                .as_ref()
                .is_some_and(|scope| pending_scopes.contains(scope))
                && lifecycle_scope != catalog_scope
            {
                return Err(lifecycle::pending_error());
            }
            let Some(producer) = current else {
                let generation = self.catalog_generation().ok_or_else(unavailable)?;
                if generation != observed {
                    continue;
                }
                return if (profile.provenance
                    == crate::provider_registry::ProviderProvenance::BuiltIn
                    && crate::provider_registry::catalog_source_for_profile(profile).is_none())
                    || context.lifecycle.as_ref().is_some_and(|authority| {
                        authority.injected_route_without_account(provider, alias, descriptor)
                    }) {
                    Ok(Some(AccountCatalogRead::Maintained(generation)))
                } else {
                    Err(unavailable())
                };
            };
            let scope = catalog_evidence_scope(&producer);
            if pending_scopes.contains(&scope) {
                let mut evidence = context.cache.lock().map_err(|_| unavailable())?;
                if evidence.generation != observed {
                    continue;
                }
                evidence
                    .facts
                    .insert(scope.clone(), AccountCatalogFacts::Updating);
                // A private account change can share the listing's scope.
                // Refreshing models cannot finish the account change.
                return Err(
                    if lifecycle_changes.iter().any(|change| change.scope == scope) {
                        lifecycle::pending_error()
                    } else {
                        updating()
                    },
                );
            }
            let generation = {
                let evidence = context
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // A serving-account lifecycle scope can change independently
                // of shared catalog facts. Retry if it changed after the durable
                // pending read, before returning any cached facts.
                if evidence.generation != observed {
                    continue;
                }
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

#[cfg(test)]
static READ_PROBES: StdMutex<Vec<(ManagementSnapshot, Arc<PublicationProbe>)>> =
    StdMutex::new(Vec::new());

#[cfg(test)]
pub(super) fn install_read_probe(management: &ManagementSnapshot) -> Arc<PublicationProbe> {
    let probe = Arc::new(PublicationProbe {
        reached: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail: false,
    });
    READ_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((management.clone(), probe.clone()));
    probe
}

#[cfg(test)]
async fn pause_catalog_read(management: &ManagementSnapshot) {
    let probe = {
        let mut probes = READ_PROBES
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
    }
}
