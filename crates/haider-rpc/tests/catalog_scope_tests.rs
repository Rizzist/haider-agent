use haider_rpc::{ProviderCatalogKindWire, ProviderCatalogScopeWire, ProviderSummaryWire};
use serde::Deserialize;

#[test]
fn source_witness_keeps_shared_facts_independent_of_the_serving_incarnation()
-> Result<(), Box<dyn std::error::Error>> {
    #[derive(Deserialize)]
    struct LegacyScope {
        key: String,
        account_alias: Option<String>,
        account_incarnation: Option<u64>,
    }
    for (source, alias, incarnation, target, private, permanent) in [
        (None, None, Some(7), None, true, false),
        (Some("source"), None, None, Some(7), false, true),
        (
            Some("source"),
            Some("account"),
            Some(7),
            Some(7),
            true,
            false,
        ),
        (Some("source"), None, None, None, false, true),
    ] {
        let scope = ProviderCatalogScopeWire {
            target_incarnation: target,
            key: "target".into(),
            source_key: source.map(str::to_owned),
            account_alias: alias.map(str::to_owned),
            account_incarnation: incarnation,
        };
        let json = serde_json::to_value(&scope)?;
        let legacy: LegacyScope = serde_json::from_value(json.clone())?;
        assert_eq!(legacy.key, scope.key);
        assert_eq!(legacy.account_alias, scope.account_alias);
        assert_eq!(legacy.account_incarnation, scope.account_incarnation);
        let roundtrip: ProviderCatalogScopeWire = serde_json::from_value(json)?;
        assert_eq!(roundtrip, scope);
        let mut summary: ProviderSummaryWire = serde_json::from_value(serde_json::json!({
            "provider":"fixture", "api_family":"openai_chat_completions", "models":[],
            "catalog":"adapter", "availability":"available", "enabled":true,
            "catalog_scope":scope
        }))?;
        assert_eq!(summary.catalog_is_account_scoped(), private);
        summary.catalog = ProviderCatalogKindWire::Public;
        assert_eq!(summary.catalog_has_permanent_names(), permanent);
    }
    let old: ProviderCatalogScopeWire =
        serde_json::from_str(r#"{"key":"old","account_alias":null,"account_incarnation":7}"#)?;
    assert!(old.source_key.is_none());
    assert!(old.target_incarnation.is_none());
    Ok(())
}
