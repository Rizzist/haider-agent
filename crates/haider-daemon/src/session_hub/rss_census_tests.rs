#![allow(clippy::expect_used)]

use super::session_hub_private_tests::{accept_command, create_command};
use super::*;
use crate::worker::worker_rss_census_tests::seed_caches;
use serde_json::{Value, json};

thread_local! {
    static DETACH: std::cell::Cell<Option<(SessionHub, AttachmentId)>> = const { std::cell::Cell::new(None) };
}

pub(super) fn after_attachment_read() {
    if let Some((hub, id)) = DETACH.take() {
        assert!(hub.take_attachment(&id, None).expect("detach").is_some());
    }
}

fn attach(hub: &SessionHub, session: &SessionId, id: &AttachmentId) {
    hub.inner.attachments.lock().expect("owners").insert(
        id.clone(),
        AttachmentOwner {
            connection_id: "connection".into(),
            session_id: session.clone(),
            mode: AttachMode::Control,
            actor: SessionActorHandle {
                commands: mpsc::channel(1).0,
                closing: Arc::default(),
            },
            cancel: watch::channel(false).0,
        },
    );
}

#[tokio::test]
async fn rss_census_counts_across_a_detach() {
    let root = tempfile::tempdir().expect("store root");
    let (_store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
    let session = SessionId::new("observed");
    let id = AttachmentId::new("test");
    attach(&hub, &session, &id);
    assert_eq!(hub.attachment_counts(&session), (1, 1));
    assert_eq!(hub.attachment_counts(&SessionId::new("other")), (0, 1));
    // Detach synchronously at unlock, before a second read could observe zero.
    DETACH.set(Some((hub.clone(), id)));
    assert_eq!(hub.attachment_counts(&session), (1, 1));
    assert!(DETACH.take().is_none());
    assert_eq!(hub.attachment_counts(&session), (0, 0));
}

#[tokio::test]
async fn disabled_trace_skips_the_caches() {
    if std::env::var_os("HAIDER_TEST_CENSUS_CHILD").is_some() {
        let root = tempfile::tempdir().expect("store root");
        let (_store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
        let id = SessionId::new("off");
        for phase in ["idle", "compacted", "released"] {
            crate::worker::worker_rss_census_tests::assert_skips_setup(
                &hub.inner.turn_setup_reductions,
                hub.trace_retention_snapshot(&id, 1, phase),
            )
            .await;
        }
        eprintln!("checked disabled trace");
        return;
    }
    let stderr = run_isolated("disabled_trace_skips_the_caches", false);
    assert!(stderr.contains("checked disabled trace"));
    assert!(!stderr.contains("haider_retention "));
}

fn run_isolated(test: &str, trace: bool) -> String {
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"));
    child
        .args([
            "--exact",
            &format!("session_hub::rss_census_tests::{test}"),
            "--nocapture",
        ])
        .env("HAIDER_TEST_CENSUS_CHILD", "1")
        .env_remove("HAIDER_DAEMON_RETENTION_TRACE");
    if trace {
        child.env("HAIDER_DAEMON_RETENTION_TRACE", "1");
    }
    let output = child.output().expect("child");
    let stderr = String::from_utf8(output.stderr).expect("stderr");
    assert!(output.status.success(), "{stderr}");
    stderr
}

// Isolate the process-wide trace switch and pack cache. Parse stderr from the
// actual wrapper so missing fields, a disabled emitter and extra output fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emitted_record() {
    if std::env::var_os("HAIDER_TEST_CENSUS_CHILD").is_some() {
        let root = tempfile::tempdir().expect("store root");
        let (store, hub) = open_retention_test_hub(root.path()).await.expect("hub");
        for name in ["one", "two"] {
            let session = SessionId::new(name);
            attach(
                &hub,
                &session,
                &AttachmentId::new(format!("private-attachment-{name}")),
            );
            let run = RunId::new(format!("private-run-{name}"));
            hub.create_session(create_command(&session, name))
                .await
                .expect("create");
            let mut command = accept_command(&session, &run, store.worker_generation(), name);
            command.text = format!("private-message-{name}");
            hub.accept_turn(command).await.expect("accept");
            let lease = hub.acquire_worker_lease(session).await.expect("lease");
            lease
                .compile_prompt_projection(None, None, &run)
                .await
                .expect("prompt");
        }
        let sizes = seed_caches(
            &hub.inner.turn_setup_reductions,
            &hub.inner.warm_journal_projections,
        )
        .await;
        eprintln!("expected {sizes}");
        let session = SessionId::new("one");
        let (_, _, bytes, runs, session_bytes) =
            hub.inner.observe_digests.retention_stats(&session);
        eprintln!("observe {}", json!([bytes, runs, session_bytes]));
        hub.trace_retention_snapshot(
            &session,
            store.latest_seq(&session).await.expect("head"),
            "idle",
        )
        .await;
        hub.shutdown().await.expect("shutdown");
        store.close().await.expect("close");
        return;
    }
    let stderr = run_isolated("emitted_record", true);
    let read = |prefix| {
        let matches: Vec<_> = stderr
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .collect();
        assert_eq!(matches.len(), 1, "{stderr}");
        serde_json::from_str::<Value>(matches[0]).expect("one JSON object")
    };
    let record = read("haider_retention ");
    eprintln!("sample {record}");
    let sizes = read("expected ");
    assert!(!record.to_string().contains("private-"));
    let census = &record["rss_census"];
    assert_eq!(census["tokio_worker_threads_configured"], 2);
    assert_eq!(record["phase"], "idle");
    assert_eq!(record["session_id"], "one");
    assert!(record["head_seq"].as_u64().expect("head") > 0);
    let observe = read("observe ");
    assert_eq!(record["observe_ready"], 2);
    assert_eq!(record["observe_building"], 0);
    assert_eq!(record["observe_bytes"], observe[0]);
    assert_eq!(record["observe_session_runs"], observe[1]);
    assert_eq!(record["observe_session_bytes"], observe[2]);
    assert!(
        observe[0].as_u64().expect("ready bytes") > observe[2].as_u64().expect("session bytes")
    );
    assert!(observe[2].as_u64().expect("session bytes") > 0);
    assert_eq!(record["attachments"], 1);
    assert_eq!(census["attachments_total_count"], 2);
    assert_eq!(
        census["attachments_owner_struct_bytes_estimate"],
        size_of::<AttachmentOwner>()
    );
    assert_eq!(
        census["attachments_total_owner_struct_bytes_estimate"],
        2 * size_of::<AttachmentOwner>()
    );
    for field in [
        "quota_wait_and_partial_reply_bytes",
        "run_provider_selection_fold_bytes",
        "usage_meter_cache_and_flight_bytes",
        "account_lifecycle_and_catalog_cache_bytes",
        "delivery_queue_and_deferred_reply_bytes",
        "tool_registry_discovery_definition_bytes",
        "tokio_blocking_threads_observed",
        "stack_committed_bytes_from_regions",
    ] {
        assert_eq!(census.get(field), Some(&Value::Null), "{field}");
    }
    let zone = &census["allocator_default_zone"];
    if cfg!(target_os = "macos") {
        assert!(census["sqlite_memory_used_bytes"].is_u64());
        assert_eq!(zone["zone"], "default");
        assert_eq!(zone["other_zones_included"], false);
        for field in [
            "blocks_in_use",
            "size_in_use_bytes",
            "max_size_in_use_bytes",
            "size_allocated_bytes",
        ] {
            assert!(zone[field].is_u64(), "{field}");
        }
    } else {
        assert_eq!(census.get("sqlite_memory_used_bytes"), Some(&Value::Null));
        assert!(zone["unavailable"].is_string());
    }
    let pack = &census["tool_pack_detail"];
    assert_eq!(pack["entries"], 1);
    assert_eq!(pack["nested_catalog_allocations_included"], false);
    assert!(pack["estimate_notice"].is_string());
    for (field, bytes) in sizes.as_object().expect("sizes") {
        if field.ends_with("estimate") || field.ends_with("additive") {
            assert!(bytes.as_u64().expect("bytes") > 0);
            assert_eq!(pack[field], *bytes, "{field}");
        }
    }
    assert_eq!(record["turn_setup_entries"], 3);
    for (field, unit, first) in [
        ("turn_setup_detail", "setup", 2),
        ("warm_projection_detail", "warm", 1),
    ] {
        let bytes = sizes[unit].as_u64().expect("struct size");
        assert_eq!(
            census[field],
            json!({
                "entries": first + 1,
                "entry_struct_bytes_lower_bound": (first + 1) * bytes,
                "nested_allocations_included": false,
                "per_session": [
                    {"session_id": "one", "entries": first, "entry_struct_bytes_lower_bound": first * bytes},
                    {"session_id": "two", "entries": 1, "entry_struct_bytes_lower_bound": bytes}
                ]
            })
        );
    }
    let prompt = &record["prompt"];
    let detail = &census["prompt_detail"];
    assert!(
        detail["estimate_notice"]
            .as_str()
            .expect("notice")
            .contains("policy charge")
    );
    assert_eq!(prompt["sessions"], 2);
    assert_eq!(detail["sessions"], 2);
    for field in [
        "envelopes",
        "exact_projections",
        "append_prefixes",
        "journal_index_entries",
        "tree_entries",
    ] {
        assert!(prompt[field].is_u64(), "{field}");
    }
    let rows = detail["per_session"].as_array().expect("sessions");
    assert_eq!(rows.len(), 2);
    for name in ["one", "two"] {
        let row = rows
            .iter()
            .find(|row| row["session_id"] == name)
            .expect("row");
        assert_eq!(row["head_seq"], record["head_seq"]);
        assert_eq!(row["bodies_evicted"], false);
        assert_eq!(row["active_reply_arenas"], 0);
        assert_eq!(row["completed_reply_arenas"], 0);
    }
    for row in rows.iter().chain([detail]) {
        assert_eq!(row.get("retained_reply_text_bytes"), Some(&Value::Null));
        for key in [
            "envelope_policy_charge_bytes",
            "projection_policy_charge_bytes",
            "index_slots_bytes_lower_bound",
            "node_spine_bytes_estimate",
        ] {
            assert!(row[key].is_u64(), "{key}");
        }
    }
    for key in [
        "envelope_policy_charge_bytes",
        "projection_policy_charge_bytes",
    ] {
        assert_eq!(prompt[key], detail[key]);
        assert_eq!(
            prompt[key].as_u64().expect("charge"),
            rows.iter()
                .map(|row| row[key].as_u64().expect("charge"))
                .sum::<u64>()
        );
    }
    assert_eq!(
        prompt["body_policy_charge_bytes"],
        prompt["envelope_policy_charge_bytes"]
            .as_u64()
            .expect("envelope")
            + prompt["projection_policy_charge_bytes"]
                .as_u64()
                .expect("projection")
    );
}

// The value returned by a repeated getenv is normally identical. Pin the
// read sites without mutating a multithreaded process's environment.
#[test]
fn switches_are_startup_only() {
    let core = include_str!("../../../haider-core/src/prompt_history.rs");
    let hub = include_str!("mod.rs");
    for (source, switch, constructor) in [
        (
            core,
            "HAIDER_RSS_CENSUS_PROMPT_CAP",
            "impl Default for PromptSessionLimit",
        ),
        (
            hub,
            "HAIDER_RSS_CENSUS_IDLE_EVICT",
            "let inner = Arc::new(HubInner {",
        ),
    ] {
        assert_eq!(source.matches(switch).count(), 1, "{switch}");
        let start = source.split_once(constructor).expect("constructor").1;
        assert!(
            start
                .split("\n    }")
                .next()
                .expect("body")
                .contains(switch)
        );
    }
    for (source, function) in [
        (core, "async fn install("),
        (hub, "async fn release_idle_derived_state("),
    ] {
        let body = source
            .split_once(function)
            .expect("function")
            .1
            .split("\n    }")
            .next()
            .expect("body");
        assert!(!body.contains("env::") && !body.contains("PromptSessionLimit::default"));
    }
    let trace = hub
        .split_once("async fn trace_retention_snapshot(")
        .expect("wrapper")
        .1;
    let before = trace.split_once("return;").expect("disabled return").0;
    assert!(
        before
            .split_once('{')
            .expect("body")
            .1
            .trim_start()
            .starts_with("if !retention_trace_enabled() {")
    );
    assert!(hub.contains("retention_trace_enabled();\n        let inner = Arc::new(HubInner"));
}

// Serialized output alone cannot establish which side of an unlock did
// the formatting, grouping or deduplication.
#[test]
fn census_formatting_follows_unlock() {
    let core = include_str!("../../../haider-core/src/prompt_history.rs");
    let worker = include_str!("../worker.rs");
    for (source, function, guard) in [
        (core, "fn rss_census_retention(", "sessions"),
        (worker, "fn rss_census_stats(", "entries"),
        (worker, "async fn rss_census_stats(", "entries"),
        (worker, "fn tool_pack_rss_census_stats_for(", "cache"),
    ] {
        let body = source.split_once(function).expect("function").1;
        let (held, _) = body
            .split_once(&format!("drop({guard});"))
            .expect("release guard");
        for operation in [
            "json!",
            "to_string(",
            "format!",
            "BTreeMap",
            "census_entries::<",
            "sort_unstable",
            "dedup",
        ] {
            assert!(
                !held.contains(operation),
                "{operation} before unlock in {function}"
            );
        }
    }
}

#[test]
fn unavailable_metrics_never_use_sentinels() {
    assert_eq!(rss_census_workers(), None);
    // Also guard the non-Darwin branch in the Mac-only development loop.
    let fallback = include_str!("mod.rs")
        .rsplit_once("fn rss_census_sqlite_memory_used()")
        .expect("SQLite fallback")
        .1;
    assert_eq!(
        fallback
            .split_once('{')
            .expect("body")
            .1
            .split('}')
            .next()
            .expect("return")
            .trim(),
        "None"
    );
}
