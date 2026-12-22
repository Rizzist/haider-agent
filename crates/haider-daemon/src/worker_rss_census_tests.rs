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
    assert_eq!(stats["insertion_order_slot_bytes_estimate"], 0);
    assert_eq!(stats["key_and_pointer_slot_bytes_estimate"], 0);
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
    assert_eq!(
        payload_bytes(&second) - payload_bytes(&first),
        astra_owned_pack_bytes(&packs),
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

fn astra_owned_pack_bytes(packs: &SharedToolPacks) -> usize {
    std::mem::size_of::<SharedToolPacks>()
        + 2 * std::mem::size_of::<usize>()
        + packs.current_digest.capacity()
        + packs
            .fallback
            .as_ref()
            .map_or(0, |(_, digest)| digest.capacity())
}

// Derive the fixture's payload independently of the observer and require its
// one-entry shape, so omission cannot satisfy a distinct-allocation control.
fn fixture_variant_bytes(packs: &SharedToolPacks) -> usize {
    assert_eq!(packs.variants.len(), 1);
    let (names, (_, digest)) = packs.variants.iter().next().expect("fixture variant");
    assert_eq!(names.len(), 1);
    packs.variants.capacity()
        * std::mem::size_of::<(Vec<String>, (Arc<[ToolDefinition]>, String))>()
        + names.capacity() * std::mem::size_of::<String>()
        + names.first().expect("fixture name").capacity()
        + digest.capacity()
}

fn fixture_web_name_bytes(packs: &SharedToolPacks) -> usize {
    assert_eq!(packs.local_web_tool_names.len(), 1);
    std::mem::size_of::<String>()
        + packs
            .local_web_tool_names
            .first()
            .expect("fixture name")
            .capacity()
}

#[test]
fn astra_distinct_packs_must_count_shared_variant_map_once() {
    let first_pack = packs();
    let second_pack = Arc::new((*first_pack).clone());
    assert!(!Arc::ptr_eq(&first_pack, &second_pack));
    assert!(Arc::ptr_eq(&first_pack.variants, &second_pack.variants));
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let first = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(
        payload_bytes(&first),
        astra_owned_pack_bytes(&first_pack) + fixture_variant_bytes(&first_pack)
    );
    cache.insert(key("second", &second_pack.base), Arc::clone(&second_pack));
    let second = tool_pack_rss_census_stats_for(&cache);
    let increase = second["shared_pack_payload_bytes_shallow_non_additive"]
        .as_u64()
        .expect("fixture value")
        - first["shared_pack_payload_bytes_shallow_non_additive"]
            .as_u64()
            .expect("fixture value");
    let unique = astra_owned_pack_bytes(&second_pack) as u64;
    eprintln!(
        "shared variant map: first={} second={} increase={increase} unique_new_pack_bytes={unique}",
        first["shared_pack_payload_bytes_shallow_non_additive"],
        second["shared_pack_payload_bytes_shallow_non_additive"]
    );
    assert_eq!(
        increase, unique,
        "a shared variant map, its name buffers and digest buffers allocate no second payload"
    );
}

#[test]
fn astra_distinct_packs_must_count_shared_web_names_once() {
    let mut first_pack = (*packs()).clone();
    first_pack.variants = Arc::new(HashMap::new());
    first_pack.local_web_tool_names = vec!["synthetic-local-web-tool".to_owned()].into();
    let first_pack = Arc::new(first_pack);
    let second_pack = Arc::new((*first_pack).clone());
    assert!(!Arc::ptr_eq(&first_pack, &second_pack));
    assert!(Arc::ptr_eq(
        &first_pack.local_web_tool_names,
        &second_pack.local_web_tool_names
    ));
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let first = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(
        payload_bytes(&first),
        astra_owned_pack_bytes(&first_pack) + fixture_web_name_bytes(&first_pack)
    );
    cache.insert(key("second", &second_pack.base), Arc::clone(&second_pack));
    let second = tool_pack_rss_census_stats_for(&cache);
    let increase = second["shared_pack_payload_bytes_shallow_non_additive"]
        .as_u64()
        .expect("fixture value")
        - first["shared_pack_payload_bytes_shallow_non_additive"]
            .as_u64()
            .expect("fixture value");
    let unique = astra_owned_pack_bytes(&second_pack) as u64;
    eprintln!(
        "shared web-name slice: first={} second={} increase={increase} unique_new_pack_bytes={unique}",
        first["shared_pack_payload_bytes_shallow_non_additive"],
        second["shared_pack_payload_bytes_shallow_non_additive"]
    );
    assert_eq!(
        increase, unique,
        "a shared web-name slice and its string buffers allocate no second payload"
    );
}

#[test]
fn astra_equal_variants_with_distinct_allocations_still_count_twice() {
    let first_pack = packs();
    let mut second_pack = (*first_pack).clone();
    second_pack.variants = Arc::new((*first_pack.variants).clone());
    assert!(!Arc::ptr_eq(&first_pack.variants, &second_pack.variants));
    let second_pack = Arc::new(second_pack);
    let mut first_only = TurnToolPackCache::new();
    first_only.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let mut second_only = TurnToolPackCache::new();
    second_only.insert(key("second", &second_pack.base), Arc::clone(&second_pack));
    let first = tool_pack_rss_census_stats_for(&first_only);
    let second = tool_pack_rss_census_stats_for(&second_only);
    let expected_increment =
        astra_owned_pack_bytes(&second_pack) + fixture_variant_bytes(&second_pack);
    assert_eq!(
        payload_bytes(&first),
        astra_owned_pack_bytes(&first_pack) + fixture_variant_bytes(&first_pack)
    );
    assert_eq!(payload_bytes(&second), expected_increment);
    first_only.insert(key("second", &second_pack.base), second_pack);
    let together = tool_pack_rss_census_stats_for(&first_only);
    assert_eq!(
        payload_bytes(&together) - payload_bytes(&first),
        expected_increment,
        "equal contents in distinct variant allocations are both resident"
    );
    let field = "shared_pack_payload_bytes_shallow_non_additive";
    assert_eq!(
        together[field].as_u64().expect("fixture value"),
        first[field].as_u64().expect("fixture value")
            + second[field].as_u64().expect("fixture value"),
        "equal contents in distinct variant allocations are both resident"
    );
}

#[test]
fn astra_equal_web_names_with_distinct_allocations_still_count_twice() {
    let mut first_pack = (*packs()).clone();
    first_pack.variants = Arc::new(HashMap::new());
    first_pack.local_web_tool_names = vec!["synthetic-local-web-tool".to_owned()].into();
    let first_pack = Arc::new(first_pack);
    let mut second_pack = (*first_pack).clone();
    second_pack.local_web_tool_names = first_pack.local_web_tool_names.to_vec().into();
    assert!(!Arc::ptr_eq(
        &first_pack.local_web_tool_names,
        &second_pack.local_web_tool_names
    ));
    let second_pack = Arc::new(second_pack);
    let mut first_only = TurnToolPackCache::new();
    first_only.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let mut second_only = TurnToolPackCache::new();
    second_only.insert(key("second", &second_pack.base), Arc::clone(&second_pack));
    let first = tool_pack_rss_census_stats_for(&first_only);
    let second = tool_pack_rss_census_stats_for(&second_only);
    let expected_increment =
        astra_owned_pack_bytes(&second_pack) + fixture_web_name_bytes(&second_pack);
    assert_eq!(
        payload_bytes(&first),
        astra_owned_pack_bytes(&first_pack) + fixture_web_name_bytes(&first_pack)
    );
    assert_eq!(payload_bytes(&second), expected_increment);
    first_only.insert(key("second", &second_pack.base), second_pack);
    let together = tool_pack_rss_census_stats_for(&first_only);
    assert_eq!(
        payload_bytes(&together) - payload_bytes(&first),
        expected_increment,
        "equal contents in distinct web-name allocations are both resident"
    );
    let field = "shared_pack_payload_bytes_shallow_non_additive";
    assert_eq!(
        together[field].as_u64().expect("fixture value"),
        first[field].as_u64().expect("fixture value")
            + second[field].as_u64().expect("fixture value"),
        "equal contents in distinct web-name allocations are both resident"
    );
}

#[test]
fn astra_observation_preserves_cached_presentation_state() {
    let packs = packs();
    let mut cache = TurnToolPackCache::new();
    let entry = cache.insert(key("read-only-control", &packs.base), packs);
    assert!(
        entry
            .presentations
            .lock()
            .expect("fixture value")
            .is_empty()
    );
    let _ = tool_pack_rss_census_stats_for(&cache);
    assert!(
        entry
            .presentations
            .lock()
            .expect("fixture value")
            .is_empty(),
        "observing an empty presentation cache must not populate it"
    );
    let prepared = entry.starting_catalog(None);
    let before = tool_pack_rss_census_stats_for(&cache);
    let after = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(before, after);
    let presentations = entry.presentations.lock().expect("fixture value");
    assert_eq!(presentations.len(), 1);
    assert!(Arc::ptr_eq(
        &presentations.front().expect("fixture value").1,
        &prepared
    ));
}

fn payload_bytes(stats: &serde_json::Value) -> usize {
    stats["shared_pack_payload_bytes_shallow_non_additive"]
        .as_u64()
        .expect("pack bytes") as usize
}

fn assert_definition_allocation_accounting(field: &str) {
    let mut pack = (*packs()).clone();
    let two: Arc<[ToolDefinition]> = vec![pack.base[0].clone(), pack.base[0].clone()].into();
    pack.base = Arc::clone(&two);
    pack.current = Arc::clone(&two);
    pack.fallback.as_mut().expect("fallback").0 = Arc::clone(&two);
    Arc::make_mut(&mut pack.variants)
        .values_mut()
        .next()
        .expect("variant")
        .0 = two;
    let first_pack = Arc::new(pack);
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let first = tool_pack_rss_census_stats_for(&cache);
    // All four definition fields, and the cloned outer pack, alias one slice.
    cache.insert(
        key("shared", &first_pack.base),
        Arc::new((*first_pack).clone()),
    );
    let shared = tool_pack_rss_census_stats_for(&cache);
    let bytes = first_pack.base.len() * std::mem::size_of::<ToolDefinition>()
        + 2 * std::mem::size_of::<usize>();
    let metric = "definition_slice_bytes_shallow_shared_non_additive";
    assert_eq!(first[metric], bytes);
    assert_eq!(shared[metric], bytes);

    let separate: Arc<[ToolDefinition]> = first_pack.base.to_vec().into();
    assert!(!Arc::ptr_eq(&separate, &first_pack.base));
    assert_eq!(separate.as_ref(), first_pack.base.as_ref());
    let mut second_pack = (*first_pack).clone();
    match field {
        "base" => second_pack.base = separate,
        "current" => second_pack.current = separate,
        "fallback" => second_pack.fallback.as_mut().expect("fallback").0 = separate,
        "variant" => {
            let mut variants = (*second_pack.variants).clone();
            variants.values_mut().next().expect("variant").0 = separate;
            second_pack.variants = Arc::new(variants);
        }
        _ => panic!("unknown field"),
    }
    cache.insert(key("distinct", &first_pack.base), Arc::new(second_pack));
    let distinct = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(
        distinct[metric].as_u64().expect("slice bytes") as usize - bytes,
        bytes
    );
}

#[test]
fn base_definition_slice_uses_allocation_identity() {
    assert_definition_allocation_accounting("base");
}

#[test]
fn current_definition_slice_uses_allocation_identity() {
    assert_definition_allocation_accounting("current");
}

#[test]
fn fallback_definition_slice_uses_allocation_identity() {
    assert_definition_allocation_accounting("fallback");
}

#[test]
fn variant_definition_slice_uses_allocation_identity() {
    assert_definition_allocation_accounting("variant");
}

#[test]
fn owned_digest_buffers_count_per_pack() {
    let first_pack = packs();
    let mut second_pack = (*first_pack).clone();
    second_pack.current_digest.reserve(80);
    second_pack
        .fallback
        .as_mut()
        .expect("fallback")
        .1
        .reserve(160);
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let first = tool_pack_rss_census_stats_for(&cache);
    let owned = astra_owned_pack_bytes(&second_pack);
    cache.insert(key("second", &second_pack.base), Arc::new(second_pack));
    let second = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(payload_bytes(&second) - payload_bytes(&first), owned);
}

fn assert_presentations_unchanged(count: usize) {
    let packs = packs();
    let mut cache = TurnToolPackCache::new();
    let entry = cache.insert(key("read-only", &packs.base), Arc::clone(&packs));
    for index in 0..count {
        // None is deliberately absent, so even a cache hit cannot hide an
        // observer calling starting_catalog(None), including at the bound.
        entry.starting_catalog(Some((
            ToolCapabilityProfile::default(),
            vec![format!("presentation-{index}")],
        )));
    }
    let before = entry
        .presentations
        .lock()
        .expect("presentations")
        .iter()
        .map(|(key, value)| (key.profile, key.promoted.clone(), Arc::clone(value)))
        .collect::<Vec<_>>();
    assert_eq!(before.len(), count, "fixture presentation count");
    let order = cache.insertion_order.clone();
    let projection = Arc::clone(&entry.projection);
    let snapshot = Arc::clone(&projection.snapshot);
    let mut prior = None;
    for _ in 0..16 {
        let stats = tool_pack_rss_census_stats_for(&cache);
        let after = entry.presentations.lock().expect("presentations");
        assert_eq!(
            after.len(),
            before.len(),
            "observation changed presentation count"
        );
        for ((profile, promoted, catalog), (actual_key, actual_catalog)) in
            before.iter().zip(after.iter())
        {
            assert_eq!(
                actual_key.profile, *profile,
                "observation changed presentation order"
            );
            assert_eq!(
                actual_key.promoted, *promoted,
                "observation changed presentation order"
            );
            assert!(
                Arc::ptr_eq(catalog, actual_catalog),
                "observation replaced a presentation"
            );
        }
        assert!(cache.insertion_order == order);
        assert_eq!(cache.packs.len(), 1);
        assert!(Arc::ptr_eq(
            cache.packs.values().next().expect("entry"),
            &entry
        ));
        assert!(Arc::ptr_eq(&entry.packs, &packs));
        assert!(Arc::ptr_eq(&entry.projection, &projection));
        assert!(Arc::ptr_eq(&projection.snapshot, &snapshot));
        if let Some(previous) = prior {
            assert_eq!(stats, previous);
        }
        prior = Some(stats);
    }
}

#[test]
fn observation_preserves_empty_presentations() {
    assert_presentations_unchanged(0);
}

#[test]
fn observation_preserves_partial_presentations() {
    assert_presentations_unchanged(3);
}

#[test]
fn observation_preserves_full_presentations() {
    assert_presentations_unchanged(8);
}

#[test]
fn empty_shared_allocations_and_absent_fallback_have_exact_deltas() {
    let definitions: Arc<[ToolDefinition]> = Arc::new([]);
    let first_pack = Arc::new(SharedToolPacks {
        base: Arc::clone(&definitions),
        local_web_tool_names: Vec::new().into(),
        current: definitions,
        current_digest: String::new(),
        fallback: None,
        variants: Arc::new(HashMap::new()),
    });
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("first", &first_pack.base), Arc::clone(&first_pack));
    let first = tool_pack_rss_census_stats_for(&cache);
    let metric = "definition_slice_bytes_shallow_shared_non_additive";
    let header = 2 * std::mem::size_of::<usize>();
    assert_eq!(first[metric], header);
    assert_eq!(
        payload_bytes(&first),
        std::mem::size_of::<SharedToolPacks>() + header
    );
    cache.insert(
        key("shared", &first_pack.base),
        Arc::new((*first_pack).clone()),
    );
    let shared = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(shared[metric], header);
    assert_eq!(
        payload_bytes(&shared) - payload_bytes(&first),
        astra_owned_pack_bytes(&first_pack)
    );
    let mut separate = (*first_pack).clone();
    separate.base = Arc::new([]);
    assert!(!Arc::ptr_eq(&separate.base, &first_pack.base));
    cache.insert(key("distinct", &first_pack.base), Arc::new(separate));
    let distinct = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(
        distinct[metric].as_u64().expect("slice bytes") as usize - header,
        header
    );
}

#[test]
fn all_variant_buffers_count_even_when_definitions_alias() {
    let mut pack = (*packs()).clone();
    let mut digest = String::with_capacity(93);
    digest.push_str("different");
    let names = vec!["another".to_owned(), "second".repeat(7)];
    let buffers = names.capacity() * std::mem::size_of::<String>()
        + names[0].capacity()
        + names[1].capacity()
        + digest.capacity();
    let original = fixture_variant_bytes(&pack);
    let capacity = pack.variants.capacity();
    Arc::make_mut(&mut pack.variants).insert(names, (Arc::clone(&pack.base), digest));
    let slots = (pack.variants.capacity() - capacity)
        * std::mem::size_of::<(Vec<String>, (Arc<[ToolDefinition]>, String))>();
    let expected = astra_owned_pack_bytes(&pack) + original + buffers + slots;
    let mut cache = TurnToolPackCache::new();
    cache.insert(key("two", &pack.base), Arc::new(pack));
    let result = tool_pack_rss_census_stats_for(&cache);
    assert_eq!(payload_bytes(&result), expected);
    assert_eq!(
        result["definition_slice_bytes_shallow_shared_non_additive"],
        std::mem::size_of::<ToolDefinition>() + 2 * std::mem::size_of::<usize>()
    );
}

#[tokio::test]
async fn rss_census_turn_setup_details_precede_queued_removal() {
    let cache = TurnSetupReductionCache::default();
    let id = SessionId::new("sample");
    install_setup(&cache, &id, "first").await;
    install_setup(&cache, &id, "second").await;
    let guard = cache.entries.lock().await;
    let ((total, detail), removed, ()) = tokio::join!(
        biased;
        cache.rss_census_stats(),
        cache.remove_session(&id),
        async { drop(guard) }
    );
    assert_eq!((total, removed), (2, 2));
    assert_eq!(detail["entries"], total);
    assert_eq!(detail["per_session"][0]["entries"], total);
    assert_eq!(cache.rss_census_stats().await.0, 0);
}

async fn install_setup(cache: &TurnSetupReductionCache, id: &SessionId, provider: &str) {
    let selector = TurnSetupReductionSelector {
        run_id: RunId::new("run"),
        branch_id: None,
        agent_id: None,
        provider: provider.into(),
        model: "test".into(),
        account_scope: None,
        auth_scope: "test".into(),
    };
    cache
        .install(
            id.clone(),
            (&selector).into(),
            CachedTurnSetupReduction {
                last_touched: 0,
                revision: None,
                reduction: TurnSetupReduction::new(selector),
            },
        )
        .await;
}

// The emitter test runs in its own process, so it alone owns the global turn cache.
pub(crate) async fn seed_caches(
    setup: &TurnSetupReductionCache,
    warm: &WarmJournalProjectionCache,
) -> serde_json::Value {
    for name in ["one", "two"] {
        let id = SessionId::new(name);
        warm.install(id.clone(), CachedWarmJournalProjection::default());
        install_setup(setup, &id, "private-selector").await;
        if name == "one" {
            install_setup(setup, &id, "other-selector").await;
        }
    }
    let packs = packs();
    let mut cache = turn_tool_pack_cache().lock().expect("packs");
    assert!(cache.packs.is_empty());
    cache.insert(key("private-key", &packs.base), Arc::clone(&packs));
    let header = 2 * size_of::<usize>();
    serde_json::json!({
        "key_and_pointer_slot_bytes_estimate": cache.packs.capacity() * (size_of::<TurnToolPackCacheKey>() + size_of::<Arc<CachedTurnToolCatalog>>()),
        "insertion_order_slot_bytes_estimate": cache.insertion_order.capacity() * size_of::<TurnToolPackCacheKey>(),
        "catalog_entry_struct_bytes_shallow_non_additive": size_of::<CachedTurnToolCatalog>() + header,
        "shared_pack_payload_bytes_shallow_non_additive": astra_owned_pack_bytes(&packs) + fixture_variant_bytes(&packs),
        "definition_slice_bytes_shallow_shared_non_additive": size_of::<ToolDefinition>() + header,
        "warm": size_of::<CachedWarmJournalProjection>(),
        "setup": size_of::<CachedTurnSetupReduction>(),
    })
}

pub(crate) async fn assert_skips_setup(
    setup: &TurnSetupReductionCache,
    trace: impl std::future::Future<Output = ()>,
) {
    use futures_util::FutureExt;
    let _guard = setup.entries.lock().await;
    assert_eq!(
        trace.now_or_never(),
        Some(()),
        "disabled trace waited on the setup cache"
    );
}
