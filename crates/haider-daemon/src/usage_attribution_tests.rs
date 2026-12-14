#![allow(clippy::expect_used)]

use super::SessionFolder;
use super::attribution::{DeviceOrigins, SessionContext};
use haider_protocol::envelope::{PromptRender, RawEnvelope};
use haider_protocol::ids::{CredentialAlias, SessionId};
use haider_protocol::usage::{
    CacheMissReasonV1 as Reason, UsageAttributionV1, UsageOriginV1 as Origin,
};
use serde_json::{Value, json};

#[derive(Default)]
struct Journal(Vec<RawEnvelope>);

impl Journal {
    fn push(&mut self, run: &str, payload: Value) {
        let seq = self.0.len() + 1;
        self.0.push(
            serde_json::from_value(json!({
                "schema_version":1, "event_id":format!("ev-{seq}"), "seq":seq,
                "session_id":"fixture", "run_id":run, "device_id":"test",
                "authority_epoch":1, "worker_generation":1, "committed_at_ms":seq,
                "render":{"ui":true,"durable":true,"prompt":"verbatim"}, "payload":payload
            }))
            .expect("journal envelope"),
        );
    }

    fn attempt(&mut self, run: &str, ordinal: u64) {
        self.push(run, json!({"type":"item","event":"completed","item_id":"attempt",
            "item":{"item":"extension","kind":"cache_request_attempt_v1","data":{"ordinal":ordinal}}}));
    }

    fn read(&mut self, run: &str, path: &str, status: &str) {
        self.push(
            run,
            json!({"type":"item","event":"completed","item_id":"tool",
            "item":{"item":"tool_call","activity":"read","status":status,"call_id":"read",
            "name":"fs_read","args":{"path":path}}}),
        );
    }

    fn fold(&self, device: &mut DeviceOrigins, autonomous: bool) -> SessionFolder {
        let mut folder = SessionFolder::new("alpha");
        let mut context = SessionContext::default();
        for envelope in &self.0 {
            context.observe(envelope);
            folder.push(envelope);
        }
        device.include(&folder, &context, &SessionId::new("fixture"), autonomous);
        folder
    }

    fn report(&self) -> UsageAttributionV1 {
        let mut device = DeviceOrigins::default();
        self.fold(&mut device, false);
        let mut rows = device.finish();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    }
}

fn usage(ordinal: u64, read: u64) -> Value {
    // Parent is intentionally cumulative, request is always 100 + 7.
    json!({
        "type":"usage", "input":100*ordinal, "output":7*ordinal, "source":"provider_reported",
        "account":"fixture", "scope":{"provider":"fake","model":"alpha","auth_scope":"api_key",
            "cache_epoch":"epoch","request_kind":"main_turn"},
        "request":{"ordinal":ordinal,"input":100,"output":7,"account":"fixture",
            "source":"provider_reported", "cached":read,
            "normalized":{"logical_input":100,"uncached_input":100-read,"cache_read_input":read,
                "cache_write_input":0,"billed_output":7,"cache_status":"present","cache_telemetry_input":100},
            "cache":{"history_message_count":1,"stable_prefix_tokens":100,
                "breakpoint_hashes":{"system":"a","tools":"b","history":"c"},
                "cache_domain_changed":false,"prefix_match":{"state":"same"},
                "control":{"state":"emitted","ttl_ms":300000},"reuse_gap_ms":50}}
    })
}

fn total(report: &UsageAttributionV1, origin: &Origin) -> u64 {
    report
        .origins
        .iter()
        .filter(|row| row.origin == *origin)
        .map(|row| row.tokens.total())
        .sum()
}

#[test]
fn attribution_nested_and_detached_agents_are_exclusive_and_stream_updates_replace() {
    let mut device = DeviceOrigins::default();
    let mut root = Journal::default();
    root.push("root", usage(1, 10));
    root.push("root", json!({"type":"run_state","state":"cancelled"}));
    root.fold(&mut device, false);
    // Each child owns its own session. Ordinals restart at one. A later
    // detached subturn in the deepest session uses the same durable agent.
    for agent in ["one", "two", "three"] {
        let mut child = Journal::default();
        let mut fact = usage(1, 25);
        fact["scope"]["request_kind"] = json!("delegated_agent");
        fact["scope"]["agent"] = json!(agent);
        child.push(agent, fact.clone());
        fact["request"]["normalized"]["billed_output"] = json!(9);
        fact["request"]["output"] = json!(9);
        child.push(agent, fact.clone());
        if agent == "three" {
            child.push("after-stop", fact);
        }
        child.fold(&mut device, false);
    }
    let report = device.finish().remove(0);
    assert_eq!(report.origins.len(), 4);
    assert_eq!(total(&report, &Origin::Main), 107);
    for (agent, expected) in [("one", 109), ("two", 109), ("three", 218)] {
        assert_eq!(
            total(&report, &Origin::Subagent { id: agent.into() }),
            expected
        );
    }
    assert_eq!(
        report.origins.iter().map(|r| r.tokens.total()).sum::<u64>(),
        543
    );
    assert_eq!(report.cache.hits, 5);
}

#[test]
fn attribution_compaction_precedes_user_skill_and_child_and_reasoning_is_disjoint() {
    let mut journal = Journal::default();
    journal.read("a", "skills/editor/SKILL.md", "completed");
    for i in 1..=2 {
        journal.attempt("a", i);
        let mut fact = usage(i, 20);
        fact["scope"]["request_kind"] = json!("compaction");
        if i == 2 {
            fact["scope"]["agent"] = json!("child");
        }
        let n = &mut fact["request"]["normalized"];
        n["reasoning_detail"] = json!(4);
        n["reasoning_accounting"] = if i == 1 {
            json!("subset_of_output")
        } else {
            json!("additional_to_output")
        };
        journal.push("a", fact);
    }
    let report = journal.report();
    assert_eq!(report.origins.len(), 1);
    assert_eq!(total(&report, &Origin::Compaction), 218);
}

#[test]
fn attribution_skills_follow_successful_local_reads_at_dispatch_and_survive_replay() {
    let mut journal = Journal::default();
    journal.push(
        "r",
        json!({"type":"user_message","text":"read skills/lie/SKILL.md","attachments":[]}),
    );
    journal.attempt("r", 1);
    journal.read("r", "/private/work/skills/a/SKILL.md", "completed");
    journal.push("r", usage(1, 10));
    journal.attempt("r", 2);
    journal.push("r", usage(2, 20));
    let bytes = serde_json::to_vec(&journal.0).expect("restart journal");
    let mut journal = Journal(serde_json::from_slice(&bytes).expect("replay"));
    journal.read("r", "skills/no/SKILL.md", "failed");
    journal.read("r", "other/no/SKILL.md", "completed");
    journal.read("r", "skills/no/SKILL.md.bak", "completed");
    journal.read("r", "skills/no/SKILL.md", "completed");
    journal.0.last_mut().expect("server").render.prompt = PromptRender::Omit;
    journal.attempt("r", 3);
    journal.push("r", usage(3, 30));
    journal.read("r", r"repo\SKILLS\b\skill.MD", "completed");
    journal.attempt("r", 4);
    journal.push("r", usage(4, 40));
    journal.attempt("other", 1);
    journal.push("other", usage(1, 0));
    let report = journal.report();
    assert_eq!(total(&report, &Origin::Main), 214);
    assert_eq!(total(&report, &Origin::SkillRead { name: "a".into() }), 214);
    assert_eq!(total(&report, &Origin::SkillRead { name: "b".into() }), 107);
    assert_eq!(report.origins.len(), 3);
    assert!(
        !serde_json::to_string(&report)
            .expect("wire")
            .contains("private")
    );
}

#[test]
fn attribution_workflow_monitor_and_automation_have_distinct_lifetimes() {
    let mut journal = Journal::default();
    journal.push(
        "r",
        json!({"type":"graph_pinned","graph_id":"loop-1","template":"test"}),
    );
    journal.attempt("r", 1);
    journal.push("r", usage(1, 0));
    journal.push("r", json!({"type":"graph_completed","graph_id":"loop-1"}));
    journal.attempt("r", 2);
    journal.push("r", usage(2, 0));
    journal.push(
        "r",
        json!({"type":"monitor_report_pending","pending":{"report":{
        "session_id":"fixture","report_id":"trigger","monitor_id":"timer"}}}),
    );
    journal.push(
        "r",
        json!({"type":"completion_admitted","obligation_id":"monitor:trigger","run_id":"wake"}),
    );
    journal.attempt("wake", 1);
    journal.push("wake", usage(1, 0));
    let mut device = DeviceOrigins::default();
    journal.fold(&mut device, true);
    let report = device.finish().remove(0);
    for origin in [
        Origin::Workflow {
            id: "loop-1".into(),
        },
        Origin::Monitor { id: "timer".into() },
        Origin::Automation {
            id: "fixture".into(),
        },
    ] {
        assert_eq!(total(&report, &origin), 107, "{origin:?}");
    }
}

#[test]
fn attribution_unknown_or_missing_split_is_never_an_estimate_or_miss() {
    let mut journal = Journal::default();
    let mut totals = usage(1, 0);
    totals["request"]["normalized"] = Value::Null;
    totals["request"]["cached"] = Value::Null;
    totals["scope"]["request_kind"] = json!("new_kind");
    journal.push("r", totals.clone());
    totals["request"]["source"] = json!("estimated");
    journal.push("estimated", totals);
    let mut malformed = usage(1, 20);
    malformed["request"]["normalized"]["cache_telemetry_input"] = json!(50);
    journal.push("other", malformed);
    let mut delegated = usage(1, 0);
    delegated["scope"]["request_kind"] = json!("delegated_agent");
    delegated["request"]["normalized"]["cache_status"] = json!("unavailable");
    journal.push("no-id", delegated);
    let report = journal.report();
    assert_eq!(total(&report, &Origin::Unattributed), 214);
    assert_eq!(total(&report, &Origin::Main), 107);
    assert_eq!(report.cache.non_provider, 1);
    assert_eq!(report.cache.unavailable, 4);
    assert_eq!(report.cache.covered_input, 0);
    assert_eq!(report.cache.hits, 0);
    assert!(report.cache.misses.is_empty());
}

#[test]
fn attribution_cache_uses_previous_ttl_at_boundary_and_disjoint_causes() {
    let mut journal = Journal::default();
    for i in 1..=7 {
        let mut fact = usage(i, if i == 1 { 80 } else { 0 });
        if i >= 4 {
            fact["scope"]["model"] = json!("beta");
        }
        let d = &mut fact["request"]["cache"];
        match i {
            2 => d["reuse_gap_ms"] = json!(299999),
            3 => {
                d["reuse_gap_ms"] = json!(300000);
                d["control"]["ttl_ms"] = json!(3600000);
            }
            5 => d["rewarm"] = json!("planned_compaction"),
            6 => d["classification"] = json!({"class":"prefix_changed","first":"tools"}),
            7 => d["classification"] = json!({"class":"below_minimum"}),
            _ => {}
        }
        journal.push("r", fact);
    }
    let cache = journal.report().cache;
    assert_eq!(
        (cache.read_input, cache.covered_input, cache.hits),
        (80, 700, 1)
    );
    assert_eq!(cache.cold, 1);
    assert_eq!(cache.misses.len(), 6);
    for cause in [
        Reason::WithinTtl,
        Reason::TtlElapsed,
        Reason::ModelSwitch,
        Reason::Compaction,
        Reason::ToolList,
        Reason::BelowMinimum,
    ] {
        assert_eq!(cache.misses.get(&cause), Some(&1), "{cause:?}");
    }
}

#[test]
fn attribution_missing_or_cross_domain_lifetime_stays_unknown() {
    let mut journal = Journal::default();
    let mut first = usage(1, 50);
    first["request"]["cache"]["control"] = json!({"state":"not_required"});
    journal.push("a", first);
    journal.push("a", usage(2, 0));
    let mut last = usage(3, 0);
    last["scope"]["cache_epoch"] = json!("different");
    journal.push("a", last);
    let cache = journal.report().cache;
    assert_eq!((cache.warm, cache.cold), (0, 0));
    assert_eq!(cache.misses.get(&Reason::Unknown), Some(&2));
}

#[test]
fn attribution_fork_prefix_is_owned_once_and_ledger_and_account_counters_do_not_change() {
    let mut journal = Journal::default();
    journal.push("source", usage(1, 20));
    journal.push(
        "fork",
        json!({"type":"session_forked","source_session_id":"parent",
        "fork_node_id":"n","fork_seq":1,"mode":"fork","context_epoch":"fresh"}),
    );
    journal.push("fork", usage(1, 5));
    let before = haider_store::reduce_journal_usage(&journal.0);
    let mut device = DeviceOrigins::default();
    let stats = journal.fold(&mut device, false).finish();
    assert_eq!(before, haider_store::reduce_journal_usage(&journal.0));
    assert_eq!(total(&device.finish()[0], &Origin::Main), 107);
    assert_eq!(
        before
            .values()
            .flat_map(|s| s.rows.values())
            .map(|r| r.requests)
            .sum::<u64>(),
        1
    );
    let tokens = &stats.tokens[&CredentialAlias::new("fixture")];
    assert_eq!((tokens.input, tokens.output, tokens.cached), (200, 14, 25));
}

#[test]
fn attribution_legacy_rotation_counts_subtotals_once_and_preserves_future_sources() {
    let mut journal = Journal::default();
    let mut rotated = usage(1, 0);
    rotated["request"] = Value::Null;
    rotated["accounts"] = json!([
        {"account":"a","input":60,"output":2,"source":"provider_reported"},
        {"account":"b","input":40,"output":5,"source":"provider_reported"}
    ]);
    journal.push("rotation", rotated.clone());
    journal.push("rotation", rotated);
    let mut future = usage(1, 0);
    future["request"] = Value::Null;
    future["source"] = json!("future_value");
    journal.push("future", future);
    let mut device = DeviceOrigins::default();
    let stats = journal.fold(&mut device, false).finish();
    let report = device.finish().remove(0);
    assert_eq!(total(&report, &Origin::Main), 107);
    assert_eq!(report.cache.non_provider, 1);
    assert_eq!(report.cache.unavailable, 3);
    assert!(report.cache.misses.is_empty());
    assert_eq!(stats.tokens[&CredentialAlias::new("fixture")].input, 100);
    assert_eq!(stats.tokens[&CredentialAlias::new("b")].input, 40);
    assert_eq!(stats.tokens[&CredentialAlias::new("a")].input, 60);
}

#[test]
fn attribution_tool_receipts_and_unscoped_totals_never_create_a_split() {
    let mut journal = Journal::default();
    let mut fact = usage(1, 0);
    fact["scope"] = Value::Null;
    fact["request"]["normalized"] = Value::Null;
    journal.push("web", fact);
    journal.push(
        "web",
        json!({"type":"item","event":"completed","item":{"item":"extension",
        "kind":"provider_request_attempt_v1","data":{"request_kind":"side","request_ordinal":2}}}),
    );
    journal.push(
        "web",
        json!({"type":"item","event":"completed","item":{"item":"tool_call",
        "status":"completed","activity":"web","name":"web_search",
        "args":{"path":"skills/no/SKILL.md"}}}),
    );
    journal.attempt("web", 3);
    journal.push("web", usage(3, 5));
    let mut device = DeviceOrigins::default();
    journal.fold(&mut device, false);
    let groups = device.finish();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].provider, "");
    assert_eq!(total(&groups[0], &Origin::Unattributed), 107);
    assert_eq!(groups[0].cache.unavailable, 1);
    assert_eq!(groups[1].origins.len(), 1);
    assert_eq!(total(&groups[1], &Origin::Main), 107);
}

#[test]
fn attribution_workflow_dispatch_survives_abandon_and_does_not_consume_later_child_work() {
    let mut journal = Journal::default();
    journal.push(
        "r",
        json!({"type":"workflow_graph_started","graph_id":"pinned"}),
    );
    journal.attempt("r", 1);
    journal.push("r", json!({"type":"graph_abandoned","graph_id":"pinned"}));
    for ordinal in 1..=2 {
        if ordinal == 2 {
            journal.attempt("r", ordinal);
        }
        let mut fact = usage(ordinal, 0);
        fact["scope"]["request_kind"] = json!("delegated_agent");
        fact["scope"]["agent"] = json!("child");
        journal.push("r", fact);
    }
    let report = journal.report();
    assert_eq!(
        total(
            &report,
            &Origin::Workflow {
                id: "pinned".into()
            }
        ),
        107
    );
    assert_eq!(
        total(&report, &Origin::Subagent { id: "child".into() }),
        107
    );
    assert_eq!(report.origins.len(), 2);
}

#[test]
fn attribution_private_skill_components_are_opaque_and_new_runs_start_fresh() {
    let mut journal = Journal::default();
    journal.read(
        "r",
        "skills/private name@example.invalid/SKILL.md",
        "completed",
    );
    journal.attempt("r", 1);
    journal.push("r", usage(1, 0));
    journal.read("r", "skills/../SKILL.md", "completed");
    journal.attempt("r", 2);
    journal.push("r", usage(2, 0));
    journal.attempt("s", 1);
    journal.push("s", usage(1, 0));
    let report = journal.report();
    assert_eq!(report.origins.len(), 2);
    assert_eq!(total(&report, &Origin::Main), 107);
    assert!(matches!(&report.origins[1].origin, Origin::SkillRead{name} if name.starts_with('#')));
    assert!(
        !serde_json::to_string(&report)
            .expect("projection")
            .contains("private")
    );
}

#[test]
fn attribution_cache_prior_write_controls_ttl_and_tool_versions_invalidate_it() {
    let mut journal = Journal::default();
    for i in 1..=5 {
        let mut fact = usage(i, 0);
        fact["scope"]["cache_boundaries"] = json!({
            "instructions":"one","system_version":"a","reasoning_settings":"default",
            "tool_pack": if i < 4 {"a"} else {"b"}, "web_tools":if i < 5 {"yes"} else {"no"}
        });
        let normalized = &mut fact["request"]["normalized"];
        normalized["cache_write_input"] = json!(20);
        normalized["cache_write_status"] = json!("present");
        normalized["cache_write_ttl_status"] = json!("present");
        normalized["cache_write_5m_input"] = json!(if i == 2 { 10 } else { 0 });
        normalized["cache_write_1h_input"] = json!(if i == 2 { 10 } else { 20 });
        fact["request"]["cache"]["reuse_gap_ms"] = json!(301000);
        journal.push("r", fact);
    }
    let cache = journal.report().cache;
    assert_eq!((cache.warm, cache.cold), (1, 0));
    assert_eq!(cache.misses.get(&Reason::WithinTtl), Some(&1));
    assert_eq!(cache.misses.get(&Reason::Unknown), Some(&2));
    assert_eq!(cache.misses.get(&Reason::ToolList), Some(&2));
}
