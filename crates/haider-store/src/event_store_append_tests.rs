#![allow(clippy::expect_used)]

use super::*;

fn raw_with_payload(payload: serde_json::Value) -> RawEnvelope {
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new("append-decode-error"),
        seq: 0,
        session_id: SessionId::new("append-decode-errors"),
        branch_id: None,
        run_id: Some(RunId::new("append-decode-errors-run")),
        agent_id: None,
        device_id: DeviceId::new("append-decode-errors-device"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: payload.into(),
    }
}

fn checkpoint_cache_round_trip(store: &Store, event: &RawEnvelope, value: u8) {
    let checkpoint = SessionProjectionCheckpoint {
        session_id: event.session_id.clone(),
        projection: "provider-selection-v1".into(),
        timeline_key: "session".into(),
        through_seq: event.seq,
        boundary_event_id: event.event_id.clone(),
        payload: vec![value, 0, 255],
    };
    store
        .put_session_projection_checkpoint(&checkpoint)
        .expect("write checkpoint");
    let read = store
        .session_projection_checkpoint(&event.session_id, &checkpoint.projection, "session")
        .expect("read checkpoint")
        .expect("checkpoint exists");
    assert_eq!(read.payload, checkpoint.payload, "fresh session bindings");
    let page = store
        .read_reducer_page_with_boundary(
            &event.session_id,
            ReducerPageCursor::fenced(i64::MAX as u64, event.seq),
            1,
            1,
            &["run_state"],
        )
        .expect("metadata-only fence");
    assert!(page.envelopes.is_empty());
    assert!(page.confirms_fence(event.seq, &event.event_id, 0));
    assert!(
        run_output_history::automatic_run_switches(
            &store.connection().expect("connection"),
            &event.session_id,
        )
        .expect("legacy automatic receipts")
        .is_empty()
    );
    assert!(
        run_output_history::automatic_run_switches_after(
            &store.connection().expect("connection"),
            &event.session_id,
            event.seq,
        )
        .expect("automatic receipt suffix")
        .is_empty()
    );
}

/// Using an uncached query/execute on any path must fail its actual SQLite
/// VM run counter. Alternating sessions checks bindings independently; an
/// invalid boundary and schema reprepare must preserve the stored result.
#[test]
fn selection_checkpoint_and_fence_statements_reuse_sqlite_vms() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = Store::open(root.path()).expect("store opens");
    assert_eq!(PREPARED_STATEMENT_CACHE_CAPACITY, 64);
    let events = (0..2)
        .map(|index| {
            let mut event = raw_with_payload(serde_json::json!({"type": "future_selection_cache"}));
            event.session_id = SessionId::new(format!("selection-cache-{index}"));
            event.event_id = EventId::new(format!("selection-cache-event-{index}"));
            store
                .append(std::slice::from_mut(&mut event))
                .expect("seed journal");
            event
        })
        .collect::<Vec<_>>();
    store
        .connection()
        .expect("connection")
        .flush_prepared_statement_cache();
    for value in 0..100 {
        for (offset, event) in [0_u8, 100].into_iter().zip(&events) {
            checkpoint_cache_round_trip(&store, event, value + offset);
        }
    }
    {
        let connection = store.connection().expect("connection");
        for (name, sql) in [
            ("checkpoint read", READ_SESSION_PROJECTION_CHECKPOINT_SQL),
            ("checkpoint write", WRITE_SESSION_PROJECTION_CHECKPOINT_SQL),
            ("checkpoint event", PROJECTION_CHECKPOINT_EVENT_SQL),
            ("session existence", REQUIRE_SESSION_SQL),
            ("journal head", JOURNAL_BOUNDARY_SQL),
            ("journal generation", JOURNAL_MUTATION_GENERATION_SQL),
            ("journal fence", JOURNAL_REVISION_SQL),
            (
                "automatic receipts",
                run_output_history::AUTOMATIC_SWITCHES_ALL_SQL,
            ),
            (
                "automatic suffix",
                run_output_history::AUTOMATIC_SWITCHES_AFTER_SQL,
            ),
        ] {
            let statement = connection.prepare_cached(sql).expect("retrieve hot VM");
            let runs = statement.get_status(rusqlite::StatementStatus::Run);
            eprintln!("selection metadata statement {name}: runs={runs}");
            assert!(runs >= 200, "{name} must reuse its SQLite VM");
        }
    }
    let invalid = SessionProjectionCheckpoint {
        session_id: events[0].session_id.clone(),
        projection: "provider-selection-v1".into(),
        timeline_key: "session".into(),
        through_seq: events[0].seq,
        boundary_event_id: EventId::new("wrong-boundary"),
        payload: vec![1],
    };
    assert_eq!(
        store
            .put_session_projection_checkpoint(&invalid)
            .expect_err("reject wrong boundary")
            .code,
        ErrorCode::InvalidArgument
    );
    store
        .connection()
        .expect("connection")
        .execute_batch(
            "CREATE INDEX metadata_cache_reprepare ON session_projection_checkpoints(projection)",
        )
        .expect("schema reprepare");
    checkpoint_cache_round_trip(&store, &events[0], 101);
    checkpoint_cache_round_trip(&store, &events[1], 102);
}

fn assert_event_write_vm_reused(name: &str, sql: &str) {
    let root = tempfile::tempdir().expect("temp profile");
    let store = Store::open(root.path()).expect("store opens");
    store
        .connection()
        .expect("connection")
        .flush_prepared_statement_cache();
    for index in 0..3 {
        let mut envelope = raw_with_payload(serde_json::json!({
            "type": "future_event_write_cache_probe",
            "text": format!("unknown payload {index}: \u{0} اتصال"),
        }));
        envelope.event_id = EventId::new(format!("event-write-cache-{index}"));
        store.append(&mut [envelope]).expect("append probe");
    }
    let connection = store.connection().expect("connection");
    let statement = connection.prepare_cached(sql).expect("retrieve hot VM");
    assert!(
        statement.get_status(rusqlite::StatementStatus::Run) >= 3,
        "{name} must reuse its SQLite VM across journal commits"
    );
}

// MUTATION CHECK: use `execute`/`query_row` instead of `prepare_cached` on
// each hot statement. The matching actual SQLite VM run count becomes zero:
// repeated journal writes prepared and discarded another VM.
#[test]
fn event_write_journal_insert_reuses_sqlite_vm() {
    assert_event_write_vm_reused("journal insert", INSERT_ENCODED_EVENT_SQL);
}

#[test]
fn event_write_scope_insert_reuses_sqlite_vm() {
    assert_event_write_vm_reused("scope insert", INSERT_EVENT_SCOPE_SQL);
}

#[test]
fn event_write_scope_ready_mark_reuses_sqlite_vm() {
    assert_event_write_vm_reused("scope readiness write", MARK_EVENT_SCOPES_READY_SQL);
}

#[test]
fn event_write_empty_scope_backfill_ready_mark_reuses_sqlite_vm() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = Store::open(root.path()).expect("store opens");
    let connection = store.connection().expect("connection");
    let events: i64 = connection
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .expect("empty journal count");
    assert_eq!(
        events, 0,
        "backfill fixture must not reach per-row scope writes"
    );
    connection.flush_prepared_statement_cache();
    for _ in 0..3 {
        connection
            .execute("DELETE FROM event_scopes_ready", [])
            .expect("invalidate readiness");
        backfill_event_scopes(&connection).expect("empty scope backfill");
    }
    let statement = connection
        .prepare_cached(MARK_EVENT_SCOPES_READY_SQL)
        .expect("retrieve backfill completion VM");
    assert!(
        statement.get_status(rusqlite::StatementStatus::Run) >= 3,
        "empty scope backfill completion must reuse its SQLite VM"
    );
}

#[test]
fn event_write_scope_ready_read_reuses_sqlite_vm() {
    assert_event_write_vm_reused("scope readiness read", EVENT_SCOPES_READY_SQL);
}

#[test]
fn event_write_cache_keeps_rollback_and_unknown_payload_bytes() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = Store::open(root.path()).expect("store opens");
    let mut first = raw_with_payload(serde_json::json!({
        "type": "future_cached_write",
        "nested": { "text": "\u{0} اتصال", "numbers": [1, 2, 3] },
    }));
    store
        .append(std::slice::from_mut(&mut first))
        .expect("first write");
    let mut rolled_back = first.clone();
    assert!(
        store
            .append(std::slice::from_mut(&mut rolled_back))
            .is_err()
    );
    assert_eq!(store.latest_seq(&first.session_id).expect("head"), 1);

    let mut second = first.clone();
    second.event_id = EventId::new("cached-write-after-rollback");
    second.payload =
        serde_json::json!({"type": "another_future_cached_write", "text": "next"}).into();
    store
        .append(std::slice::from_mut(&mut second))
        .expect("write after rollback");
    assert_eq!(second.seq, 2);
    assert_eq!(
        store.read(&first.session_id, 0, 10).expect("durable rows"),
        vec![first, second]
    );
}

/// MUTATION CHECK: turn the workflow kind gate into fail-open handling or
/// remap its borrowed decode failure. Reserved malformed graph facts must keep
/// the store-corruption code used before append decode coalescing.
#[test]
fn malformed_workflow_payload_keeps_store_corrupt_code() {
    let error = workflow_graph_journal_event(&serde_json::json!({
        "type": "workflow_graph_started"
    }))
    .expect_err("reserved malformed workflow payload is rejected");
    assert_eq!(error.code, ErrorCode::StoreCorrupt);
    assert!(
        error
            .message
            .starts_with("malformed workflow activation journal event:")
    );
}

/// MUTATION CHECK: make the cheap queue kind gate skip its typed decode or
/// remap the failure. The producer-facing invalid-argument code is part of the
/// append contract and differs intentionally from workflow corruption.
#[test]
fn malformed_queue_payload_keeps_invalid_argument_code() {
    let mut envelope = raw_with_payload(serde_json::json!({"type": "queue_changed"}));
    let error =
        stamp_queue_delta(&mut envelope).expect_err("reserved malformed queue payload is rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert!(
        error
            .message
            .starts_with("invalid reserved queue_changed payload:")
    );
}

/// MUTATION CHECK: replace the hook-outbox workflow decode with only a kind
/// gate. The later malformed queue fact then wins, changing the batch's
/// historical StoreCorrupt result to InvalidArgument.
#[test]
fn malformed_workflow_precedes_later_malformed_queue_in_append() {
    let root = tempfile::tempdir().expect("temp profile");
    let store = Store::open(root.path()).expect("store opens");
    let workflow = raw_with_payload(serde_json::json!({
        "type": "workflow_graph_started"
    }));
    let mut queue = raw_with_payload(serde_json::json!({"type": "queue_changed"}));
    queue.event_id = EventId::new("append-decode-error-queue");
    let mut envelopes = [workflow, queue];

    let error = store
        .append(&mut envelopes)
        .expect_err("malformed workflow batch is rejected");

    assert_eq!(error.code, ErrorCode::StoreCorrupt);
    assert_eq!(store.latest_seq(&envelopes[0].session_id).expect("head"), 0);
}

/// MUTATION CHECK: allow an undersized capacity estimate to proceed or map it
/// to a new ad-hoc code. Fork preflight must reuse the existing typed
/// `store_full` contract before the copy transaction can publish anything.
#[test]
fn fork_capacity_preflight_is_typed_store_full() {
    let error = ensure_session_fork_storage_available(1_001, 1_000)
        .expect_err("insufficient capacity must fail the fork preflight");
    assert_eq!(error.code, ErrorCode::StoreFull);
    assert!(error.retryable);
    assert!(error.message.contains("journal and Pipe growth"));
    ensure_session_fork_storage_available(1_000, 1_000)
        .expect("an exact-capacity estimate is admissible");
}

/// MUTATION CHECK: let a later effect-unknown state replace the blocking menu
/// that the live reducer acts on first, or classify its resulting cancellation
/// as ordinary cancellation. Either mutation changes the established live
/// terminal bytes.
#[test]
fn first_blocking_cause_survives_later_effect_and_cancelled_terminal() {
    let mut facts = DurableHeadlessRunFacts {
        configured: true,
        request_deadline_unix_ms: Some(20),
        ..DurableHeadlessRunFacts::default()
    };
    record_headless_menu(
        &mut facts,
        &Menu {
            id: MenuId::new("question"),
            kind: MenuKind::Question,
            title: "Need input".into(),
            body: Vec::new(),
            options: Vec::new(),
            blocking: true,
            scope: haider_protocol::menu::MenuScope::Session,
            origin: "test".into(),
            ttl_ms: None,
            timeout_option: None,
        },
    );
    record_headless_run_state(&mut facts, &RunState::EffectOutcomeUnknown, 5);
    record_headless_run_state(&mut facts, &RunState::Cancelling, 10);

    assert_eq!(facts.blocking_error_code, Some("input_required"));
    assert_eq!(facts.cancellation_intent_at_ms, Some(10));
    assert_eq!(
        durable_run_terminal_v1(
            RunState::Cancelled,
            None,
            false,
            false,
            facts.blocking_error_code,
        ),
        Some(haider_protocol::headless::DurableRunTerminalV1 {
            terminal_kind: "failure",
            error_code: Some("input_required"),
        })
    );
}

/// MUTATION CHECK: ignore the permission menu's enumerated choices or its
/// durable close. The live client would report a typed blocker that the
/// journal writer failed to retain.
#[test]
fn permission_blocker_codes_mirror_the_headless_reducer() {
    let mut unavailable = DurableHeadlessRunFacts {
        configured: true,
        ..DurableHeadlessRunFacts::default()
    };
    let mut permission = Menu {
        id: MenuId::new("permission"),
        kind: MenuKind::Permission {
            effect_summary: "write".into(),
            file_review: None,
        },
        title: "Permission".into(),
        body: Vec::new(),
        options: Vec::new(),
        blocking: true,
        scope: haider_protocol::menu::MenuScope::Session,
        origin: "test".into(),
        ttl_ms: None,
        timeout_option: None,
    };
    record_headless_menu(&mut unavailable, &permission);
    assert_eq!(
        unavailable.blocking_error_code,
        Some("permission_allow_unavailable")
    );

    let mut conflict = DurableHeadlessRunFacts {
        configured: true,
        ..DurableHeadlessRunFacts::default()
    };
    permission.options.push(haider_protocol::menu::MenuOption {
        key: "allow_once".into(),
        label: "Allow".into(),
        detail: None,
        decision: Some(DecisionKind::AllowOnce),
    });
    permission.options.push(haider_protocol::menu::MenuOption {
        key: "reject_once".into(),
        label: "Reject".into(),
        detail: None,
        decision: Some(DecisionKind::RejectOnce),
    });
    record_headless_menu(&mut conflict, &permission);
    record_headless_menu_closed(&mut conflict, &permission.id);
    assert_eq!(
        conflict.blocking_error_code,
        Some("permission_resolution_conflict")
    );
}

/// MUTATION CHECK: infer timeout from terminal commit time. A user interrupt
/// durably requested before the configured deadline may settle afterward and
/// must remain cancellation; a cancellation intent at/after the deadline is
/// the durable timeout discriminator.
#[test]
fn cancellation_intent_time_preserves_interrupt_timeout_precedence() {
    let before = DurableHeadlessRunFacts {
        configured: true,
        request_deadline_unix_ms: Some(20),
        cancellation_intent_at_ms: Some(19),
        ..DurableHeadlessRunFacts::default()
    };
    assert!(!headless_deadline_won(&before));

    let after = DurableHeadlessRunFacts {
        cancellation_intent_at_ms: Some(20),
        ..before.clone()
    };
    assert!(headless_deadline_won(&after));

    let blocked = DurableHeadlessRunFacts {
        blocking_error_code: Some("input_required"),
        ..after
    };
    assert!(!headless_deadline_won(&blocked));
}

#[test]
fn account_catalog_update_pending_survives_reopen_and_failed_catalog_writes() {
    let root = tempfile::tempdir().expect("profile");
    let store = Store::open(root.path()).expect("open");
    store
        .put_provider_models("account-b", "[]", Some("old"), 1)
        .expect("old catalog");
    store
        .set_account_catalog_update_pending("exact-b", true)
        .expect("commit pending");
    store
        .set_account_catalog_update_pending("exact-b", true)
        .expect("idempotent begin");
    let db = Connection::open(root.path().join("store.sqlite")).expect("database");
    db.execute_batch("CREATE TRIGGER fail_catalog BEFORE UPDATE ON provider_models BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;").expect("write obstacle");
    assert!(
        store
            .put_provider_models("account-b", "[]", Some("new"), 2)
            .is_err()
    );
    drop(store);
    let store = Store::open(root.path()).expect("reopen");
    assert_eq!(
        store.pending_account_catalog_updates().expect("pending"),
        ["exact-b"]
    );
    assert_eq!(
        store
            .provider_models("account-b")
            .expect("read")
            .expect("row")
            .etag
            .as_deref(),
        Some("old")
    );
    store
        .delete_provider_models("account-b")
        .expect("catalog deletion does not retire pending");
    assert_eq!(
        store.pending_account_catalog_updates().expect("pending"),
        ["exact-b"]
    );
    db.execute_batch("CREATE TRIGGER fail_clear BEFORE DELETE ON account_catalog_updates BEGIN SELECT RAISE(ABORT, 'synthetic pending clear failure'); END;").expect("clear obstacle");
    assert!(
        store
            .set_account_catalog_update_pending("exact-b", false)
            .is_err()
    );
    assert_eq!(
        store
            .pending_account_catalog_updates()
            .expect("still pending"),
        ["exact-b"]
    );
    db.execute_batch("DROP TRIGGER fail_clear;")
        .expect("clear obstacle removed");
    store
        .set_account_catalog_update_pending("exact-b", false)
        .expect("complete");
    drop(store);
    let store = Store::open(root.path()).expect("reopen completed");
    assert!(
        store
            .pending_account_catalog_updates()
            .expect("pending")
            .is_empty()
    );
}
