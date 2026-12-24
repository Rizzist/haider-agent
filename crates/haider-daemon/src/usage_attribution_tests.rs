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
pub(super) struct Journal(pub(super) Vec<RawEnvelope>);

impl Journal {
    pub(super) fn push(&mut self, run: &str, payload: Value) {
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

    pub(super) fn attempt(&mut self, run: &str, ordinal: u64) {
        self.push(run, json!({"type":"item","event":"completed","item_id":"attempt",
            "item":{"item":"extension","kind":"cache_request_attempt_v1","data":{"ordinal":ordinal}}}));
    }

    fn read(&mut self, run: &str, path: &str, status: &str) {
        self.result(
            run,
            "read",
            json!({"preview":"1: Follow the project guide","truncated":false}),
        );
        self.completed_read(run, path, status);
    }

    pub(super) fn result(&mut self, run: &str, call: &str, result: Value) {
        self.push(
            run,
            json!({"type":"tool_result","call_id":call,"result":result}),
        );
    }

    pub(super) fn completed_read(&mut self, run: &str, path: &str, status: &str) {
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

pub(super) fn usage(ordinal: u64, read: u64) -> Value {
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
        .map(|row| row.tokens.total().expect("exact total"))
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
        report
            .origins
            .iter()
            .map(|r| r.tokens.total().expect("exact total"))
            .sum::<u64>(),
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
    journal.push("r", pin("loop-1"));
    journal.attempt("r", 1);
    journal.push("r", usage(1, 0));
    journal.push("r", json!({"type":"graph_completed","graph_id":"loop-1"}));
    journal.attempt("r", 2);
    journal.push("r", usage(2, 0));
    admit(&mut journal, "trigger", "timer", "fixture", false);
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
    assert_eq!(report.cache.covered_input, Some(0));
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
        (Some(80), Some(700), 1)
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
        assert_eq!(cache.misses.get(&cause), Some(&Some(1)), "{cause:?}");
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
    assert_eq!(cache.misses.get(&Reason::Unknown), Some(&Some(2)));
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
    journal.push("r", pin("pinned"));
    journal.push(
        "r",
        json!({"type":"workflow_graph_started","graph_id":"pinned"}),
    );
    journal.attempt("r", 1);
    journal.push(
        "r",
        json!({"type":"graph_abandoned","graph_id":"pinned","why":"done"}),
    );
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
    assert_eq!(cache.misses.get(&Reason::WithinTtl), Some(&Some(1)));
    assert_eq!(cache.misses.get(&Reason::Unknown), Some(&Some(2)));
    assert_eq!(cache.misses.get(&Reason::ToolList), Some(&Some(2)));
}

fn pin(id: &str) -> Value {
    json!({"type":"graph_pinned","graph_id":id,"template":"test","digest":"fixture","nodes":[]})
}

#[test]
fn attribution_rotation_replaces_per_account_even_across_epochs() {
    let mut journal = Journal::default();
    let mut first = usage(1, 0);
    first["request"] = Value::Null;
    first["accounts"] = json!([{"account":"a","input":60,"source":"provider_reported"}]);
    journal.push("rotate", first.clone());
    first["scope"]["cache_epoch"] = json!("rotated");
    first["accounts"]
        .as_array_mut()
        .expect("parts")
        .push(json!({"account":"b","input":40,"source":"provider_reported"}));
    journal.push("rotate", first.clone());
    let mut device = DeviceOrigins::default();
    let stats = journal.fold(&mut device, false).finish();
    assert_eq!(total(&device.finish()[0], &Origin::Main), 100);
    assert_eq!(stats.tokens[&CredentialAlias::new("a")].input, 60);
    assert_eq!(stats.tokens[&CredentialAlias::new("b")].input, 40);

    first["accounts"] = json!([]);
    first["account"] = Value::Null;
    let mut unowned = Journal::default();
    unowned.push("r", first.clone());
    first["scope"]["cache_epoch"] = json!("newer");
    first["input"] = json!(120);
    unowned.push("r", first);
    assert_eq!(total(&unowned.report(), &Origin::Main), 127);
}

#[test]
fn attribution_only_the_active_root_owns_unbound_todo_work() {
    let mut j = Journal::default();
    j.push("r", pin("root"));
    j.push(
        "r",
        json!({"type":"graph_run_set_opened","run_set_id":"set","root_graph_id":"root",
        "plan_item_id":"plan","plan_event_id":"event","required_children":2}),
    );
    for (todo, id, dependency) in [(1, "a", None), (2, "b", Some(1))] {
        j.push(
            "r",
            json!({"type":"todo_graph_attached","run_set_id":"set","plan_item_id":"plan",
            "todo_id":todo,"depends_on_todo_id":dependency,"child_graph_id":id,"ordinal":todo}),
        );
        j.push("r", pin(id));
        j.push("r", json!({"type":"workflow_graph_started","graph_id":id}));
    }
    j.attempt("r", 1);
    j.push("r", json!({"type":"graph_completed","graph_id":"b"}));
    j.push("r", usage(1, 0));
    j.attempt("r", 2);
    j.push("r", usage(2, 0));
    j.push(
        "r",
        json!({"type":"graph_abandoned","graph_id":"root","why":"cancelled"}),
    );
    j.push(
        "r",
        json!({"type":"workflow_graph_started","graph_id":"root"}),
    );
    j.attempt("r", 3);
    j.push("r", usage(3, 0));
    let report = j.report();
    assert_eq!(total(&report, &Origin::Workflow { id: "root".into() }), 214);
    assert_eq!(total(&report, &Origin::Main), 107);
    assert_eq!(report.origins.len(), 2);
}

fn admit(j: &mut Journal, id: &str, watch: &str, session: &str, wrapped: bool) {
    let pending = json!({"type":"monitor_report_pending","pending":{"queued_at_ms":1,
        "report":{"session_id":session,"report_id":id,"monitor_id":watch,
        "source":if wrapped {"task"}else{"timer"},"status":"matched","events":[],
        "coalesced_count":0,"omitted_count":0,"action":{"report":true}}}});
    j.push(
        "r",
        if wrapped {
            json!({"type":"monitor_removed","monitor_id":watch,
        "reason":"removed","removed_at_ms":1,"monitor_v2":pending})
        } else {
            pending
        },
    );
    let obligation = format!("monitor:{id}");
    j.push("r",json!({"type":"completion_attempt","obligation_id":obligation,"attempt":1,"worker_generation":1}));
    j.push(
        "r",
        json!({"type":"completion_admitted","obligation_id":obligation,"run_id":"wake",
        "attempt":1,"accepted_seq":2,"worker_generation":1}),
    );
    j.push(
        "r",
        json!({"type":"completion_delivered","obligation_id":obligation,"attempt":1}),
    );
}

#[test]
fn attribution_wrapped_monitor_is_session_fenced_and_skill_has_priority() {
    let mut j = Journal::default();
    admit(&mut j, "one", "task", "fixture", true);
    admit(&mut j, "other", "foreign", "elsewhere", false);
    j.attempt("wake", 1);
    j.read("wake", "skills/local/SKILL.md", "completed");
    j.push("wake", usage(1, 10));
    j.attempt("wake", 2);
    j.push("wake", usage(2, 0));
    let report = j.report();
    assert_eq!(total(&report, &Origin::Monitor { id: "task".into() }), 107);
    assert_eq!(
        total(
            &report,
            &Origin::SkillRead {
                name: "local".into()
            }
        ),
        107
    );
}

#[test]
fn attribution_monitor_ties_and_attempt_scoped_settlement_at_dispatch() {
    let mut j = Journal::default();
    admit(&mut j, "a", "first", "fixture", false);
    admit(&mut j, "b", "second", "fixture", false);
    j.push(
        "wake",
        json!({"type":"completion_dismissed","obligation_id":"monitor:a","attempt":0}),
    );
    j.attempt("wake", 1);
    j.push(
        "wake",
        json!({"type":"completion_dismissed","obligation_id":"monitor:b","attempt":1}),
    );
    j.push("wake", usage(1, 0));
    j.attempt("wake", 2);
    j.push(
        "wake",
        json!({"type":"completion_handled","obligation_id":"monitor:a","attempt":1,
        "run_id":"wake","evidence_event_ids":["reply"]}),
    );
    j.push("wake", usage(2, 0));
    j.attempt("wake", 3);
    j.push("wake", usage(3, 0));
    let report = j.report();
    assert_eq!(total(&report, &Origin::Unattributed), 107);
    assert_eq!(total(&report, &Origin::Monitor { id: "first".into() }), 107);
    assert_eq!(total(&report, &Origin::Main), 107);
}

#[test]
fn attribution_raw_counts_require_evidence_of_overlap() {
    for (provider, family, expected) in [
        ("other", None, None),
        ("custom", Some("anthropic_messages"), Some(100)),
        ("deepseek", Some("openai_chat_completions"), Some(100)),
        ("custom", Some("openai_responses"), Some(60)),
    ] {
        let mut j = Journal::default();
        let mut fact = usage(1, 0);
        fact["scope"]["provider"] = json!(provider);
        fact["scope"]["api_family"] = json!(family);
        fact["request"] =
            json!({"ordinal":1,"source":"provider_reported","input":60,"cached":40,"output":7});
        j.push("r", fact);
        let tokens = serde_json::to_value(&j.report().origins[0].tokens).expect("tokens");
        assert_eq!(tokens["input"], json!(expected), "{provider} {family:?}");
        assert_eq!(tokens["output"], 7);
    }
    let mut j = Journal::default();
    j.push("r",json!({"type":"usage","input":60,"output":7,"cached":40,"reasoning":3,"source":"provider_reported"}));
    let report = j.report();
    assert_eq!(report.origins[0].origin, Origin::Unattributed);
    let tokens = serde_json::to_value(&report.origins[0].tokens).expect("tokens");
    assert!(tokens["input"].is_null() && tokens["additional_reasoning"].is_null());
}

#[test]
fn attribution_skill_requires_matching_nonempty_file_content() {
    let mut j = Journal::default();
    j.read("r", "skills/a/SKILL.md", "completed");
    let other = "skills/b/SKILL.md";
    for result in [
        json!({"preview":"1: directory entry","data":{"kind":"fs_read","entries_seen":1,"collapsed_entries":0}}),
        json!({"preview":""}),
        json!({"preview":"2:  \n3: "}),
        json!({"preview":"1: [REDACTED:sensitive_file]\n"}),
        json!({"preview":"\n[File preview truncated; continue with fs_read({})]\n"}),
        json!({"preview":"1: failed","status":"failed"}),
    ] {
        j.result("r", "read", result);
        j.completed_read("r", other, "completed");
        j.attempt("r", 1);
        j.push("r", usage(1, 0));
        assert_eq!(
            total(&j.report(), &Origin::SkillRead { name: "a".into() }),
            107
        );
    }
    j.result(
        "foreign",
        "read",
        json!({"preview":"1: foreign","truncated":false}),
    );
    j.result(
        "r",
        "different",
        json!({"preview":"1: unrelated","truncated":false}),
    );
    j.completed_read("r", other, "completed");
    j.attempt("r", 2);
    j.push("r", usage(2, 0));
    j.result("r","read",json!({"preview":"3: actual content\n[File preview truncated; continue with fs_read({})]\n","truncated":true}));
    j.completed_read("r", other, "completed");
    j.attempt("r", 3);
    j.push("r", usage(3, 0));
    j.completed_read("r", "skills/c/SKILL.md", "completed");
    j.attempt("r", 4);
    j.push("r", usage(4, 0));
    let report = j.report();
    assert_eq!(total(&report, &Origin::SkillRead { name: "a".into() }), 214);
    assert_eq!(total(&report, &Origin::SkillRead { name: "b".into() }), 214);
}

#[test]
fn attribution_lifetime_requires_the_same_predecessor_for_gap_and_prefix() {
    let mut j = Journal::default();
    for (run, branch, time, gap) in [
        ("a", "left", 0, 0),
        ("b", "right", 350000, 350000),
        ("c", "left", 360000, 10000),
    ] {
        j.attempt(run, 1);
        j.0.last_mut().expect("attempt").branch_id =
            Some(haider_protocol::ids::BranchId::new(branch));
        let mut fact = usage(1, 0);
        fact["request"]["cache"]["reuse_gap_ms"] = json!(gap);
        fact["request"]["cache"]["breakpoint_hashes"]["history"] = json!(branch);
        j.push(run, fact);
        let last = j.0.last_mut().expect("usage");
        last.committed_at_ms = time;
        last.branch_id = Some(haider_protocol::ids::BranchId::new(branch));
    }
    let cache = j.report().cache;
    assert_eq!((cache.warm, cache.cold), (0, 0));
    assert_eq!(cache.misses[&Reason::Unknown], Some(3));
}

#[test]
fn attribution_cache_never_crosses_accounts_auth_or_an_unrelated_breakpoint() {
    for (key, value) in [("account_scope", "other"), ("auth_scope", "oauth")] {
        let mut j = Journal::default();
        j.push("r", usage(1, 0));
        let mut fact = usage(2, 0);
        fact["scope"][key] = json!(value);
        j.push("r", fact);
        assert_eq!((j.report().cache.warm, j.report().cache.cold), (0, 0));
    }
    let mut j = Journal::default();
    j.push("r", usage(1, 0));
    let mut next = usage(2, 0);
    next["request"]["cache"]["previous_breakpoint"] =
        json!({"message_count":1,"expected_hash":"other","actual_hash":"other"});
    j.push("r", next);
    assert_eq!(j.report().cache.warm, 0);
}

#[test]
fn attribution_unknown_kind_and_inconsistent_splits_never_classify() {
    let mut j = Journal::default();
    for i in 1..=2 {
        let mut fact = usage(i, if i == 1 { 0 } else { 30 });
        fact["scope"]["request_kind"] = json!("future_kind");
        j.push("r", fact);
    }
    let mut bad = usage(3, 20);
    bad["request"]["normalized"]["uncached_input"] = json!(81);
    j.push("r", bad);
    let report = j.report();
    assert_eq!(total(&report, &Origin::Unattributed), 214);
    assert_eq!(report.cache.unavailable, 3);
    assert_eq!(
        (
            report.cache.covered_input,
            report.cache.hits,
            report.cache.warm
        ),
        (Some(0), 0, 0)
    );
    assert!(report.cache.misses.is_empty());
}

#[test]
fn attribution_daemon_overflow_invalidates_cache_and_affected_token_counts() {
    let mut j = Journal::default();
    let n = u64::MAX / 2;
    for i in 1..=3 {
        let mut fact = usage(i, 0);
        let norm = &mut fact["request"]["normalized"];
        norm["logical_input"] = json!(n);
        norm["cache_telemetry_input"] = json!(n);
        norm["uncached_input"] = json!(if i == 1 { 0 } else { n });
        norm["cache_read_input"] = json!(if i == 1 { n } else { 0 });
        j.push("r", fact);
    }
    let wire = serde_json::to_value(j.report()).expect("wire");
    assert!(wire["origins"][0]["tokens"]["input"].is_null());
    assert!(wire["cache"]["covered_input"].is_null());
}

// Generate independent run journals, then shuffle their interleaving without
// moving a cause past its own request. The oracle counts final values at
// generation time, independently of both production reducers.
#[test]
fn attribution_generated_journals_conserve_accounts_and_commute_across_runs() {
    for seed in 0..96_u64 {
        let mut random = blake3::Hasher::new()
            .update(&seed.to_le_bytes())
            .finalize_xof();
        let mut draw = || {
            let mut word = [0; 2];
            random.fill(&mut word);
            u64::from(u16::from_le_bytes(word))
        };
        let mut expected = 0;
        let mut streams = Vec::new();
        for r in 0..(2 + draw() % 6) {
            let run = format!("run-{r}");
            let mut stream = Journal::default();
            let kind =
                ["main_turn", "delegated_agent", "compaction", "future"][(draw() % 4) as usize];
            let agent = (kind == "delegated_agent").then(|| format!("child-{r}"));
            let legacy = draw().is_multiple_of(2);
            let mut accounts = std::collections::BTreeMap::new();
            for ordinal in 1..=1 + draw() % 5 {
                let name = format!("account-{}", draw() % 3);
                let input = 1 + draw() % 500;
                let output = draw() % 50;
                expected += input + output;
                if draw().is_multiple_of(2) {
                    stream.read(&run, &format!("skills/skill-{r}/SKILL.md"), "completed");
                }
                stream.attempt(&run, ordinal);
                let mut fact = usage(ordinal, 0);
                fact["scope"]["request_kind"] = json!(kind);
                fact["scope"]["agent"] = json!(agent);
                fact["scope"]["cache_epoch"] = json!(format!("epoch-{ordinal}"));
                if legacy {
                    let part = accounts.entry(name).or_insert((0_u64, 0_u64));
                    part.0 += input;
                    part.1 += output;
                    fact["request"] = Value::Null;
                    fact["accounts"] = json!(accounts.iter().map(|(alias,(i,o))|
                        json!({"account":alias,"input":i,"output":o,"source":"provider_reported"})
                    ).collect::<Vec<_>>());
                } else {
                    let req = &mut fact["request"];
                    req["account"] = json!(name);
                    req["input"] = json!(input);
                    req["output"] = json!(output);
                    req["normalized"]["logical_input"] = json!(input);
                    req["normalized"]["uncached_input"] = json!(input);
                    req["normalized"]["cache_telemetry_input"] = json!(input);
                    req["normalized"]["billed_output"] = json!(output);
                    let mut partial = fact.clone();
                    partial["request"]["output"] = json!(0);
                    partial["request"]["normalized"]["billed_output"] = json!(0);
                    stream.push(&run, partial);
                }
                stream.push(&run, fact);
            }
            streams.push(std::collections::VecDeque::from(stream.0));
        }
        let ordered = Journal(streams.iter().flatten().cloned().collect());
        let mut shuffled = Journal::default();
        while !streams.is_empty() {
            let idx = draw() as usize % streams.len();
            shuffled
                .0
                .push(streams[idx].pop_front().expect("nonempty stream"));
            if streams[idx].is_empty() {
                streams.swap_remove(idx);
            }
        }
        let mut reference = None;
        for mut journal in [ordered, shuffled] {
            for (i, e) in journal.0.iter_mut().enumerate() {
                e.seq = i as u64 + 1;
            }
            let mut device = DeviceOrigins::default();
            let stats = journal.fold(&mut device, false).finish();
            let group = device.finish().remove(0);
            let sum = group
                .origins
                .iter()
                .map(|r| r.tokens.total().expect("exact total"))
                .sum::<u64>();
            let account_sum = stats
                .tokens
                .values()
                .map(|a| a.input + a.output)
                .sum::<u64>();
            assert_eq!(sum, expected, "seed {seed}");
            assert_eq!(sum, account_sum, "seed {seed}");
            if let Some(first) = reference.replace(group.origins.clone()) {
                assert_eq!(group.origins, first, "seed {seed}");
            }
        }
    }
}

#[test]
fn attribution_distinct_branches_with_identical_hashes_have_no_shared_lifetime() {
    let mut j = Journal::default();
    for label in ["a", "b"] {
        j.attempt(label, 1);
        j.0.last_mut().expect("attempt").branch_id =
            Some(haider_protocol::ids::BranchId::new(label));
        j.push(label, usage(1, 0));
    }
    let report = j.report();
    assert_eq!(report.cache.warm, 0);
    assert_eq!(report.cache.misses[&Reason::Unknown], Some(2));
}

#[test]
fn attribution_park_resume_retry_and_remove_change_only_future_dispatches() {
    let mut j = Journal::default();
    admit(&mut j, "a", "timer", "fixture", false);
    j.attempt("wake", 1);
    j.push("wake",json!({"type":"completion_parked","obligation_id":"monitor:a","attempt":1,"reason":"budget"}));
    j.push("wake", usage(1, 0));
    j.attempt("wake", 2);
    j.push("wake", usage(2, 0));
    j.push(
        "wake",
        json!({"type":"completion_resumed","obligation_id":"monitor:a","attempt":1}),
    );
    j.push("wake",json!({"type":"completion_attempt","obligation_id":"monitor:a","attempt":2,"worker_generation":2}));
    j.push(
        "wake",
        json!({"type":"completion_admitted","obligation_id":"monitor:a","attempt":2,
        "run_id":"retry","worker_generation":2,"accepted_seq":8}),
    );
    j.push(
        "retry",
        json!({"type":"completion_dismissed","obligation_id":"monitor:a","attempt":1}),
    );
    j.attempt("retry", 1);
    j.push("retry", usage(1, 0));
    j.push("retry",json!({"type":"monitor_removed","monitor_id":"timer","reason":"removed","removed_at_ms":15}));
    j.attempt("retry", 2);
    j.push("retry", usage(2, 0));
    let report = j.report();
    assert_eq!(total(&report, &Origin::Monitor { id: "timer".into() }), 214);
    assert_eq!(total(&report, &Origin::Main), 214);
}

#[test]
fn attribution_compaction_epoch_change_breaks_the_old_lifetime() {
    let mut j = Journal::default();
    j.push("r", usage(1, 0));
    let mut compaction = usage(2, 0);
    compaction["scope"]["request_kind"] = json!("compaction");
    j.push("r", compaction);
    let mut after = usage(3, 0);
    after["scope"]["cache_epoch"] = json!("after-summary");
    after["request"]["cache"]["rewarm"] = json!("planned_compaction");
    j.push("r", after);
    let report = j.report();
    assert_eq!(report.cache.misses[&Reason::Compaction], Some(1));
    assert_eq!((report.cache.warm, report.cache.cold), (0, 0));
    assert_eq!(total(&report, &Origin::Compaction), 107);
    assert_eq!(total(&report, &Origin::Main), 214);
}

fn complete_page(journal: &mut Journal, path: &str, column: usize) {
    journal.push(
        "r",
        json!({
            "type":"item", "event":"completed", "item_id":"t",
            "item":{"item":"tool_call","activity":"read","status":"completed",
                    "call_id":"read","name":"fs_read","args":{"path":path,"column":column}}
        }),
    );
}

#[tokio::test]
async fn attribution_skill_pages_follow_visible_bytes_through_the_reader_and_report() {
    use haider_protocol::effect::EffectClass;
    use haider_protocol::ids::ArtifactRef;
    use haider_tools::{
        CasSink, EffectBroker, FsRead, JournalSink, PermissionPolicy, ResultBounds, ToolResult,
    };

    struct Sink;
    #[async_trait::async_trait]
    impl JournalSink for Sink {
        fn dispatch_sequence(&self) -> u64 {
            1
        }
        async fn append(&mut self, _: haider_protocol::EventPayload) -> ToolResult<()> {
            Ok(())
        }
    }
    #[async_trait::async_trait]
    impl CasSink for Sink {
        async fn put(&mut self, _: &[u8]) -> ToolResult<ArtifactRef> {
            Ok(ArtifactRef::new("unused"))
        }
        async fn put_file(&mut self, _: &std::path::Path) -> ToolResult<ArtifactRef> {
            Ok(ArtifactRef::new("unused"))
        }
    }

    let dir = tempfile::tempdir().expect("workspace");
    let mut broker = EffectBroker::new_at(
        Box::new(Sink),
        dir.path(),
        SessionId::new("fixture"),
        1,
        1_900_000_000_000,
    )
    .expect("broker");
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::FsRead);
    let sample = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijk";
    let mixed = format!("{sample} Use 4 spaces");
    let pair = format!("{sample}  {sample}");
    let mut wrong = Vec::new();
    for (name, text, column, budget, visible) in [
        (
            "link",
            "[REDACTED](./style.md) Follow the style guide here.",
            1,
            200,
            true,
        ),
        (
            "example",
            "[REDACTED:example] Write this literal in the example.",
            1,
            200,
            true,
        ),
        (
            "literal",
            "[File preview truncated; this is sample text] Keep all headings.",
            1,
            200,
            true,
        ),
        (
            "left",
            "[haider:truncated tutorial] Include this sample.",
            1,
            200,
            true,
        ),
        ("column", sample, 2, 200, false),
        ("suffix", sample, 7, 200, false),
        ("mixed", mixed.as_str(), 1, 200, true),
        ("prefix", sample, 1, 7, false),
        ("pair", pair.as_str(), 5, 200, false),
        ("first", "[REDACTED:high_entropy]", 1, 200, true),
        ("partial", "☃ followed by instructions", 1, 6, true),
        ("metadata", "☃", 1, 5, false),
        ("blank", " \t\r\n\u{2003}", 1, 200, false),
        ("end", "abc", 4, 200, false),
        ("marker", sample, 1, 200, false),
        (".azure", "hidden by path", 1, 4, false),
        ("empty", "", 1, 200, false),
    ] {
        let path = format!("skills/{name}/SKILL.md");
        let p = dir.path().join(&path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(&p, text).expect("write fixture");
        let result = broker
            .fs_read(
                &FsRead::new(&path).with_column(Some(column)),
                &policy,
                &mut Sink,
                ResultBounds {
                    max_preview_bytes: budget,
                },
            )
            .await
            .expect("read");
        assert!(!result.preview.contains(sample));
        let event = haider_protocol::EventPayload::ToolResult {
            call_id: "read".into(),
            result,
        };
        let payload = serde_json::to_value(event).expect("event");
        assert_eq!(payload["result"]["visible_file_content"], visible, "{name}");
        for previous in [false, true] {
            let mut j = Journal::default();
            if previous {
                j.read("r", "skills/original/SKILL.md", "completed");
            }
            j.push("r", payload.clone());
            complete_page(&mut j, &path, column);
            for ordinal in 1..=2 {
                j.attempt("r", ordinal);
                j.push("r", usage(ordinal, 0));
            }
            let expected = if visible {
                Origin::SkillRead { name: name.into() }
            } else if previous {
                Origin::SkillRead {
                    name: "original".into(),
                }
            } else {
                Origin::Main
            };
            let report = j.report();
            if total(&report, &expected) != 214 {
                wrong.push((name, previous, report.origins[0].origin.clone()));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "wrong owners (file, prior skill present, observed) {wrong:?}"
    );
}

#[test]
fn attribution_legacy_pages_preserve_only_proven_skill_ownership() {
    for (page, column, truncated, expected) in [
        ("1: [REDACTED:high_entropy]", 1, false, Some("next")),
        ("1: [haider:truncated tutorial]", 1, false, Some("next")),
        (
            "1: [File preview truncated; sample]",
            1,
            false,
            Some("next"),
        ),
        (
            "1: [REDACTED:high_entropy] Use 4 spaces",
            1,
            true,
            Some("next"),
        ),
        ("1: REDACTED:high_entropy]", 2, true, None),
        (
            "1: TED:high_entropy] [REDACTED:high_entropy]",
            7,
            true,
            None,
        ),
        (
            "1: [RED\n[File preview truncated; continue with fs_read({})]\n",
            1,
            true,
            None,
        ),
        ("1: TED:high_entropy]", 1, true, Some("next")),
        (
            "1:    [REDACTED:high_entropy][REDACTED:password]",
            1,
            true,
            None,
        ),
        (
            "1: [REDACTED:password]\n2: Use four spaces",
            1,
            true,
            Some("next"),
        ),
        ("1: 2: ", 3, false, None),
        ("1: 2: ", 1, false, Some("next")),
        ("1: 2: [REDACTED:password]", 3, true, None),
        ("1:  \n2: TED:high_entropy]", 7, true, Some("next")),
        ("1\tExample: other text", 1, true, Some("next")),
        ("1: visible words", 8, true, Some("next")),
        ("1:  \n2: \t", 1, false, Some("original")),
    ] {
        let mut j = Journal::default();
        j.read("r", "skills/original/SKILL.md", "completed");
        j.result("r", "read", json!({"preview":page,"truncated":truncated}));
        complete_page(&mut j, "skills/next/SKILL.md", column);
        for ordinal in 1..=2 {
            j.attempt("r", ordinal);
            j.push("r", usage(ordinal, 0));
        }
        j.read("r", "skills/restored/SKILL.md", "completed");
        j.attempt("r", 3);
        j.push("r", usage(3, 0));
        let report = j.report();
        let owner = expected.map_or(Origin::Unattributed, |name| Origin::SkillRead {
            name: name.into(),
        });
        assert_eq!(
            total(&report, &owner),
            214,
            "{page:?} column={column} {report:?}"
        );
        assert_eq!(
            total(
                &report,
                &Origin::SkillRead {
                    name: "restored".into()
                }
            ),
            107
        );
    }
}

#[test]
fn attribution_pre_activity_journals_require_a_matching_local_read() {
    for (class, path, outcome, expected) in [
        ("fs_read", "skills/old/SKILL.md", "ok", true),
        ("fs_read", "skills/other/SKILL.md", "ok", false),
        ("fs_write", "skills/old/SKILL.md", "ok", false),
        ("fs_read", "skills/old/SKILL.md", "failed", false),
    ] {
        let mut j = Journal::default();
        j.read("r", "skills/previous/SKILL.md", "completed");
        j.push(
            "r",
            json!({"type":"effect","effect":"e","phase":"intent",
            "class":{"class":class},"summary":"test","args_digest":"fixture"}),
        );
        j.push(
            "r",
            json!({"type":"effect","effect":"e","phase":"outcome",
            "outcome":{"outcome":outcome},"freshness":{"path":path,"digest":"fixture"}}),
        );
        j.result("r", "a", json!({"preview":"1: Read me","truncated":false}));
        j.push(
            "r",
            json!({"type":"item","event":"completed","item_id":"t",
            "item":{"item":"tool_call","status":"completed","call_id":"a",
                "name":"fs_read","args":{"path":"skills/old/SKILL.md"}}}),
        );
        j.attempt("r", 1);
        j.push("r", usage(1, 0));
        // A second result cannot reuse the first one's local read evidence.
        j.result("r", "b", json!({"preview":"1: Read me","truncated":false}));
        j.push(
            "r",
            json!({"type":"item","event":"completed","item_id":"u",
            "item":{"item":"tool_call","status":"completed","call_id":"b",
                "name":"fs_read","args":{"path":"skills/old/SKILL.md"}}}),
        );
        j.attempt("r", 2);
        j.push("r", usage(2, 0));
        let report = j.report();
        let proven = u64::from(expected) * 107;
        assert_eq!(
            total(&report, &Origin::SkillRead { name: "old".into() }),
            proven
        );
        assert_eq!(total(&report, &Origin::Unattributed), 214 - proven);
    }
}
