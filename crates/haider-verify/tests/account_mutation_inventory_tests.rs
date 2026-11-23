//! Account mutation call graph and the single command completion boundary.
#![allow(clippy::expect_used)]
use std::collections::BTreeSet;

fn inventory(source: &str, file: &str) -> BTreeSet<String> {
    let mut name = "";
    let mut body = String::new();
    let mut functions = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        let signature = trimmed
            .strip_prefix("pub(crate) ")
            .or_else(|| trimmed.strip_prefix("pub(super) "))
            .or_else(|| trimmed.strip_prefix("pub "))
            .unwrap_or(trimmed);
        let signature = signature.strip_prefix("async ").unwrap_or(signature);
        if let Some(signature) = signature.strip_prefix("fn ") {
            functions.push((name.to_owned(), std::mem::take(&mut body)));
            name = signature.split('(').next().expect("function name");
        }
        if !trimmed.starts_with("//") {
            body.push_str(line);
        }
    }
    functions.push((name.to_owned(), body));
    let mut calls = BTreeSet::new();
    let methods = [
        "add",
        "remove",
        "replace",
        "replace_and_select",
        "set_status",
        "set_identity",
        "reconcile_identity",
        "invalidate_incarnation",
        "mint_incarnation",
        "configure",
        "save",
        "put",
        "delete",
        "select",
        "set_label",
        "backfill_identity",
        "set_default_model",
        "set_trust",
    ];
    for (name, body) in functions {
        let compact = body;
        for method in methods {
            let call = format!(".{method}(");
            for (offset, _) in compact.match_indices(&call) {
                let prefix = compact[..offset].trim_end();
                let receiver = prefix
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .expect("receiver");
                let receiver = if receiver.is_empty() {
                    "<expression>"
                } else {
                    receiver
                };
                calls.insert(format!("{file}:{name}:{receiver}.{method}"));
            }
        }
    }
    calls
}

#[test]
fn account_mutation_entry_points_use_the_lifecycle_boundary() {
    let accounts = include_str!("../../haider-daemon/src/accounts.rs");
    let oauth = include_str!("../../haider-daemon/src/oauth.rs");
    let boundary = include_str!("../../haider-daemon/src/accounts/lifecycle_command.rs");
    assert!(accounts.contains("lifecycle::install(config)"));
    assert!(accounts.contains("lifecycle_command::begin(command, management.as_ref())"));
    assert!(
        accounts.contains("completion\n") || accounts.contains("completion.complete("),
        "all commands finish before delivering replies"
    );
    assert!(boundary.contains("lifecycle::complete_command("));
    assert!(
        boundary.contains("AccountCommand::ReconcileSources => completion.automatic = true"),
        "automatic changes use the common completion boundary too"
    );
    assert!(
        !boundary.contains("_ =>"),
        "commands must register completion explicitly"
    );
    assert!(
        !oauth.contains("async fn refresh_gcloud")
            || oauth.contains("AccountCommand::RefreshGcloud")
    );
    let command_body = accounts
        .split("pub(crate) enum AccountCommand {")
        .nth(1)
        .expect("command registry")
        .split("\n}")
        .next()
        .expect("enum body");
    let commands: BTreeSet<&str> = command_body
        .lines()
        .filter(|line| line.starts_with("    ") && !line.starts_with("        "))
        .map(str::trim)
        .filter(|line| line.chars().next().is_some_and(char::is_uppercase))
        .map(|line| line.split(['(', ' ', ',']).next().expect("variant"))
        .collect();
    let registered: BTreeSet<&str> = [
        "Login",
        "AddOAuth",
        "OAuthImportSources",
        "ImportOAuth",
        "DeviceCandidates",
        "RefreshDeviceDiscovery",
        "SourceList",
        "SourceAdd",
        "SourceRemove",
        "SourceScan",
        "ReconcileSources",
        "RetryCatalogAfterSourceReconcile",
        "ImportDevice",
        "SetActive",
        "SetLabel",
        "RefreshIdentity",
        "Remove",
        "SetDefaultModel",
        "ConfigureProvider",
        "ProbeProviderModels",
        "RemoveProvider",
        "SetProviderTrust",
        "RefreshProviderModels",
        "ProviderModelsRefreshCompleted",
        "RefreshGcloud",
        "BeginOAuthRefresh",
        "BeginOAuthImportHeal",
        "ApplyOAuthRefresh",
        "ExpireOAuthRefresh",
        "ResolveCredential",
        "ResolveSelectedCredential",
        "ResolveUsageAlternate",
        "MarkLimited",
        "Shutdown",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        commands, registered,
        "a new command requires lifecycle participation review"
    );
    let mut actual = inventory(accounts, "accounts.rs");
    actual.extend(inventory(oauth, "oauth.rs"));
    let expected: BTreeSet<String> = [
        "accounts.rs:apply_legacy_anthropic_identity:accounts.set_identity",
        "accounts.rs:apply_legacy_anthropic_identity:vault.put",
        "accounts.rs:apply_oauth_refresh:accounts.set_status",
        "accounts.rs:apply_oauth_refresh:vault_for_put.put",
        "accounts.rs:backfill_oauth_identities:accounts.backfill_identity",
        "accounts.rs:backfill_oauth_identities:accounts.set_status",
        "accounts.rs:begin_provider_models_refresh:linked_sources.remove",
        "accounts.rs:delete:inner.delete",
        "accounts.rs:delete_oauth_staging:vault.delete",
        "accounts.rs:fail_closed_after_refresh_persist:accounts.set_status",
        "accounts.rs:fail_closed_after_refresh_persist:vault_for_delete.delete",
        "accounts.rs:handle_login:accounts.add",
        "accounts.rs:handle_login:accounts.replace",
        "accounts.rs:handle_login:pending.remove",
        "accounts.rs:handle_login:vault.delete",
        "accounts.rs:handle_login:vault.put",
        "accounts.rs:handle_oauth_import:accounts.add",
        "accounts.rs:handle_oauth_import:accounts.replace",
        "accounts.rs:handle_oauth_import_heal:vault_for_put.put",
        "accounts.rs:handle_provider_configure:providers.configure",
        "accounts.rs:handle_refresh_identity:accounts.reconcile_identity",
        "accounts.rs:handle_remove_account:accounts.remove",
        "accounts.rs:handle_remove_account:reserved_aliases.remove",
        "accounts.rs:handle_remove_account:vault.delete",
        "accounts.rs:handle_set_active:accounts.select",
        "accounts.rs:handle_set_default_model:providers.set_default_model",
        "accounts.rs:handle_set_label:accounts.set_label",
        "accounts.rs:import_bedrock_env_bearer:accounts.add",
        "accounts.rs:import_bedrock_env_bearer:vault.delete",
        "accounts.rs:initialize:model_source.replace",
        "accounts.rs:insert:entries.remove",
        "accounts.rs:keyless_construction_credential:staging.put",
        "accounts.rs:mint_provider_incarnations:accounts.mint_incarnation",
        "accounts.rs:persist_native_store_attention:accounts.set_status",
        "accounts.rs:persist_oauth_bundle:accounts.add",
        "accounts.rs:persist_oauth_bundle:accounts.replace",
        "accounts.rs:persist_oauth_bundle:accounts.replace_and_select",
        "accounts.rs:persist_oauth_bundle:vault_for_put.put",
        "accounts.rs:persist_oauth_bundle:vault_for_rollback.delete",
        "accounts.rs:persist_oauth_bundle:vault_for_rollback.put",
        "accounts.rs:persist_oauth_import_material:rollback_vault.delete",
        "accounts.rs:persist_oauth_import_material:rollback_vault.put",
        "accounts.rs:persist_oauth_import_material:vault_for_put.put",
        "accounts.rs:persist_refresh_expired_or_tombstone:accounts.set_status",
        "accounts.rs:persist_refresh_expired_or_tombstone:vault_for_delete.delete",
        "accounts.rs:put:inner.put",
        "accounts.rs:put_oauth_staging:vault.put",
        "accounts.rs:reconcile_credential_sources:accounts.add",
        "accounts.rs:reconcile_credential_sources:accounts.invalidate_incarnation",
        "accounts.rs:reconcile_credential_sources:accounts.replace",
        "accounts.rs:reconcile_credential_sources:accounts.set_status",
        "accounts.rs:reconcile_login_receipts_from:accounts.add",
        "accounts.rs:reconcile_oauth_add_receipts_from:accounts.add",
        "accounts.rs:reconcile_oauth_add_receipts_from:accounts.replace",
        "accounts.rs:reconcile_oauth_add_receipts_from:vault.delete",
        "accounts.rs:reconcile_remove_receipts:accounts.remove",
        "accounts.rs:reconcile_remove_receipts:vault.delete",
        "accounts.rs:reconcile_set_active_receipts:accounts.select",
        "accounts.rs:redact_probe_error:reason.replace",
        "accounts.rs:refresh_gcloud_account:accounts.add",
        "accounts.rs:refresh_gcloud_account:accounts.replace",
        "accounts.rs:refresh_gcloud_account:accounts.set_identity",
        "accounts.rs:refresh_gcloud_account:accounts.set_status",
        "accounts.rs:refresh_gcloud_account:vault_for_write.put",
        "accounts.rs:remove:providers.remove",
        "accounts.rs:resolve:<expression>.replace",
        "accounts.rs:resolve:temporary.put",
        "accounts.rs:resolve_account_with_health:accounts.select",
        "accounts.rs:resolve_account_with_health:accounts.set_status",
        "accounts.rs:restore_staged_oauth_target:accounts.add",
        "accounts.rs:restore_staged_oauth_target:accounts.replace",
        "accounts.rs:run_account_actor:accounts.invalidate_incarnation",
        "accounts.rs:run_account_actor:accounts.set_status",
        "accounts.rs:run_account_actor:catalog_retry.remove",
        "accounts.rs:run_account_actor:model_refresh_followers.remove",
        "accounts.rs:run_account_actor:model_refresh_routes.remove",
        "accounts.rs:run_account_actor:pending_catalog_discoveries.remove",
        "accounts.rs:run_account_actor:refreshing_providers.remove",
        "accounts.rs:save:store.save",
        "accounts.rs:scope_catalog_for_account:catalog_owners.remove",
        "accounts.rs:sweep_abandoned_oauth_stages:vault.delete",
        "accounts.rs:upgrade_legacy_openai_identities:accounts.set_identity",
        "accounts.rs:upgrade_legacy_openai_identities:vault.put",
        "accounts.rs:validate_provider_api_key:staging.put",
        "accounts.rs:with_catalog_scope:<expression>.remove",
        "oauth.rs:begin_device_flow:flows.remove",
        "oauth.rs:begin_flow:flows.remove",
        "oauth.rs:cancel_connection:active.remove",
        "oauth.rs:cancel_connection:flows.remove",
        "oauth.rs:claim_ready:flows.remove",
        "oauth.rs:load_or_create_kimi_device_id:vault_for_put.put",
        "oauth.rs:parse_callback:content_length.replace",
        "oauth.rs:parse_callback:host.replace",
        "oauth.rs:remove_registered_flight:flights.remove",
        "oauth.rs:reserve_flow_capacity:flows.remove",
        "oauth.rs:send_callback_page:html.replace",
        "oauth.rs:verify:slot.replace",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(
        actual, expected,
        "new mutation paths require lifecycle intent and completion review"
    );
}

#[test]
fn inventory_rejects_a_new_unwrapped_mutation_path() {
    let bypass = "fn new_import(renamed: &mut Accounts, secret_store: &Vault) { secret_store.put(alias, bytes); renamed.set_status(alias, Ok); }";
    let calls = inventory(bypass, "accounts.rs");
    assert!(calls.contains("accounts.rs:new_import:renamed.set_status"));
    assert!(calls.contains("accounts.rs:new_import:secret_store.put"));
}
