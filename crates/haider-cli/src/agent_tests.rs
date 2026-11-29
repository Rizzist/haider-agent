#![allow(clippy::expect_used)]

use super::*;
#[test]
fn helper_stop_remedy_respects_parsed_cancel_mode() {
    for target in [vec!["parent", "child"], vec!["parent", "--all"]] {
        for no_spawn in [false, true] {
            for json in [false, true] {
                for flags_first in [false, true] {
                    let flags: Vec<_> =
                        [no_spawn.then_some("--no-spawn"), json.then_some("--json")]
                            .into_iter()
                            .flatten()
                            .collect();
                    let args: Vec<_> = if flags_first {
                        flags.iter().chain(&target)
                    } else {
                        target.iter().chain(&flags)
                    }
                    .map(|arg| (*arg).to_owned())
                    .collect();
                    let mut argv = vec!["cancel".to_owned()];
                    argv.extend(args);
                    let options = Options::parse("agent", &argv)
                        .unwrap_or_else(|_| panic!("cancel argv: {argv:?}"));
                    assert_eq!(options.no_spawn, no_spawn);
                    let message = helper_stop_remedy(options.no_spawn);
                    assert!(message.contains("`haider daemon stop`"));
                    if no_spawn {
                        assert!(
                            message
                                .ends_with("without --no-spawn so the current daemon can start.")
                        );
                    } else {
                        assert!(message.ends_with("the current daemon starts automatically."));
                    }
                }
            }
        }
    }
}

#[test]
fn blocking_wait_requires_parent_report_even_after_child_terminal() {
    let agent = AgentId::new("agent-race");
    let terminal = RunState::Errored;
    // Inject the journal ordering: the child is terminal, but the parent
    // has not committed ChildResult yet. No clock or process race needed.
    assert!(select_wait_report(&agent, Some(&terminal), "", None, true, false).is_none());
    let durable = ChildReport {
        agent: agent.clone(),
        summary: "failed".into(),
        verified: ReportVerification::Red,
        workspace_revision: None,
    };
    assert_eq!(
        select_wait_report(
            &agent,
            Some(&terminal),
            "",
            Some(&(durable.clone(), 17)),
            true,
            false
        ),
        Some((durable, Some(17)))
    );
}

#[test]
fn journal_wait_marks_failed_and_cancelled_children_red() {
    let agent = AgentId::new("agent-journal");
    for state in [RunState::Errored, RunState::Cancelled] {
        let (report, seq) = select_wait_report(&agent, Some(&state), "failed", None, true, true)
            .expect("background journal report");
        assert_eq!(report.verified, ReportVerification::Red);
        assert_eq!(seq, None);
    }
}

#[test]
fn agent_spawn_derives_output_budget_for_a_small_limit_model() {
    let spec = AgentSpawnSpecV1 {
        task: "test".into(),
        prompt: "hello".into(),
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        agent_type: None,
        workflow: None,
        workflow_trigger: None,
    };
    let request = agent_session_create_request("agent-test", "/tmp".into(), &spec);
    assert!(
        matches!(request, RequestBody::SessionCreateWithPermissionOverrides {
        expected_catalog_key: None,
        max_tokens: 0, provider, model, ..
    } if provider == "openai" && model == "gpt-4o")
    );
}

#[test]
fn workflow_run_uses_the_same_derived_budget() {
    let spec = AgentSpawnSpecV1 {
        task: "workflow".into(),
        prompt: "hello".into(),
        provider: Some("deepseek".into()),
        model: Some("deepseek-reasoner".into()),
        agent_type: None,
        workflow: Some("audit".into()),
        workflow_trigger: Some("manual".into()),
    };
    assert!(matches!(
        agent_session_create_request("workflow-test", "/tmp".into(), &spec),
        RequestBody::SessionCreateWithPermissionOverrides { max_tokens: 0, .. }
    ));
}

#[test]
#[allow(clippy::expect_used)]
fn agent_list_human_output_is_the_fleet_tree_with_activity() {
    let snapshot = serde_json::json!({
        "session_id": "parent",
        "generated_at_ms": 10,
        "node_limit": 512,
        "depth_limit": 32,
        "roots": [{
            "agent_id": "agent-a",
            "session_id": "child-a",
            "callsign": "Amina",
            "task": "patch the parser",
            "depth": 1,
            "parent_session_id": "parent",
            "state": "live",
            "activity": "edit",
            "activities": ["edit", "read"]
        }],
        "rollup": {
            "node_count": 1,
            "states": {"queued": 0, "live": 1, "waiting": 0, "done": 0, "failed": 0, "cancelled": 0},
            "max_depth": 1,
            "metrics": {"elapsed_ms": 0, "tool_attempts": 0},
            "metrics_complete": false,
            "complete": true
        },
        "truncated": false
    });
    let document = serde_json::json!({"schema": "haider.agent.list.v1", "ok": true, "result": snapshot, "error": null});
    let text = agent_list_human_text("agent", "list", &document).expect("human fleet text");
    assert!(text.starts_with("fleet of 1"), "{text}");
    assert!(text.contains("Amina — patch the parser"), "{text}");
    assert!(
        text.contains("\u{270F}\u{FE0F} Amina") || text.contains("[edit] Amina"),
        "{text}"
    );
    // Other verbs, errors and undecodable results keep the JSON fallback.
    assert!(agent_list_human_text("agent", "wait", &document).is_none());
    let failed = serde_json::json!({"ok": false, "result": null, "error": {"code": "x"}});
    assert!(agent_list_human_text("agent", "list", &failed).is_none());
}

/// A committed delegation and its later journal publication are independent
/// observations. Virtual time fixes their order without scheduler luck.
struct PendingSpawnObserver {
    registered: bool,
    publication: Option<Instant>,
    parent: Vec<RawEnvelope>,
    child: Vec<RawEnvelope>,
    lookups: std::sync::atomic::AtomicUsize,
    child_reads: std::sync::atomic::AtomicUsize,
}

impl ChildObserver for PendingSpawnObserver {
    async fn read(
        &self,
        session: &SessionId,
        cursor: u64,
        _deadline: Instant,
    ) -> Result<haider_rpc::SessionReadResult, Failure> {
        let published = self.publication.is_some_and(|at| Instant::now() >= at);
        let journal = if session.as_str() == "session-parent" {
            if published { &self.parent[..] } else { &[] }
        } else {
            assert!(published, "child read before the parent's spawn fact");
            self.child_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            &self.child[..]
        };
        Ok(haider_rpc::SessionReadResult {
            session_id: session.clone(),
            range: SeqRange {
                start_seq: cursor + 1,
                end_seq: cursor + PAGE_SIZE,
            },
            head_seq: journal.len() as u64,
            metadata: None,
            running_tasks: Some(Vec::new()),
            latest_context_footprint: None,
            envelopes: journal
                .iter()
                .skip(cursor as usize)
                .take(PAGE_SIZE as usize)
                .cloned()
                .collect(),
        })
    }

    async fn child_registered(
        &self,
        _parent: &SessionId,
        _agent: &AgentId,
        _deadline: Instant,
    ) -> Result<bool, Failure> {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.registered)
    }
}

fn spawn_wait_options() -> Options {
    Options::parse(
        "agent",
        &["wait", "session-parent", "agent-investigation"].map(str::to_owned),
    )
    .unwrap_or_else(|_| panic!("wait options"))
}

fn wait_envelope(session: &str, seq: u64, payload: EventPayload) -> RawEnvelope {
    use haider_protocol::envelope::{EventEnvelope, PromptRender, RenderTargets, SCHEMA_VERSION};
    use haider_protocol::ids::{DeviceId, EventId, RunId};
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("{session}-{seq}")),
        seq,
        session_id: SessionId::new(session),
        branch_id: None,
        run_id: Some(RunId::new("run-child")),
        agent_id: None,
        device_id: DeviceId::new("test-device"),
        authority_epoch: 0,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(payload).expect("payload").into(),
    }
}

fn pending_spawn_observer(publication: Option<Instant>, background: bool) -> PendingSpawnObserver {
    let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/agent_spawn.json"))
        .expect("manifest fixture");
    let mut manifest: AgentManifest =
        serde_json::from_value(fixture["result"]["manifest"].clone()).expect("manifest");
    manifest.coordinates.as_mut().expect("coordinates")["background"] = json!(background);
    PendingSpawnObserver {
        registered: true,
        publication,
        parent: vec![wait_envelope(
            "session-parent",
            1,
            EventPayload::AgentSpawned(manifest),
        )],
        child: vec![wait_envelope(
            "session-child",
            1,
            EventPayload::RunState(RunState::Done),
        )],
        lookups: Default::default(),
        child_reads: Default::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn wait_resolves_committed_child_after_spawn_publication() {
    for background in [false, true] {
        for cancelled in [false, true] {
            let started = Instant::now();
            let mut observer =
                pending_spawn_observer(Some(started + Duration::from_millis(150)), background);
            let state = if cancelled {
                RunState::Cancelled
            } else {
                RunState::Done
            };
            observer.child[0] = wait_envelope("session-child", 1, EventPayload::RunState(state));
            if !background {
                observer.parent.push(wait_envelope(
                    "session-parent",
                    2,
                    EventPayload::Item(ItemEvent::Completed {
                        item_id: haider_protocol::ids::ItemId::new("child-result"),
                        item: TurnItem::ChildResult {
                            report: ChildReport {
                                agent: AgentId::new("agent-investigation"),
                                summary: "durable report".into(),
                                verified: if cancelled {
                                    ReportVerification::Red
                                } else {
                                    ReportVerification::Verified
                                },
                                workspace_revision: None,
                            },
                        },
                    }),
                ));
            }
            let result = wait(
                &observer,
                &spawn_wait_options(),
                started + Duration::from_secs(1),
            )
            .await;
            let document = if cancelled {
                let failure = result.expect_err("cancelled child");
                assert_eq!(failure.exit, 130);
                assert_eq!(failure.code, "child_cancelled");
                failure.result
            } else {
                let (document, exit) = result
                    .unwrap_or_else(|failure| panic!("{}: {}", failure.code, failure.message));
                assert_eq!(exit, 0);
                document
            };
            assert_eq!(document["child_session_id"], "session-child");
            assert_eq!(
                document["report_source"],
                if background {
                    "child_journal"
                } else {
                    "child_result"
                }
            );
            assert_eq!(Instant::now() - started, Duration::from_millis(150));
            assert_eq!(
                observer.lookups.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                observer
                    .child_reads
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn wait_unknown_or_nonchild_fails_without_observation_delay() {
    let started = Instant::now();
    let mut observer = pending_spawn_observer(None, true);
    observer.registered = false;
    let failure = wait(
        &observer,
        &spawn_wait_options(),
        started + Duration::from_secs(30),
    )
    .await
    .expect_err("not owned");
    assert_eq!(failure.code, "not_found");
    assert_eq!(failure.exit, 70);
    assert_eq!(
        Instant::now(),
        started,
        "non-child must fail before polling"
    );
    assert_eq!(
        observer
            .child_reads
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn wait_pending_spawn_preserves_observation_deadline() {
    for publication_ms in [None, Some(150)] {
        let started = Instant::now();
        let mut observer = pending_spawn_observer(
            publication_ms.map(|ms| started + Duration::from_millis(ms)),
            true,
        );
        observer.child.clear();
        let failure = wait(
            &observer,
            &spawn_wait_options(),
            started + Duration::from_millis(200),
        )
        .await
        .expect_err("deadline");
        assert_eq!(failure.code, "timeout");
        assert_eq!(failure.exit, 124);
        assert!(failure.retryable);
        assert_eq!(Instant::now() - started, Duration::from_millis(200));
        assert_eq!(failure.result["agent_id"], "agent-investigation");
        assert_eq!(
            failure
                .result
                .get("child_session_id")
                .and_then(Value::as_str),
            publication_ms.map(|_| "session-child")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn wait_replays_spawn_beyond_first_page_without_lookup() {
    let started = Instant::now();
    let mut observer = pending_spawn_observer(Some(started), true);
    // Legacy journal-only children need no delegation lookup or new feature.
    observer.registered = false;
    let mut spawn = observer.parent.remove(0);
    observer.parent = (1..=PAGE_SIZE)
        .map(|seq| {
            wait_envelope(
                "session-parent",
                seq,
                EventPayload::RunState(RunState::Thinking),
            )
        })
        .collect();
    spawn.seq = PAGE_SIZE + 1;
    observer.parent.push(spawn);
    let result = wait(
        &observer,
        &spawn_wait_options(),
        started + Duration::from_secs(1),
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(
        observer.lookups.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(Instant::now(), started);
}
