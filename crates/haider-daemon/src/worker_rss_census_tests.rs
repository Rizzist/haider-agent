#![allow(clippy::expect_used)]

use super::*;

fn key(provider: &str, definitions: &Arc<[ToolDefinition]>) -> TurnToolPackCacheKey {
    TurnToolPackCacheKey {
        provider: ProviderToolPackRevision {
            provider_name: provider.into(),
            local_web_tool_names: Vec::new(),
            fallback_local_web_tool_names: Vec::new(),
        },
        grant: ToolPackGrantRevision::Root,
        lockdown_tools: None,
        registry: ToolRegistryRevision(Arc::clone(definitions)),
        mode: ToolPackModeRevision {
            mobile_use_active: false,
        },
        orchestration_child_tools: None,
    }
}

fn packs() -> Arc<SharedToolPacks> {
    let definition = registered_provider_definitions()
        .first()
        .expect("registered definition")
        .clone();
    let definitions: Arc<[ToolDefinition]> = vec![definition].into();
    Arc::new(SharedToolPacks {
        base: Arc::clone(&definitions),
        local_web_tool_names: Vec::new().into(),
        current: Arc::clone(&definitions),
        current_digest: "fixture".into(),
        fallback: Some((Arc::clone(&definitions), "fallback".into())),
        variants: Arc::new(HashMap::from([(
            vec!["fixture".into()],
            (definitions, "variant".into()),
        )])),
    })
}

#[test]
fn empty_catalog_cache_reports_zero_payloads() {
    let stats = tool_pack_rss_census_stats_for(&TurnToolPackCache::new());
    assert_eq!(stats["entries"], 0);
    assert_eq!(stats["catalog_entry_struct_bytes_shallow_non_additive"], 0);
    assert_eq!(stats["shared_pack_payload_bytes_shallow_non_additive"], 0);
    assert_eq!(
        stats["definition_slice_bytes_shallow_shared_non_additive"],
        0
    );
    assert_eq!(stats["nested_catalog_allocations_included"], false);
}

#[test]
fn separate_catalogs_count_shared_packs_and_definition_slices_once() {
    let packs = packs();
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &packs.base), Arc::clone(&packs));
    let first = tool_pack_rss_census_stats_for(&cache);
    cache.insert(key("second", &packs.base), Arc::clone(&packs));
    let second = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(second["entries"], 2);
    assert_eq!(
        second["shared_pack_payload_bytes_shallow_non_additive"],
        first["shared_pack_payload_bytes_shallow_non_additive"]
    );
    assert_eq!(
        second["definition_slice_bytes_shallow_shared_non_additive"],
        std::mem::size_of::<ToolDefinition>() + 2 * std::mem::size_of::<usize>()
    );
    assert_eq!(
        second["catalog_entry_struct_bytes_shallow_non_additive"],
        2 * (std::mem::size_of::<CachedTurnToolCatalog>() + 2 * std::mem::size_of::<usize>())
    );
}

#[test]
fn distinct_pack_allocations_with_equal_values_remain_distinct() {
    let packs = packs();
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &packs.base), Arc::clone(&packs));
    let first = tool_pack_rss_census_stats_for(&cache);
    cache.insert(key("second", &packs.base), Arc::new((*packs).clone()));
    let second = tool_pack_rss_census_stats_for(&cache);
    assert!(
        second["shared_pack_payload_bytes_shallow_non_additive"]
            .as_u64()
            .expect("pack bytes")
            > first["shared_pack_payload_bytes_shallow_non_additive"]
                .as_u64()
                .expect("pack bytes")
    );
    assert_eq!(
        second["definition_slice_bytes_shallow_shared_non_additive"],
        first["definition_slice_bytes_shallow_shared_non_additive"]
    );
}

#[test]
fn aliased_catalog_entry_is_counted_once_without_mutating_the_cache() {
    let packs = packs();
    let mut cache = TurnToolPackCache::new();
    let entry = cache.insert(key("first", &packs.base), Arc::clone(&packs));
    let first = tool_pack_rss_census_stats_for(&cache);
    cache.packs.insert(key("alias", &packs.base), entry);
    let aliased = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(aliased["entries"], 2);
    for field in [
        "catalog_entry_struct_bytes_shallow_non_additive",
        "shared_pack_payload_bytes_shallow_non_additive",
        "definition_slice_bytes_shallow_shared_non_additive",
    ] {
        assert_eq!(aliased[field], first[field]);
    }
    assert_eq!(cache.packs.len(), 2);
    assert_eq!(tool_pack_rss_census_stats_for(&cache), aliased);
}
