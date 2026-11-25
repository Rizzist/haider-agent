#![cfg(test)]
#![allow(
    clippy::disallowed_methods,
    reason = "Synthetic integration fixtures and fault injection exercise raw account persistence ports."
)]
#![allow(clippy::expect_used)]
//! Catalog and lifecycle fences share one transaction discipline and survive reopen.
use haider_store::Store;

#[test]
fn lifecycle_pending_survives_catalog_completion_and_restart() {
    let dir = tempfile::tempdir().expect("profile");
    {
        let store = Store::open(dir.path()).expect("open");
        store
            .begin_account_lifecycle_change("B")
            .expect("lifecycle");
        assert!(
            store
                .pending_account_catalog_refreshes()
                .expect("refreshes")
                .is_empty()
        );
        store
            .set_account_catalog_update_pending("B", true)
            .expect("catalog");
        assert_eq!(
            store
                .pending_account_catalog_refreshes()
                .expect("refreshes"),
            ["B"]
        );
        store
            .set_account_catalog_update_pending("B", false)
            .expect("completed catalog");
        assert!(
            store
                .pending_account_catalog_refreshes()
                .expect("refreshes")
                .is_empty()
        );
        assert_eq!(
            store.pending_account_catalog_updates().expect("pending"),
            ["B"]
        );
    }
    let store = Store::open(dir.path()).expect("restart");
    assert_eq!(
        store
            .pending_account_lifecycle_changes()
            .expect("lifecycle"),
        [("B".into(), 0)]
    );
    store
        .begin_account_lifecycle_change_with_state("B", Some("account intent"), None)
        .expect("account state");
    let revision = store
        .advance_management_revision()
        .expect("unrelated publication");
    store
        .begin_account_lifecycle_change_with_state("B", None, Some("provider intent"))
        .expect("provider state");
    let states = store
        .pending_account_lifecycle_change_states()
        .expect("states");
    assert_eq!(
        states[0].started_revision, revision,
        "a new attempt needs its own publication"
    );
    assert_eq!(
        states[0].account_state.as_deref(),
        Some("account intent"),
        "provider work preserves the account obligation"
    );
    assert_eq!(states[0].provider_state.as_deref(), Some("provider intent"));
    drop(store);
    let store = Store::open(dir.path()).expect("state restart");
    assert_eq!(
        store
            .pending_account_lifecycle_change_states()
            .expect("durable states"),
        states
    );
    store
        .begin_account_lifecycle_change("B")
        .expect("unproven new attempt");
    let unknown = store
        .pending_account_lifecycle_change_states()
        .expect("unknown state");
    assert!(unknown[0].account_state.is_none() && unknown[0].provider_state.is_none());
    store
        .complete_account_lifecycle_change("B")
        .expect("reconciled");
    assert!(
        store
            .pending_account_catalog_updates()
            .expect("pending")
            .is_empty()
    );
}

#[test]
fn failed_lifecycle_begin_and_clear_are_transactional() {
    let dir = tempfile::tempdir().expect("profile");
    let store = Store::open(dir.path()).expect("open");
    let db = rusqlite::Connection::open(store.database_path()).expect("connection");
    db.execute_batch("CREATE TRIGGER fail_begin BEFORE INSERT ON account_catalog_updates BEGIN SELECT RAISE(ABORT, 'synthetic lifecycle begin failure'); END;").expect("obstacle");
    assert!(store.begin_account_lifecycle_change("B").is_err());
    assert!(
        store
            .pending_account_lifecycle_changes()
            .expect("pending")
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER fail_begin;")
        .expect("remove obstacle");
    store.begin_account_lifecycle_change("B").expect("begin");
    db.execute_batch("CREATE TRIGGER fail_state BEFORE UPDATE OF account_state ON account_catalog_updates BEGIN SELECT RAISE(ABORT, 'synthetic state write failure'); END;").expect("state obstacle");
    assert!(
        store
            .begin_account_lifecycle_change_with_state("B", Some("new intent"), None)
            .is_err()
    );
    assert!(
        store
            .pending_account_lifecycle_change_states()
            .expect("unchanged intent")[0]
            .account_state
            .is_none()
    );
    assert!(
        store
            .begin_account_lifecycle_change_with_state("C", Some("new intent"), None)
            .is_err()
    );
    assert_eq!(
        store
            .pending_account_catalog_updates()
            .expect("atomic begin"),
        ["B"]
    );
    db.execute_batch("DROP TRIGGER fail_state;")
        .expect("remove state obstacle");
    db.execute_batch("CREATE TRIGGER fail_clear BEFORE DELETE ON account_catalog_updates BEGIN SELECT RAISE(ABORT, 'synthetic lifecycle clear failure'); END;").expect("obstacle");
    assert!(store.complete_account_lifecycle_change("B").is_err());
    assert_eq!(
        store
            .pending_account_lifecycle_changes()
            .expect("pending")
            .len(),
        1
    );
}
