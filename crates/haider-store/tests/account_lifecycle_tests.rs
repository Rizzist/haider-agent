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
