#![cfg(test)]
#![allow(
    clippy::disallowed_methods,
    reason = "Test-only fixtures exercise raw account persistence and synthetic provider setup."
)]
#![allow(clippy::unwrap_used)] // Test failures should stop at the asserted boundary.

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(target_os = "macos")]
use haider_accounts::KeychainVault;
use haider_accounts::{
    AccountIdentity, AccountStore, AccountsResult, AuthMethod, CredentialAlias,
    CredentialDescriptor, CredentialStatus, ErrorCode, HaiderError, JsonFileStore, MemoryVault,
    Resolver, RotationCallback, RotationDecision, RotationTrigger, StoreLike, Vault, import_env,
};
use haider_protocol::credential::RotationCause;

#[cfg(unix)]
const NOT_UNICODE_HELPER_FLAG: &str = "HAIDER_ACCOUNTS_NOT_UNICODE_HELPER";
#[cfg(unix)]
const NOT_UNICODE_ENV_VAR: &str = "HAIDER_ACCOUNTS_NOT_UNICODE_VALUE";
#[cfg(unix)]
const NOT_UNICODE_SECRET: &[u8] = &[0x66, 0x6f, 0xff];

fn descriptor(
    alias: &str,
    provider: &str,
    status: CredentialStatus,
    active: bool,
) -> CredentialDescriptor {
    CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: CredentialAlias::new(alias),
        provider: provider.to_owned(),
        base_url: None,
        auth_method: AuthMethod::ApiKey,
        identity: format!("{alias}@example.test"),
        status,
        active,
        label: None,
        account_identity: None,
        created_at_ms: None,
    }
}

#[test]
fn account_incarnation_is_durable_monotonic_and_never_reused_after_remove() {
    let directory = tempfile::tempdir().unwrap();
    let store = JsonFileStore::new(directory.path());
    let first = {
        let mut accounts = AccountStore::new(store.clone()).unwrap();
        accounts
            .add(descriptor("same", "provider", CredentialStatus::Ok, true))
            .unwrap();
        let first = accounts
            .get(&CredentialAlias::new("same"))
            .unwrap()
            .incarnation;
        accounts.remove(&CredentialAlias::new("same")).unwrap();
        first
    };
    let second = {
        let mut accounts = AccountStore::new(store.clone()).unwrap();
        accounts
            .add(descriptor("same", "provider", CredentialStatus::Ok, true))
            .unwrap();
        accounts
            .get(&CredentialAlias::new("same"))
            .unwrap()
            .incarnation
    };
    assert!(second > first);
    let third = AccountStore::new(store).unwrap();
    assert_eq!(
        third
            .get(&CredentialAlias::new("same"))
            .unwrap()
            .incarnation,
        second
    );
}

#[test]
fn reserved_incarnation_survives_an_unclean_descriptor_commit() {
    let directory = tempfile::tempdir().unwrap();
    let store = JsonFileStore::new(directory.path());
    let reserved = store.reserve_incarnation(0).unwrap();
    // Simulate the process dying after the counter fsync and before an
    // accounts.json write. A restart must skip the reserved coordinate.
    let mut restarted = AccountStore::new(store).unwrap();
    restarted
        .add(descriptor(
            "after-crash",
            "provider",
            CredentialStatus::Ok,
            true,
        ))
        .unwrap();
    assert!(
        restarted
            .get(&CredentialAlias::new("after-crash"))
            .unwrap()
            .incarnation
            > reserved
    );
}

#[test]
fn legacy_account_row_gets_a_fresh_incarnation_before_use() {
    let directory = tempfile::tempdir().unwrap();
    let store = JsonFileStore::new(directory.path());
    store
        .save(&[descriptor("legacy", "provider", CredentialStatus::Ok, true)])
        .unwrap();
    let first = AccountStore::new(store.clone()).unwrap();
    let incarnation = first
        .get(&CredentialAlias::new("legacy"))
        .unwrap()
        .incarnation;
    assert!(incarnation > 0);
    drop(first);
    let second = AccountStore::new(store).unwrap();
    assert_eq!(
        second
            .get(&CredentialAlias::new("legacy"))
            .unwrap()
            .incarnation,
        incarnation
    );
}

#[test]
fn identical_api_key_digest_preserves_incarnation_and_replacement_mints() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let mut first = descriptor("key", "provider", CredentialStatus::Ok, true);
    first.credential_digest = Some("digest-A".into());
    accounts.add(first.clone()).unwrap();
    let alias = CredentialAlias::new("key");
    let incarnation = accounts.get(&alias).unwrap().incarnation;
    accounts.replace(first.clone()).unwrap();
    assert_eq!(accounts.get(&alias).unwrap().incarnation, incarnation);
    first.credential_digest = Some("digest-B".into());
    accounts.replace(first).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > incarnation);
}

#[test]
fn configuration_boundary_mints_once_then_identical_key_keeps_that_incarnation() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let mut key = descriptor("configured", "provider", CredentialStatus::Ok, true);
    key.credential_digest = Some("same-synthetic-key-digest".into());
    accounts.add(key.clone()).unwrap();
    let alias = CredentialAlias::new("configured");
    let first = accounts.get(&alias).unwrap().incarnation;
    accounts.mint_incarnation(&alias).unwrap();
    let boundary = accounts.get(&alias).unwrap().incarnation;
    assert!(boundary > first);
    accounts.replace(key).unwrap();
    assert_eq!(accounts.get(&alias).unwrap().incarnation, boundary);
}

fn oauth_incarnation_fixture(
    provider: &str,
    account_id: &str,
    email: Option<&str>,
    digest: &str,
    captured_at: u64,
) -> CredentialDescriptor {
    let mut row = descriptor("linked", provider, CredentialStatus::Ok, true);
    row.auth_method = AuthMethod::OAuth;
    row.identity = "same display".into();
    row.account_identity = Some(AccountIdentity {
        subject_hash: None,
        email: email.map(str::to_owned),
        display_name: Some("same display".into()),
        account_id: Some(account_id.into()),
        plan: None,
        issuer: Some("synthetic-issuer".into()),
        captured_at,
        verified: false,
    });
    row.credential_digest = Some(digest.into());
    row
}

#[test]
fn linked_source_equal_and_colliding_timestamps_use_credential_continuity() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let a = oauth_incarnation_fixture("kimi-oauth", "kimi:source", None, "A", 1000);
    accounts.add(a.clone()).unwrap();
    let alias = CredentialAlias::new("linked");
    let first = accounts.get(&alias).unwrap().incarnation;
    let mut identical = a.clone();
    identical.account_identity.as_mut().unwrap().captured_at = 1001;
    accounts.replace(identical).unwrap();
    assert_eq!(accounts.get(&alias).unwrap().incarnation, first);
    let b = oauth_incarnation_fixture("kimi-oauth", "kimi:source", None, "B", 1000);
    accounts.replace(b).unwrap();
    let second = accounts.get(&alias).unwrap().incarnation;
    assert!(second > first);
    // A source without a representable filesystem timestamp projects zero;
    // that shared sentinel is not an identity coordinate either.
    let unavailable = oauth_incarnation_fixture("kimi-oauth", "kimi:source", None, "C", 0);
    accounts.replace(unavailable).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > second);
}

#[test]
fn stable_grok_user_and_openai_user_coordinates_preserve_incarnation() {
    for (provider, account_id, email) in [
        ("grok-oauth", "xai:user-1", None),
        ("openai-oauth", "user:6:user-1;workspace:6:acct-1", None),
        ("openai-oauth", "acct-1", Some("one@example.test")),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
        accounts
            .add(oauth_incarnation_fixture(
                provider, account_id, email, "A", 1,
            ))
            .unwrap();
        let alias = CredentialAlias::new("linked");
        let first = accounts.get(&alias).unwrap().incarnation;
        accounts
            .replace(oauth_incarnation_fixture(
                provider, account_id, email, "B", 2,
            ))
            .unwrap();
        assert_eq!(
            accounts.get(&alias).unwrap().incarnation,
            first,
            "{provider}/{account_id}"
        );
    }
}

#[test]
fn verified_openai_workspace_without_user_or_email_cannot_prove_continuity() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let mut a = oauth_incarnation_fixture("openai-oauth", "acct-1", None, "A", 1);
    a.account_identity.as_mut().unwrap().verified = true;
    accounts.add(a.clone()).unwrap();
    let alias = CredentialAlias::new("linked");
    let first = accounts.get(&alias).unwrap().incarnation;
    a.credential_digest = Some("B".into());
    accounts.replace(a).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > first);
}

#[test]
fn whitespace_only_account_components_do_not_prove_continuity() {
    for (account_id, email) in [("user: ", None), ("workspace", Some(" "))] {
        let directory = tempfile::tempdir().unwrap();
        let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
        let mut row = oauth_incarnation_fixture("openai-oauth", account_id, email, "A", 1);
        row.account_identity.as_mut().unwrap().verified = true;
        accounts.add(row.clone()).unwrap();
        let alias = CredentialAlias::new("linked");
        let first = accounts.get(&alias).unwrap().incarnation;
        row.credential_digest = Some("B".into());
        accounts.replace(row).unwrap();
        assert!(
            accounts.get(&alias).unwrap().incarnation > first,
            "{account_id:?}/{email:?}"
        );
    }
}

#[test]
fn truncated_identity_coordinates_do_not_prove_continuity() {
    let long_user = format!("user:{}", "u".repeat(507));
    let long_email = format!("{}@x.test", "e".repeat(505));
    let long_issuer = format!("https://{}", "i".repeat(504));
    assert_eq!(long_user.chars().count(), 512);
    assert_eq!(long_email.chars().count(), 512);
    assert_eq!(long_issuer.chars().count(), 512);
    for (account_id, email, issuer) in [
        (long_user.as_str(), None, "https://issuer.example"),
        (
            "acct-1",
            Some(long_email.as_str()),
            "https://issuer.example",
        ),
        (
            "user:6:user-1;workspace:6:acct-1",
            None,
            long_issuer.as_str(),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
        let mut row = oauth_incarnation_fixture("openai-oauth", account_id, email, "A", 1);
        row.account_identity.as_mut().unwrap().issuer = Some(issuer.into());
        row.account_identity.as_mut().unwrap().verified = true;
        accounts.add(row.clone()).unwrap();
        let alias = CredentialAlias::new("linked");
        let first = accounts.get(&alias).unwrap().incarnation;
        row.credential_digest = Some("B".into());
        accounts.replace(row).unwrap();
        assert!(accounts.get(&alias).unwrap().incarnation > first);
    }
}

#[test]
fn source_removal_invalidates_even_if_same_path_and_bytes_return() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let row = oauth_incarnation_fixture("kimi-oauth", "kimi:source", None, "A", 1);
    accounts.add(row.clone()).unwrap();
    let alias = CredentialAlias::new("linked");
    let first = accounts.get(&alias).unwrap().incarnation;
    accounts.invalidate_incarnation(&alias).unwrap();
    accounts.replace(row).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > first);
}

#[test]
fn manual_identity_refresh_mints_for_changed_scope_and_keeps_proven_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    accounts
        .add(oauth_incarnation_fixture(
            "openai-oauth",
            "workspace-A",
            Some("a@example.test"),
            "A",
            1,
        ))
        .unwrap();
    let alias = CredentialAlias::new("linked");
    let first = accounts.get(&alias).unwrap().incarnation;
    let same = accounts.get(&alias).unwrap().account_identity.clone();
    accounts
        .reconcile_identity(&alias, same, Some("B".into()))
        .unwrap();
    assert_eq!(accounts.get(&alias).unwrap().incarnation, first);
    let mut changed = accounts
        .get(&alias)
        .unwrap()
        .account_identity
        .clone()
        .unwrap();
    changed.account_id = Some("workspace-B".into());
    accounts
        .reconcile_identity(&alias, Some(changed), Some("B".into()))
        .unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > first);
}

#[test]
fn claude_direct_import_equal_intake_time_mints_incarnation() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let mut a = oauth_incarnation_fixture("anthropic-oauth", "same-plan-label", None, "A", 1000);
    a.account_identity.as_mut().unwrap().account_id = None;
    accounts.add(a.clone()).unwrap();
    let alias = CredentialAlias::new("linked");
    let first = accounts.get(&alias).unwrap().incarnation;
    a.credential_digest = Some("B".into());
    accounts.replace(a).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > first);
}

#[test]
fn memory_vault_alias_round_trip_and_delete_are_stable() {
    let vault = MemoryVault::new();
    let beta = CredentialAlias::new("beta");
    let alpha = CredentialAlias::new("alpha");

    vault.put(&beta, b"beta-secret").unwrap();
    vault.put(&alpha, b"alpha-secret").unwrap();

    assert_eq!(
        vault.list().unwrap(),
        vec![CredentialAlias::new("alpha"), CredentialAlias::new("beta")]
    );
    assert_eq!(
        vault.resolve(&alpha).unwrap().expose_secret(),
        b"alpha-secret"
    );

    vault.delete(&alpha).unwrap();
    vault.delete(&alpha).unwrap();
    let error = vault.resolve(&alpha).unwrap_err();
    assert_eq!(error.code, ErrorCode::CredentialMissing);
}

#[test]
fn secret_handle_debug_and_display_are_redacted() {
    let vault = MemoryVault::new();
    let alias = CredentialAlias::new("redaction");
    let secret = "never-print-this-token";
    vault.put(&alias, secret.as_bytes()).unwrap();

    let handle = vault.resolve(&alias).unwrap();
    let debug = format!("{handle:?}");
    let display = format!("{handle}");

    assert_eq!(debug, "SecretHandle([REDACTED])");
    assert_eq!(display, "[REDACTED]");
    assert!(!debug.contains(secret));
    assert!(!display.contains(secret));
}

#[test]
fn account_store_enforces_one_active_account_per_provider() {
    let directory = tempfile::tempdir().unwrap();
    let store = JsonFileStore::new(directory.path());
    let mut accounts = AccountStore::new(store.clone()).unwrap();

    accounts
        .add(descriptor("first", "openai", CredentialStatus::Ok, false))
        .unwrap();
    accounts
        .add(descriptor("second", "openai", CredentialStatus::Ok, false))
        .unwrap();
    assert_active(&accounts, "openai", "first");

    accounts
        .add(descriptor("third", "openai", CredentialStatus::Ok, true))
        .unwrap();
    assert_active(&accounts, "openai", "third");
    assert_eq!(
        accounts
            .list()
            .iter()
            .filter(|account| account.provider == "openai" && account.active)
            .count(),
        1
    );

    accounts.select(&CredentialAlias::new("second")).unwrap();
    assert_active(&accounts, "openai", "second");
    accounts.remove(&CredentialAlias::new("second")).unwrap();
    assert_active(&accounts, "openai", "first");

    let reloaded = AccountStore::new(store).unwrap();
    assert_active(&reloaded, "openai", "first");
    assert_eq!(reloaded.list().len(), 2);
}

#[test]
fn new_accounts_are_timestamped_while_legacy_rows_stay_unknown() {
    let legacy = descriptor("legacy", "openai", CredentialStatus::Ok, true);
    let mut accounts = AccountStore::new(SnapshotStore::with_descriptors(vec![legacy])).unwrap();
    assert_eq!(accounts.list()[0].created_at_ms, None);
    accounts
        .backfill_identity(
            &CredentialAlias::new("legacy"),
            AccountIdentity {
                subject_hash: None,
                email: Some("owner@example.test".into()),
                display_name: None,
                account_id: None,
                plan: Some("pro".into()),
                issuer: None,
                captured_at: 964,
                verified: false,
            },
        )
        .unwrap();
    assert_eq!(accounts.list()[0].created_at_ms, None);

    accounts
        .add(descriptor("fresh", "openai", CredentialStatus::Ok, false))
        .unwrap();
    let created = accounts
        .get(&CredentialAlias::new("fresh"))
        .and_then(|descriptor| descriptor.created_at_ms);
    assert!(created.is_some());
    accounts
        .replace(descriptor("fresh", "openai", CredentialStatus::Ok, false))
        .unwrap();
    assert_eq!(
        accounts
            .get(&CredentialAlias::new("fresh"))
            .and_then(|descriptor| descriptor.created_at_ms),
        created
    );
}

#[test]
fn account_store_rejects_corrupt_active_invariant_on_load() {
    let store = SnapshotStore::with_descriptors(vec![
        descriptor("one", "anthropic", CredentialStatus::Ok, true),
        descriptor("two", "anthropic", CredentialStatus::Ok, true),
    ]);

    let error = AccountStore::new(store).err().unwrap();
    assert_eq!(error.code, ErrorCode::StoreCorrupt);
}

#[test]
fn failed_persistence_does_not_mutate_account_view() {
    let store = FailingSaveStore;
    let mut accounts = AccountStore::new(store).unwrap();

    let error = accounts
        .add(descriptor("one", "openai", CredentialStatus::Ok, true))
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::StoreLocked);
    assert!(accounts.list().is_empty());
}

#[test]
fn resolver_picks_the_active_account() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "inactive",
            "openai",
            CredentialStatus::Ok,
            false,
        ))
        .unwrap();
    accounts
        .add(descriptor("active", "openai", CredentialStatus::Ok, true))
        .unwrap();
    let vault = MemoryVault::new();
    vault
        .put(&CredentialAlias::new("inactive"), b"inactive-secret")
        .unwrap();
    vault
        .put(&CredentialAlias::new("active"), b"active-secret")
        .unwrap();
    let callback = FixedRotation::new(RotationDecision::Stop);
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let (selected, secret) = resolver.resolve_for_provider("openai").unwrap();

    assert_eq!(selected.alias, CredentialAlias::new("active"));
    assert_eq!(secret.expose_secret(), b"active-secret");
    assert_eq!(callback.calls(), 0);
}

#[test]
fn expired_limit_is_skipped_without_invoking_rotation_callback() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "stale-limit",
            "openai",
            CredentialStatus::Limited {
                until_ms: 0,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            true,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    vault
        .put(&CredentialAlias::new("stale-limit"), b"usable-again")
        .unwrap();
    let callback = FixedRotation::new(RotationDecision::Stop);
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let (selected, secret) = resolver.resolve_for_provider("openai").unwrap();

    assert_eq!(selected.alias, CredentialAlias::new("stale-limit"));
    assert_eq!(secret.expose_secret(), b"usable-again");
    assert_eq!(callback.calls(), 0);
}

#[test]
fn current_limit_delegates_rotation_decision_to_callback() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "limited",
            "openai",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            true,
        ))
        .unwrap();
    accounts
        .add(descriptor(
            "alternate",
            "openai",
            CredentialStatus::Ok,
            false,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    vault
        .put(&CredentialAlias::new("alternate"), b"alternate-secret")
        .unwrap();
    let callback = FixedRotation::new(RotationDecision::RotateTo(CredentialAlias::new(
        "alternate",
    )));
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let (selected, secret) = resolver.resolve_for_provider("openai").unwrap();

    assert_eq!(selected.alias, CredentialAlias::new("alternate"));
    assert_eq!(secret.expose_secret(), b"alternate-secret");
    assert_eq!(callback.calls(), 1);
}

#[test]
fn model_weekly_limit_rotates_only_for_the_limited_model() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "opus-limited",
            "anthropic",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: Some("weekly_opus".into()),
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            true,
        ))
        .unwrap();
    accounts
        .add(descriptor(
            "alternate",
            "anthropic",
            CredentialStatus::Ok,
            false,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    vault
        .put(&CredentialAlias::new("opus-limited"), b"sonnet-usable")
        .unwrap();
    vault
        .put(&CredentialAlias::new("alternate"), b"opus-usable")
        .unwrap();
    let callback = FixedRotation::new(RotationDecision::RotateTo(CredentialAlias::new(
        "alternate",
    )));
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let sonnet = resolver
        .resolve_descriptor_for_provider_model("anthropic", Some("claude-sonnet-4"))
        .unwrap();
    assert_eq!(sonnet.alias, CredentialAlias::new("opus-limited"));
    assert_eq!(callback.calls(), 0);

    let opus = resolver
        .resolve_descriptor_for_provider_model("anthropic", Some("claude-opus-4"))
        .unwrap();
    assert_eq!(opus.alias, CredentialAlias::new("alternate"));
    assert_eq!(callback.calls(), 1);
}

#[test]
fn concurrent_model_windows_preserve_each_models_preflight_limit() {
    let status = CredentialStatus::Limited {
        until_ms: 9_000,
        window: Some("weekly_sonnet".into()),
        reset_unknown: false,
        additional_windows: vec![haider_protocol::credential::LimitedWindowV1 {
            until_ms: 8_000,
            window: Some("weekly_opus".into()),
            reset_unknown: false,
        }],
    };
    assert_eq!(
        haider_accounts::limited_status_for_model(&status, Some("claude-opus-4"), 1_000),
        Some((8_000, Some("weekly_opus"), false))
    );
    assert_eq!(
        haider_accounts::limited_status_for_model(&status, Some("claude-sonnet-4"), 1_000),
        Some((9_000, Some("weekly_sonnet"), false))
    );
    assert_eq!(
        haider_accounts::limited_status_for_model(&status, Some("claude-haiku-4"), 1_000),
        None
    );
    assert_eq!(
        haider_accounts::limited_status_for_model(&status, Some("claude-opus-4"), 8_001),
        None,
        "the expired Opus window must not inherit the still-active Sonnet limit"
    );
}

#[test]
fn account_wide_and_unknown_windows_remain_limited_for_every_model() {
    for window in [None, Some("weekly".to_owned()), Some("unknown".to_owned())] {
        assert!(haider_accounts::limited_window_covers_model(
            window.as_deref(),
            Some("claude-opus")
        ));
        assert!(haider_accounts::limited_window_covers_model(
            window.as_deref(),
            Some("claude-sonnet")
        ));
    }
}

#[test]
fn model_window_scope_requires_an_unambiguous_family() {
    for model in [
        "custom-alias",
        "octopus",
        "sonnetastic",
        "superhaiku",
        "opus4",
        "λopus",
        "Opus-Sonnet",
        "OPUS_HAIKU",
        "sonnet/haiku",
        "Opus.Sonnet.Haiku",
    ] {
        for window in ["weekly_opus", "weekly_sonnet"] {
            assert!(haider_accounts::limited_window_covers_model(
                Some(window),
                Some(model)
            ));
            assert!(!haider_accounts::limited_meter_window_covers_model(
                Some(window),
                model
            ));
        }
    }
    for (model, family) in [
        ("Claude-OPUS-4-6", "opus"),
        ("claude_sonnet_4", "sonnet"),
        ("claude/Haiku/latest", "haiku"),
        ("Claude:OPUS/opus.v4", "opus"),
        ("SONNET", "sonnet"),
    ] {
        for (window, limited) in [("weekly_opus", "opus"), ("weekly_sonnet", "sonnet")] {
            assert_eq!(
                haider_accounts::limited_window_covers_model(Some(window), Some(model)),
                family == limited
            );
            assert_eq!(
                haider_accounts::limited_meter_window_covers_model(Some(window), model),
                family == limited
            );
        }
    }
    assert!(haider_accounts::limited_window_covers_model(
        Some("weekly_opus"),
        None
    ));
    for window in [None, Some("weekly"), Some("unknown"), Some("future_window")] {
        assert!(haider_accounts::limited_meter_window_covers_model(
            window,
            "Opus-Sonnet"
        ));
    }
}

#[test]
fn model_weekly_limit_rejects_same_model_as_rotation_target() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "active",
            "anthropic",
            CredentialStatus::Ok,
            true,
        ))
        .unwrap();
    accounts
        .add(descriptor(
            "opus-limited",
            "anthropic",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: Some("weekly_opus".to_owned()),
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            false,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    let callback = FixedRotation::new(RotationDecision::RotateTo(CredentialAlias::new(
        "opus-limited",
    )));
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let error = resolver
        .resolve_alternate_descriptor_for_model(
            "anthropic",
            &CredentialAlias::new("active"),
            RotationTrigger::RateLimit {
                until_ms: u64::MAX,
                window: Some("weekly".into()),
                reset_unknown: false,
            },
            Some("claude-opus-4"),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::CredentialLimited);
    let sonnet = resolver
        .resolve_alternate_descriptor_for_model(
            "anthropic",
            &CredentialAlias::new("active"),
            RotationTrigger::RateLimit {
                until_ms: u64::MAX,
                window: Some("weekly".into()),
                reset_unknown: false,
            },
            Some("claude-sonnet-4"),
        )
        .unwrap();
    assert_eq!(sonnet.alias, CredentialAlias::new("opus-limited"));
}

#[test]
fn rotation_target_that_is_also_limited_stops_after_one_callback() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "limited-active",
            "openai",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            true,
        ))
        .unwrap();
    accounts
        .add(descriptor(
            "limited-target",
            "openai",
            CredentialStatus::Limited {
                until_ms: u64::MAX,
                window: None,
                reset_unknown: false,
                additional_windows: Vec::new(),
            },
            false,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    let callback = FixedRotation::new(RotationDecision::RotateTo(CredentialAlias::new(
        "limited-target",
    )));
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let error = resolver.resolve_for_provider("openai").unwrap_err();

    assert_eq!(error.code, ErrorCode::CredentialLimited);
    assert!(error.retryable);
    assert!(error.message.contains("limited-target"));
    assert_eq!(callback.calls(), 1);
}

/// MUTATION CHECK (W5c.1 typed alternate seam): restore the old direct
/// `Expired` rejection or map either authentication trigger to a rate-limit
/// cause/deadline. Expected failure: the checked alternate is not selected,
/// the callback count changes, or the cause/status assertions fail.
/// Verified by revert on 2026-07-29.
#[test]
fn authentication_triggers_use_one_checked_error_rotation_without_a_fake_deadline() {
    let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
    accounts
        .add(descriptor(
            "expired-active",
            "openai",
            CredentialStatus::Expired,
            true,
        ))
        .unwrap();
    accounts
        .add(descriptor(
            "usable-alternate",
            "openai",
            CredentialStatus::Ok,
            false,
        ))
        .unwrap();
    let vault = MemoryVault::new();
    vault
        .put(
            &CredentialAlias::new("usable-alternate"),
            b"alternate-secret",
        )
        .unwrap();
    let callback = FixedRotation::new(RotationDecision::RotateTo(CredentialAlias::new(
        "usable-alternate",
    )));
    let resolver = Resolver::new(&accounts, &vault, &callback);

    let (selected, secret) = resolver.resolve_for_provider("openai").unwrap();

    assert_eq!(selected.alias, CredentialAlias::new("usable-alternate"));
    assert_eq!(secret.expose_secret(), b"alternate-secret");
    assert_eq!(callback.calls(), 1, "policy is invoked exactly once");
    assert_eq!(RotationTrigger::AuthExpired.cause(), RotationCause::Error);
    assert_eq!(RotationTrigger::RefreshFailed.cause(), RotationCause::Error);
    assert!(
        matches!(
            accounts
                .get(&CredentialAlias::new("expired-active"))
                .map(|descriptor| &descriptor.status),
            Some(CredentialStatus::Expired)
        ),
        "authentication failure must not invent a Limited deadline"
    );
}

#[test]
fn wait_and_stop_decisions_preserve_retryability() {
    for (decision, expected_retryable) in [
        (RotationDecision::Wait, true),
        (RotationDecision::Stop, false),
    ] {
        let mut accounts = AccountStore::new(SnapshotStore::default()).unwrap();
        accounts
            .add(descriptor(
                "limited",
                "openai",
                CredentialStatus::Limited {
                    until_ms: u64::MAX,
                    window: None,
                    reset_unknown: false,
                    additional_windows: Vec::new(),
                },
                true,
            ))
            .unwrap();
        let vault = MemoryVault::new();
        let callback = FixedRotation::new(decision);
        let resolver = Resolver::new(&accounts, &vault, &callback);

        let error = resolver.resolve_for_provider("openai").unwrap_err();

        assert_eq!(error.code, ErrorCode::CredentialLimited);
        assert_eq!(error.retryable, expected_retryable);
    }
}

#[test]
fn env_import_reads_and_vaults_a_single_environment_value() {
    let vault = MemoryVault::new();
    let expected = std::env::var("PATH").unwrap();

    let alias = import_env(&vault, "migration-test", "PATH").unwrap();

    assert_eq!(alias, CredentialAlias::new("migration-test-env"));
    assert_eq!(
        vault.resolve(&alias).unwrap().expose_secret(),
        expected.as_bytes()
    );
}

#[test]
fn env_import_of_unset_variable_reports_credential_missing() {
    let vault = MemoryVault::new();

    let error = import_env(&vault, "migration-test", "HAIDER_ACCOUNTS_TEST_UNSET_VAR").unwrap_err();

    assert_eq!(error.code, ErrorCode::CredentialMissing);
    assert!(error.message.contains("HAIDER_ACCOUNTS_TEST_UNSET_VAR"));
}

#[cfg(unix)]
#[test]
fn env_import_of_not_unicode_value_never_exposes_secret() {
    if std::env::var_os(NOT_UNICODE_HELPER_FLAG).is_some() {
        run_not_unicode_import_helper();
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("env_import_of_not_unicode_value_never_exposes_secret")
        .arg("--nocapture")
        .env(NOT_UNICODE_HELPER_FLAG, "1")
        .env(
            NOT_UNICODE_ENV_VAR,
            OsString::from_vec(NOT_UNICODE_SECRET.to_vec()),
        )
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_not_unicode_secret_absent(&output.stdout);
    assert_not_unicode_secret_absent(&output.stderr);
}

#[cfg(unix)]
fn run_not_unicode_import_helper() {
    let vault = MemoryVault::new();
    let error = import_env(&vault, "not-unicode-test", NOT_UNICODE_ENV_VAR).unwrap_err();
    let debug = format!("{error:?}");
    let serialized = serde_json::to_vec(&error).unwrap();

    assert_eq!(error.code, ErrorCode::CredentialMissing);
    assert!(!error.retryable);
    assert_not_unicode_secret_absent(error.message.as_bytes());
    assert_not_unicode_secret_absent(debug.as_bytes());
    assert_not_unicode_secret_absent(&serialized);

    println!("message={}", error.message);
    println!("debug={debug}");
    println!("serialized={}", String::from_utf8(serialized).unwrap());
}

#[test]
fn json_file_store_uses_profile_relative_accounts_file() {
    let directory = tempfile::tempdir().unwrap();
    let store = JsonFileStore::new(directory.path());
    let mut accounts = AccountStore::new(store.clone()).unwrap();
    let vault = MemoryVault::new();
    let alias = CredentialAlias::new("persisted");
    let vaulted_secret = b"vaulted-json-sentinel-7f4b3e9102";

    vault.put(&alias, vaulted_secret).unwrap();
    assert_eq!(
        vault.resolve(&alias).unwrap().expose_secret(),
        vaulted_secret
    );

    accounts
        .add(descriptor(
            "persisted",
            "openai",
            CredentialStatus::Ok,
            true,
        ))
        .unwrap();

    assert_eq!(store.path(), directory.path().join("accounts.json"));
    let json = std::fs::read(store.path()).unwrap();
    assert!(contains_bytes(&json, b"\"alias\": \"persisted\""));
    assert_bytes_absent(&json, vaulted_secret);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires an interactive macOS Keychain; headless CI has no Keychain UI"]
fn keychain_round_trip() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let alias = CredentialAlias::new(format!(
        "haider-accounts-test-{}-{unique}",
        std::process::id()
    ));
    let vault = KeychainVault::new();
    let secret = b"non-production-keychain-test-secret";

    vault.put(&alias, secret).unwrap();
    assert_eq!(vault.resolve(&alias).unwrap().expose_secret(), secret);
    assert!(vault.list().unwrap().contains(&alias));
    vault.delete(&alias).unwrap();
    assert_eq!(
        vault.resolve(&alias).unwrap_err().code,
        ErrorCode::CredentialMissing
    );
}

fn assert_active<S: StoreLike>(accounts: &AccountStore<S>, provider: &str, alias: &str) {
    assert_eq!(
        accounts
            .active_for_provider(provider)
            .map(|account| account.alias.as_str()),
        Some(alias)
    );
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn assert_bytes_absent(haystack: &[u8], needle: &[u8]) {
    assert!(!contains_bytes(haystack, needle));
}

#[cfg(unix)]
fn assert_not_unicode_secret_absent(bytes: &[u8]) {
    // Cover raw propagation, OsString's escaped Debug/Display form, and lossy
    // UTF-8 conversion. A regression must not become invisible merely because
    // Rust renders the invalid byte instead of writing it verbatim.
    for representation in [
        NOT_UNICODE_SECRET,
        b"fo\\xFF",
        b"fo\\xff",
        b"fo\xef\xbf\xbd",
    ] {
        assert_bytes_absent(bytes, representation);
    }
}

#[derive(Default)]
struct SnapshotStore {
    descriptors: Mutex<Vec<CredentialDescriptor>>,
}

impl SnapshotStore {
    fn with_descriptors(descriptors: Vec<CredentialDescriptor>) -> Self {
        Self {
            descriptors: Mutex::new(descriptors),
        }
    }
}

impl StoreLike for SnapshotStore {
    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        COUNTER
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |current| current.max(floor).checked_add(1),
            )
            .map(|previous| previous.max(floor) + 1)
            .map_err(|_| HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false))
    }

    fn load(&self) -> AccountsResult<Vec<CredentialDescriptor>> {
        Ok(self.descriptors.lock().unwrap().clone())
    }

    fn save(&self, descriptors: &[CredentialDescriptor]) -> AccountsResult<()> {
        *self.descriptors.lock().unwrap() = descriptors.to_vec();
        Ok(())
    }
}

/// Store double whose `save` always fails, for no-mutation-on-error tests.
struct FailingSaveStore;

impl StoreLike for FailingSaveStore {
    fn reserve_incarnation(&self, floor: u64) -> Result<u64, HaiderError> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        COUNTER
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |current| current.max(floor).checked_add(1),
            )
            .map(|previous| previous.max(floor) + 1)
            .map_err(|_| HaiderError::new(ErrorCode::Internal, "test incarnation exhausted", false))
    }

    fn load(&self) -> AccountsResult<Vec<CredentialDescriptor>> {
        Ok(Vec::new())
    }

    fn save(&self, _descriptors: &[CredentialDescriptor]) -> AccountsResult<()> {
        Err(haider_accounts::HaiderError::new(
            ErrorCode::StoreLocked,
            "test double rejected save",
            true,
        ))
    }
}

struct FixedRotation {
    decision: RotationDecision,
    calls: AtomicUsize,
}

impl FixedRotation {
    fn new(decision: RotationDecision) -> Self {
        Self {
            decision,
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl RotationCallback for FixedRotation {
    fn on_limited(&self, _alias: &CredentialAlias, _until_ms: u64) -> RotationDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision.clone()
    }

    fn on_rotation(&self, _alias: &CredentialAlias, _trigger: RotationTrigger) -> RotationDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision.clone()
    }
}

/// v0.0.938 account labels: `set_label` sets and CLEARS the operator's
/// display name, while `replace` — the rotation/re-login path — preserves an
/// existing label when the rebuilt descriptor carries none. The two intents
/// are separate methods precisely so absence can mean "keep it" in one and
/// "clear it" in the other without ambiguity.
///
/// MUTATION CHECK (executed): make `replace` overwrite the label
/// unconditionally (drop the is_none guard) and the survives-rotation half
/// fails — every re-authentication would silently discard the chosen name.
#[test]
fn labels_are_set_cleared_and_survive_rotation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let alias = CredentialAlias::new("label-acct");
    store
        .add(descriptor("label-acct", "acme", CredentialStatus::Ok, true))
        .unwrap();

    // Absent by default — a surface falls back to identity, then alias.
    assert_eq!(store.list()[0].label, None);

    let updated = store
        .set_label(&alias, Some("work openai".to_owned()))
        .unwrap();
    assert_eq!(updated.label.as_deref(), Some("work openai"));
    assert_eq!(store.list()[0].label.as_deref(), Some("work openai"));

    // Rotation/re-login rebuilds the descriptor from provider truth with no
    // label; the operator's name must survive.
    let mut rebuilt = descriptor("label-acct", "acme", CredentialStatus::Ok, true);
    rebuilt.identity = "rotated@example.test".to_owned();
    rebuilt.label = None;
    store.replace(rebuilt).unwrap();
    assert_eq!(
        store.list()[0].label.as_deref(),
        Some("work openai"),
        "re-authentication must not discard the chosen name"
    );
    assert_eq!(store.list()[0].identity, "rotated@example.test");

    // An incoming label still wins on replace.
    let mut renamed = descriptor("label-acct", "acme", CredentialStatus::Ok, true);
    renamed.label = Some("renamed by rebuild".to_owned());
    store.replace(renamed).unwrap();
    assert_eq!(store.list()[0].label.as_deref(), Some("renamed by rebuild"));

    // And the label door clears it — absence means clear HERE.
    let cleared = store.set_label(&alias, None).unwrap();
    assert_eq!(cleared.label, None);
    assert_eq!(store.list()[0].label, None);

    // An unknown alias is an honest miss, never a silent no-op.
    assert!(
        store
            .set_label(&CredentialAlias::new("nope"), Some("x".into()))
            .is_err()
    );
}

#[test]
fn transient_cooldown_is_not_a_preflight_usage_window_even_with_a_later_deadline() {
    let mut status = CredentialStatus::Limited {
        until_ms: 600_000,
        window: None,
        reset_unknown: false,
        additional_windows: vec![],
    };
    assert!(haider_accounts::limited_status_for_model(&status, None, 1).is_some());
    assert!(haider_accounts::limited_usage_status_for_model(&status, None, 1).is_none());
    if let CredentialStatus::Limited {
        additional_windows, ..
    } = &mut status
    {
        additional_windows.push(haider_protocol::credential::LimitedWindowV1 {
            until_ms: 300_000,
            window: Some("weekly_opus".into()),
            reset_unknown: false,
        });
    }
    assert_eq!(
        haider_accounts::limited_usage_status_for_model(&status, Some("claude-opus-4"), 1),
        Some((300_000, Some("weekly_opus"), false))
    );
    assert!(
        haider_accounts::limited_usage_status_for_model(&status, Some("claude-sonnet-4"), 1)
            .is_none()
    );
    if let CredentialStatus::Limited { reset_unknown, .. } = &mut status {
        *reset_unknown = true;
    }
    assert_eq!(
        haider_accounts::limited_usage_status_for_model(&status, Some("claude-sonnet-4"), 1),
        Some((600_000, None, true))
    );
}

#[test]
fn manual_grant_identity_refresh_after_rotation_keeps_incarnation_but_intake_does_not() {
    for provider in ["kimi-oauth", "grok-oauth", "anthropic-oauth"] {
        let directory = tempfile::tempdir().unwrap();
        let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
        let id = if provider == "anthropic-oauth" {
            "anthropic:0123456789abcdef".to_owned()
        } else {
            format!("{provider}:grant-0123456789abcdef")
        };
        let row = oauth_incarnation_fixture(provider, &id, None, "A", 1);
        accounts.add(row).unwrap();
        let alias = CredentialAlias::new("linked");
        let first = accounts.get(&alias).unwrap().incarnation;
        let identity = accounts.get(&alias).unwrap().account_identity.clone();
        accounts
            .reconcile_identity(&alias, identity, Some("rotated".into()))
            .unwrap();
        assert_eq!(
            accounts.get(&alias).unwrap().incarnation,
            first,
            "{provider} manual refresh"
        );
        let mut intake = accounts.get(&alias).unwrap().clone();
        intake.credential_digest = Some("new-import".into());
        accounts.replace(intake).unwrap();
        assert!(
            accounts.get(&alias).unwrap().incarnation > first,
            "{provider} intake remains strict"
        );
    }
}

#[test]
fn manual_refresh_does_not_treat_source_or_malformed_grant_labels_as_owned_grants() {
    for (provider, id) in [
        ("kimi-oauth", "kimi:source"),
        ("grok-oauth", "grok:source"),
        ("kimi-oauth", "kimi-oauth:grant-incomplete"),
        ("anthropic-oauth", "anthropic:display-plan"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
        accounts
            .add(oauth_incarnation_fixture(provider, id, None, "A", 1))
            .unwrap();
        let alias = CredentialAlias::new("linked");
        let original = accounts.get(&alias).unwrap().incarnation;
        let identity = accounts.get(&alias).unwrap().account_identity.clone();
        accounts
            .reconcile_identity(&alias, identity, Some("B".into()))
            .unwrap();
        assert!(
            accounts.get(&alias).unwrap().incarnation > original,
            "{provider}/{id}"
        );
    }
}

#[test]
fn replacement_keeps_only_a_proven_same_account_incarnation() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let alias = CredentialAlias::new("synthetic-a");
    let mut row = descriptor("synthetic-a", "openai-oauth", CredentialStatus::Ok, true);
    row.auth_method = AuthMethod::OAuth;
    row.account_identity = Some(AccountIdentity {
        subject_hash: None,
        email: Some("a@example.test".into()),
        display_name: None,
        account_id: Some("workspace-a".into()),
        plan: None,
        issuer: Some("fake-issuer".into()),
        captured_at: 1,
        verified: false,
    });
    accounts.add(row.clone()).unwrap();
    let first = accounts.get(&alias).unwrap().incarnation;
    row.account_identity.as_mut().unwrap().captured_at = 2;
    accounts.replace(row.clone()).unwrap();
    assert_eq!(accounts.get(&alias).unwrap().incarnation, first);
    row.account_identity.as_mut().unwrap().email = Some("b@example.test".into());
    accounts.replace(row.clone()).unwrap();
    let second = accounts.get(&alias).unwrap().incarnation;
    assert!(second > first, "changed user in one workspace must mint");
    row.account_identity.as_mut().unwrap().account_id = Some("workspace-b".into());
    accounts.replace(row).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > second);
}

#[test]
fn verified_workspace_without_user_or_email_does_not_prove_continuity() {
    let directory = tempfile::tempdir().unwrap();
    let mut accounts = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    let alias = CredentialAlias::new("workspace-only");
    let mut row = descriptor("workspace-only", "openai-oauth", CredentialStatus::Ok, true);
    row.auth_method = AuthMethod::OAuth;
    row.account_identity = Some(AccountIdentity {
        subject_hash: None,
        email: None,
        display_name: None,
        account_id: Some("shared-workspace".into()),
        plan: None,
        issuer: Some("fake-issuer".into()),
        captured_at: 1,
        verified: true,
    });
    accounts.add(row.clone()).unwrap();
    let first = accounts.get(&alias).unwrap().incarnation;
    row.account_identity.as_mut().unwrap().captured_at = 2;
    accounts.replace(row).unwrap();
    assert!(accounts.get(&alias).unwrap().incarnation > first);
}

#[test]
fn interactive_replacement_selects_the_account_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = AccountStore::new(JsonFileStore::new(directory.path())).unwrap();
    store
        .add(descriptor("old", "acme", CredentialStatus::Ok, true))
        .unwrap();
    store
        .add(descriptor("fresh", "acme", CredentialStatus::Ok, false))
        .unwrap();

    let mut replacement = descriptor("fresh", "acme", CredentialStatus::Ok, false);
    replacement.identity = "signed-in-again@example.test".to_owned();
    store.replace_and_select(replacement).unwrap();

    assert_eq!(
        store
            .active_for_provider("acme")
            .map(|descriptor| descriptor.alias.as_str()),
        Some("fresh")
    );
    assert!(!store.get(&CredentialAlias::new("old")).unwrap().active);
    assert_eq!(
        store.get(&CredentialAlias::new("fresh")).unwrap().identity,
        "signed-in-again@example.test"
    );
}
