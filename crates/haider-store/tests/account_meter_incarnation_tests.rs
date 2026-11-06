#![allow(clippy::expect_used)]

use haider_protocol::credential::{AuthMethod, CredentialDescriptor, CredentialStatus};
use haider_protocol::ids::CredentialAlias;
use haider_store::{AccountAddReceiptResponse, LoginReceiptFailure, LoginReceiptResponse, Store};

fn descriptor() -> CredentialDescriptor {
    CredentialDescriptor {
        credential_digest: None,
        incarnation: 0,
        alias: CredentialAlias::new("same-alias"),
        provider: "synthetic".into(),
        base_url: None,
        auth_method: AuthMethod::OAuth,
        identity: "same display".into(),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        created_at_ms: None,
    }
}

fn pending_intake(method: &str, alias_field: &str) {
    let root = tempfile::tempdir().expect("profile");
    let store = Store::open(root.path()).expect("store");
    let account = descriptor();
    let legacy = store
        .account_meter_incarnation(&account.alias)
        .expect("legacy")
        .expect("stable legacy");
    assert!(legacy.revision.is_none());
    let request =
        serde_json::json!({alias_field: account.alias, "provider": account.provider}).to_string();
    if method == "login" {
        store
            .login_claim_receipt("new", "new", &request)
            .expect("claim login");
    } else {
        store
            .account_add_claim_receipt("new", "new", &request)
            .expect("claim OAuth");
    }
    assert!(
        store
            .account_meter_incarnation(&account.alias)
            .expect("pending")
            .is_none()
    );
    assert!(
        store
            .account_meter_incarnation(&CredentialAlias::new("other-alias"))
            .expect("other")
            .is_some()
    );
    // Reservation survives a daemon restart, including a revisionless legacy alias.
    drop(store);
    let store = Store::open(root.path()).expect("restart");
    assert!(
        store
            .account_meter_incarnation(&account.alias)
            .expect("pending after restart")
            .is_none()
    );
    let revision = if method == "login" {
        store
            .finalize_login_receipt(
                "new",
                &LoginReceiptResponse {
                    descriptor: account.clone(),
                },
            )
            .expect("finalize login")
    } else {
        store
            .finalize_account_add_receipt(
                "new",
                &AccountAddReceiptResponse {
                    descriptor: account.clone(),
                },
            )
            .expect("finalize OAuth")
    };
    let completed = store
        .account_meter_incarnation(&account.alias)
        .expect("completed")
        .expect("stable");
    assert_eq!(completed.revision, Some(revision));
}

#[test]
fn intake_meter_fences_api_login_and_restart() {
    pending_intake("login", "physical_alias");
}

#[test]
fn intake_meter_fences_oauth_add_and_restart() {
    pending_intake("add", "physical_alias");
}

#[test]
fn intake_meter_fences_legacy_import_and_restart() {
    pending_intake("import", "alias");
}

#[test]
fn intake_meter_fences_confirmed_device_import_and_restart() {
    pending_intake("device", "alias");
}

#[test]
fn intake_meter_rejected_login_retains_previous_incarnation() {
    let root = tempfile::tempdir().expect("profile");
    let store = Store::open(root.path()).expect("store");
    let account = descriptor();
    let request = serde_json::json!({"physical_alias": account.alias}).to_string();
    store
        .login_claim_receipt("original", "original", &request)
        .expect("claim");
    let revision = store
        .finalize_login_receipt(
            "original",
            &LoginReceiptResponse {
                descriptor: account.clone(),
            },
        )
        .expect("original");
    store
        .login_claim_receipt("rejected", "rejected", &request)
        .expect("claim rejected");
    assert!(
        store
            .account_meter_incarnation(&account.alias)
            .expect("pending")
            .is_none()
    );
    store
        .fail_login_receipt(
            "rejected",
            &LoginReceiptFailure {
                code: "UNAUTHORIZED".into(),
                message: "synthetic rejection".into(),
            },
        )
        .expect("reject");
    let current = store
        .account_meter_incarnation(&account.alias)
        .expect("current")
        .expect("stable");
    assert_eq!(current.revision, Some(revision));
    store
        .login_claim_receipt("original", "original", &request)
        .expect("replay");
    assert_eq!(
        store
            .account_meter_incarnation(&CredentialAlias::new("same-alias"))
            .expect("replay identity")
            .expect("stable")
            .revision,
        Some(revision)
    );
}
