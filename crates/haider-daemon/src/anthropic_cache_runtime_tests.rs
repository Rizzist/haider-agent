#![allow(clippy::expect_used)]

//! Lane 973-anthropic-cache: per-request Anthropic prompt-cache accounting
//! through the production daemon path (session hub, worker, prompt-history
//! compiler, actor, fs_read tool, compaction service and the real Anthropic
//! HTTP adapter) against the loopback recording fake. The fake writes only at
//! `cache_control` markers and reads within Anthropic's 20-position lookback,
//! so every hit is earned by the bytes Haider actually sent.
//!
//! Each request is classified against the one before it:
//! - reusable prefix: the previous request's history up to its newest marker,
//!   cut at its request-local snapshot (the volatile context the daemon
//!   splices before the current user; a later turn never resends it);
//! - rewrite: this request does not resend that reusable prefix byte-for-byte
//!   (a compaction or trim changed history);
//! - bust: it does resend it, but reads less than its cached size;
//! - missed: it resends that prefix but reads less than an entry it could
//!   have matched anywhere.
//!
//! Unchanged content must never bust or miss, and history may be rewritten
//! once per compaction. Units are the fake's deterministic byte/4 estimates.

use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::worker::{ProviderFactory, ResolvedTurnProvider, WorkerDependencies, WorkerManager};
use haider_accounts::{MemoryVault, Vault};
use haider_core::{
    SessionCreateCommand, SqliteStoreHandle, StoreHandle, TurnAcceptCommand,
    TurnAdmissionDisposition,
};
use haider_protocol::DeliveryMode;
use haider_protocol::EventPayload;
use haider_protocol::error::{ErrorCode, HaiderError};
use haider_protocol::ids::{CredentialAlias, DeviceId, EventId, RunId, SessionId};
use haider_protocol::session::SessionMetadataV1;
use haider_protocol::state::RunState;
use haider_provider::prompt_cache_fake::{self as fake, FakeReply, RecordingCacheHttp};
use haider_provider::{AnthropicProvider, Provider};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::time::{Duration, timeout};

const MODEL: &str = "claude-fable-5-1";
/// Upper bound on journal events read back by these fixtures.
const JOURNAL_PAGE: usize = 200_000;
const TURN_TAG: &str = "[[cache-turn=";
/// Opening words of the daemon's compaction summary instruction.
const COMPACTION_INSTRUCTION_PREFIX: &str = "Summarize the preceding conversation";

struct AnthropicFactory {
    provider: Arc<dyn Provider>,
    alias: CredentialAlias,
    /// Zero means an unknown window (no context policy).
    context_window: Arc<std::sync::atomic::AtomicU64>,
}

#[async_trait::async_trait]
impl ProviderFactory for AnthropicFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: Arc::clone(&self.provider),
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: Some(
                self.context_window
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .filter(|window| *window > 0),
            account_alias: Some(self.alias.as_str().to_owned()),
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}

/// Tool-round batch sizes for each tagged user turn.
type TurnPlan = Arc<dyn Fn(usize) -> Vec<usize> + Send + Sync>;

fn turn_tag(turn: usize) -> String {
    format!("{TURN_TAG}{turn}]]")
}

fn text_blocks(message: &Value) -> Vec<&str> {
    match &message["content"] {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// Finds the most recent tagged user turn.
fn latest_turn(messages: &[Value]) -> Option<usize> {
    messages.iter().rev().find_map(|message| {
        (message["role"] == "user")
            .then(|| {
                text_blocks(message).into_iter().find_map(|text| {
                    let start = text.find(TURN_TAG)? + TURN_TAG.len();
                    let end = text[start..].find("]]")? + start;
                    text[start..end].parse::<usize>().ok()
                })
            })
            .flatten()
    })
}

/// Tool rounds are counted per turn by the fake itself, so a history rewrite
/// (compaction) cannot make the script repeat or skip a round.
fn responder(
    files: Vec<PathBuf>,
    plan: TurnPlan,
) -> haider_provider::prompt_cache_fake::FakeResponder {
    let mut emitted = std::collections::HashMap::<usize, usize>::new();
    Box::new(move |_, body| {
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let last = messages.last().cloned().unwrap_or(Value::Null);
        if text_blocks(&last)
            .iter()
            .any(|text| text.contains(COMPACTION_INSTRUCTION_PREFIX))
        {
            // Different covered histories produce different summaries, so
            // repeated compactions cannot gain accidental identical-text hits.
            let digest = fake::hash(&fake::neutral(body));
            return FakeReply::Text(format!(
                "Synthetic compaction summary for {digest}: earlier turns read fixture files and finished."
            ));
        }
        let Some(turn) = latest_turn(&messages) else {
            return FakeReply::Text("untagged".into());
        };
        let rounds = emitted.entry(turn).or_default();
        let batches = plan(turn);
        let Some(size) = batches.get(*rounds).copied() else {
            return FakeReply::Text(format!("Turn {turn} complete."));
        };
        let round = *rounds;
        *rounds += 1;
        FakeReply::ToolCalls(
            (0..size)
                .map(|call| {
                    let file = &files[(turn + round + call) % files.len()];
                    json!({
                        "id": format!("toolu_t{turn}_r{round}_c{call}"),
                        "name": "fs_read",
                        "input": {"path": file.to_string_lossy()},
                    })
                })
                .collect(),
        )
    })
}

struct CacheWorld {
    root: tempfile::TempDir,
    /// Keeps the fixture workspace alive for the session's lifetime.
    _workspace: tempfile::TempDir,
    store: Option<SqliteStoreHandle>,
    hub: Option<SessionHub>,
    manager: Option<WorkerManager>,
    factory: Arc<AnthropicFactory>,
    session_id: SessionId,
    device_id: DeviceId,
    fake: RecordingCacheHttp,
    /// Request ordinals at which each logical event started.
    marks: Vec<(usize, String)>,
    discovery: bool,
}

fn seed_files(workspace: &Path, count: usize) -> Vec<PathBuf> {
    // AHRB economy-shaped seeds: five context files of growing size.
    let names = ["alpha", "bravo", "charlie", "delta", "echo"];
    (0..count)
        .map(|index| {
            let name = names[index % names.len()];
            let filename = if count == names.len() {
                format!("context-{name}.txt")
            } else {
                format!("context-{index:03}-{name}.txt")
            };
            let path = workspace.join(filename);
            let line = format!("{name} architecture notes, constraints and expected outputs\n");
            std::fs::write(&path, line.repeat(12 + (index % names.len()) * 10))
                .expect("seed fixture");
            std::fs::canonicalize(path).expect("canonical fixture")
        })
        .collect()
}

fn start_manager(
    hub: &SessionHub,
    factory: &Arc<AnthropicFactory>,
    discovery: bool,
) -> WorkerManager {
    let dependencies = if discovery {
        crate::worker::DaemonDependencies::default()
            .with_tool_capability_profile(haider_core::ToolCapabilityProfile::HeadlessCoding)
    } else {
        crate::worker::DaemonDependencies::default()
            .with_tool_exposure(Some(vec!["fs_read".into()]))
    };
    let manager = WorkerManager::start(
        hub.clone(),
        WorkerDependencies {
            diagnostics: None,
            provider_factory: Arc::clone(factory) as Arc<dyn ProviderFactory>,
            tool_factory: dependencies.tool_factory,
            delegation: None,
            web_search: None,
        },
        false,
    );
    hub.install_worker_manager(manager.handle())
        .expect("install manager");
    manager
}

impl CacheWorld {
    async fn boot(label: &str, plan: TurnPlan) -> Self {
        Self::boot_with(label, plan, false).await
    }

    async fn boot_with(label: &str, plan: TurnPlan, fast: bool) -> Self {
        Self::boot_with_files(label, plan, fast, 5).await
    }

    async fn boot_with_files(label: &str, plan: TurnPlan, fast: bool, files: usize) -> Self {
        Self::boot_with_catalog(label, plan, fast, files, false).await
    }

    async fn boot_with_catalog(
        label: &str,
        plan: TurnPlan,
        fast: bool,
        files: usize,
        discovery: bool,
    ) -> Self {
        let root = tempfile::tempdir().expect("profile");
        let workspace = tempfile::tempdir().expect("workspace");
        let files = seed_files(workspace.path(), files);
        let mut respond = responder(files, plan);
        let mut discoveries = 0;
        let fake = RecordingCacheHttp::start_responding(Box::new(move |ordinal, body| {
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            if discovery && latest_turn(&messages) == Some(1) && discoveries < 2 {
                discoveries += 1;
                return FakeReply::ToolCalls(vec![json!({
                    "id": format!("toolu_discovery_{discoveries}"),
                    "name": "list_tools",
                    "input": {"filter": "todo_write"},
                })]);
            }
            respond(ordinal, body)
        }))
        .await;
        let vault = MemoryVault::new();
        let alias = CredentialAlias::new("synthetic-cache-runtime");
        vault
            .put(&alias, b"synthetic-test-key")
            .expect("synthetic credential");
        let provider: Arc<dyn Provider> = Arc::new(
            AnthropicProvider::new(vault.resolve(&alias).expect("handle"), MODEL)
                .expect("adapter")
                .with_account(alias.clone())
                .with_api_url(&fake.url),
        );
        let factory = Arc::new(AnthropicFactory {
            provider,
            alias,
            context_window: Arc::default(),
        });
        let store = SqliteStoreHandle::open(root.path()).await.expect("store");
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        let manager = start_manager(&hub, &factory, discovery);
        let session_id = SessionId::new(format!("{label}-session"));
        let device_id = DeviceId::new(format!("{label}-device"));
        hub.create_internal_session(SessionCreateCommand {
            resolved_model: None,
            command_id: format!("create-{label}"),
            request_digest: format!("create-{label}-digest"),
            request_json: format!(r#"{{"session":"{label}"}}"#),
            session_id: session_id.clone(),
            cwd: std::fs::canonicalize(workspace.path())
                .expect("canonical workspace")
                .to_string_lossy()
                .into_owned(),
            provider: "anthropic".into(),
            model_catalog_key: None,
            model: MODEL.into(),
            max_tokens: 1024,
            max_tokens_source: None,
            permission_overrides: None,
            effort: None,
            fast,
            cache_policy: Default::default(),
            system_prompt_version: crate::worker::SystemPromptBuilder::VERSION.into(),
            event_id: EventId::new(format!("created-{label}")),
            device_id: device_id.clone(),
        })
        .await
        .expect("create session");
        Self {
            root,
            _workspace: workspace,
            store: Some(store),
            hub: Some(hub),
            manager: Some(manager),
            factory,
            session_id,
            device_id,
            fake,
            marks: Vec::new(),
            discovery,
        }
    }

    fn request_count(&self) -> usize {
        self.fake.records.lock().expect("records").len()
    }

    fn mark(&mut self, label: impl Into<String>) {
        let ordinal = self.request_count();
        self.marks.push((ordinal, label.into()));
    }

    async fn run_turn(&mut self, turn: usize, text: &str) {
        self.mark(format!("turn-{turn}"));
        let after_seq = self
            .store()
            .latest_seq(&self.session_id)
            .await
            .expect("journal head");
        let run_id = RunId::new(format!("cache-turn-{turn}"));
        let accepted = self
            .hub()
            .accept_internal_turn(TurnAcceptCommand {
                command_id: format!("submit-{turn}"),
                request_digest: format!("submit-{turn}-digest"),
                request_json: format!(r#"{{"turn":{turn}}}"#),
                session_id: self.session_id.clone(),
                worker_generation: self.store().worker_generation(),
                run_id: run_id.clone(),
                agent_id: None,
                branch_id: None,
                text: format!("{} {text}", turn_tag(turn)),
                attachments: Vec::new(),
                mode: DeliveryMode::Queue,
                queued_event_id: EventId::new(format!("turn-{turn}-queued")),
                user_event_id: EventId::new(format!("turn-{turn}-user")),
                active_event_id: EventId::new(format!("turn-{turn}-active")),
                device_id: self.device_id.clone(),
            })
            .await
            .expect("accept turn");
        let disposition = format!("{:?}", accepted.disposition);
        if accepted.disposition == TurnAdmissionDisposition::Started {
            self.manager()
                .handle()
                .submit(accepted)
                .await
                .expect("submit turn");
        }
        self.await_terminal(&run_id, &disposition, after_seq).await;
    }

    async fn await_terminal(&self, run_id: &RunId, disposition: &str, after_seq: u64) {
        let state = timeout(Duration::from_secs(60), async {
            let mut cursor = after_seq;
            loop {
                let events = self
                    .store()
                    .read(&self.session_id, cursor, JOURNAL_PAGE)
                    .await
                    .expect("read journal");
                if let Some(last) = events.last() {
                    cursor = last.seq;
                }
                let terminal = events.iter().rev().find_map(|event| {
                    if event.run_id.as_ref() != Some(run_id) {
                        return None;
                    }
                    match event.payload.decode_event().ok()? {
                        EventPayload::RunState(
                            state @ (RunState::Done | RunState::Errored | RunState::Cancelled),
                        ) => Some(state),
                        _ => None,
                    }
                });
                if let Some(state) = terminal {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        if state.as_ref().is_ok_and(|state| *state == RunState::Done) {
            return;
        }
        // Keep the requests and the run's journal tail for diagnosis.
        let label = format!("failed-{}-{run_id}", self.session_id);
        report(&label, self);
        let tail = self.run_events(run_id).await;
        save(&format!("{label}-events.json"), &json!(tail));
        panic!("run {run_id} (admission {disposition}) ended {state:?}; journal tail: {tail:#?}");
    }

    /// The last journal events of one run, payloads truncated.
    async fn run_events(&self, run_id: &RunId) -> Vec<String> {
        let events = self
            .store()
            .read(&self.session_id, 0, JOURNAL_PAGE)
            .await
            .expect("read journal");
        let mut tail = events
            .iter()
            .filter(|event| event.run_id.as_ref() == Some(run_id))
            .map(|event| {
                event
                    .payload
                    .to_string()
                    .chars()
                    .take(600)
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let keep = tail.len().saturating_sub(25);
        tail.drain(..keep);
        tail
    }

    async fn compact(&mut self, label: &str) {
        self.mark(format!("compaction-{label}"));
        let after_seq = self
            .store()
            .latest_seq(&self.session_id)
            .await
            .expect("journal head");
        let mut attempt = 0;
        loop {
            match self
                .manager()
                .handle()
                .compact(
                    self.session_id.clone(),
                    format!("compact-{label}"),
                    self.store().worker_generation(),
                    None,
                )
                .await
            {
                Ok(_) => break,
                // The journal's Done fact lands a beat before the worker's
                // turn slot is released.
                Err(error) if error.code == ErrorCode::Busy && attempt < 200 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("compaction {label}: {error:?}"),
            }
        }
        // Wait for the summary request and the committed summary node.
        timeout(Duration::from_secs(60), async {
            let mut cursor = after_seq;
            loop {
                let events = self
                    .store()
                    .read(&self.session_id, cursor, JOURNAL_PAGE)
                    .await
                    .expect("read journal");
                if let Some(last) = events.last() {
                    cursor = last.seq;
                }
                if events.iter().any(|event| {
                    event.payload.decode_event().is_ok_and(|payload| {
                        matches!(
                            payload,
                            EventPayload::NodeCommitted(haider_protocol::history::TreeNode {
                                kind: haider_protocol::history::NodeKind::Compaction { .. },
                                ..
                            })
                        )
                    })
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("compaction commits");
    }

    /// Daemon restart: drain the worker manager, reopen the same SQLite
    /// profile and start a fresh hub and manager over the same journal.
    async fn restart(&mut self, label: &str) {
        self.mark(format!("restart-{label}"));
        self.manager
            .take()
            .expect("running manager")
            .shutdown()
            .await
            .expect("drain manager");
        // Release every handle on the profile before reopening it.
        if let Some(hub) = self.hub.take() {
            hub.shutdown().await.expect("hub shutdown");
        }
        if let Some(store) = self.store.take() {
            store.close().await.expect("store close");
        }
        let mut attempt = 0;
        let store = loop {
            match SqliteStoreHandle::open(self.root.path()).await {
                Ok(store) => break store,
                Err(error) if error.code == ErrorCode::StoreLocked && attempt < 500 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("reopen store: {error:?}"),
            }
        };
        let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
        self.manager = Some(start_manager(&hub, &self.factory, self.discovery));
        self.store = Some(store);
        self.hub = Some(hub);
    }

    fn store(&self) -> &SqliteStoreHandle {
        self.store.as_ref().expect("open store")
    }

    fn hub(&self) -> &SessionHub {
        self.hub.as_ref().expect("running hub")
    }

    fn manager(&self) -> &WorkerManager {
        self.manager.as_ref().expect("running manager")
    }

    /// The daemon's own estimate for its latest request (context footprint).
    async fn latest_used_tokens(&self) -> Option<u64> {
        let events = self
            .store()
            .read(&self.session_id, 0, JOURNAL_PAGE)
            .await
            .expect("read journal");
        events
            .iter()
            .rev()
            .find_map(|event| match event.payload.decode_event().ok()? {
                EventPayload::Item(haider_protocol::item::ItemEvent::Completed {
                    item: haider_protocol::item::TurnItem::Extension { kind, data },
                    ..
                }) if kind == haider_protocol::context::CONTEXT_FOOTPRINT_EXTENSION_KIND => {
                    data["used_tokens"].as_u64()
                }
                _ => None,
            })
    }

    fn records(&self) -> Vec<Value> {
        self.fake.records.lock().expect("records").clone()
    }
}

/// Classified per-request accounting (see the module docs).
struct Summary {
    rows: Vec<Value>,
    /// Unchanged durable content that was resent but not read.
    busts: Vec<usize>,
    /// Requests that did not resend the previous request's durable prefix.
    rewrites: Vec<usize>,
    /// Requests that resent the reusable prefix yet read below an entry
    /// they could have matched.
    missed: Vec<usize>,
}

fn message_has_text(message: &Value, needle: &str) -> bool {
    text_blocks(message)
        .iter()
        .any(|text| text.contains(needle))
}

fn is_tool_result(message: &Value) -> bool {
    message["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
}

/// Index of the request-local snapshot spliced before the current user (or
/// before a compaction instruction), when present.
fn snapshot_index(messages: &[Value]) -> Option<usize> {
    let anchor = if messages
        .last()
        .is_some_and(|message| message_has_text(message, COMPACTION_INSTRUCTION_PREFIX))
    {
        messages.len().checked_sub(1)?
    } else {
        messages
            .iter()
            .rposition(|message| message["role"] == "user" && message_has_text(message, TURN_TAG))?
    };
    let candidate = anchor.checked_sub(1)?;
    let message = &messages[candidate];
    (message["role"] == "user"
        && !message_has_text(message, TURN_TAG)
        && !is_tool_result(message)
        && !text_blocks(message).is_empty())
    .then_some(candidate)
}

fn newest_marker_end(messages: &[Value]) -> usize {
    messages
        .iter()
        .rposition(|message| {
            message["content"].as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("cache_control").is_some())
            })
        })
        .map_or(0, |index| index + 1)
}

fn units_at(usage: &Value, end: usize) -> u64 {
    if end == 0 {
        return usage["header_units"].as_u64().unwrap_or(0);
    }
    usage["message_end_units"][end - 1]
        .as_u64()
        .expect("message units")
}

fn completed_read_ids(records: &[Value], turn: usize) -> std::collections::HashSet<&str> {
    let prefix = format!("toolu_t{turn}_");
    records
        .iter()
        .filter_map(|record| record["body"]["messages"].as_array())
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block["tool_use_id"].as_str())
        .filter(|call_id| call_id.starts_with(prefix.as_str()))
        .collect()
}

/// What the classifier keeps from the preceding request.
struct PreviousRequest {
    /// Request body without cache controls.
    body: Value,
    usage: Value,
    /// Exclusive end of the newest marked message.
    marker_end: usize,
    snapshot: Option<usize>,
    /// Read plus creation units.
    cached_end: u64,
}

fn tabulate(records: &[Value], marks: &[(usize, String)]) -> Summary {
    let mut summary = Summary {
        rows: Vec::new(),
        busts: Vec::new(),
        rewrites: Vec::new(),
        missed: Vec::new(),
    };
    let mut previous: Option<PreviousRequest> = None;
    for (ordinal, record) in records.iter().enumerate() {
        let usage = &record["usage"];
        let read = usage["read"].as_u64().expect("read");
        let write = usage["write"].as_u64().expect("write");
        let ideal = usage["ideal"].as_u64().expect("ideal");
        let logical = usage["logical"].as_u64().expect("logical");
        let body = fake::neutral(&record["body"]);
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let raw_messages = record["body"]["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let tool_results = messages
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .collect::<Vec<_>>();
        let tool_errors = tool_results
            .iter()
            .filter(|block| block["is_error"] == true)
            .count();
        let fixture_read = tool_results
            .iter()
            .any(|block| block["content"].to_string().contains("architecture notes"));
        let snapshot = snapshot_index(&messages);
        let marker_end = newest_marker_end(&raw_messages);
        let (mut rewrite, mut bust) = (false, false);
        let (mut previous_reusable, mut previous_end, mut snapshot_rewrite) = (0, 0, 0);
        if let Some(PreviousRequest {
            body: previous_body,
            usage: previous_usage,
            marker_end: previous_marker_end,
            snapshot: previous_snapshot,
            cached_end,
        }) = previous.as_ref()
        {
            previous_end = *cached_end;
            let previous_messages = previous_body["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let resends = |end: usize| {
                previous_body["tools"] == body["tools"]
                    && previous_body["system"] == body["system"]
                    && messages.len() >= end
                    && previous_messages[..end] == messages[..end]
            };
            // The whole previous marked prefix when it is resent (same turn,
            // same snapshot); otherwise only its part before the snapshot.
            let reusable_end = if resends(*previous_marker_end) {
                Some(*previous_marker_end)
            } else {
                let cut = (*previous_marker_end).min(previous_snapshot.unwrap_or(usize::MAX));
                resends(cut).then_some(cut)
            };
            match reusable_end {
                Some(end) => {
                    previous_reusable = units_at(previous_usage, end);
                    bust = read < previous_reusable;
                    snapshot_rewrite = previous_end.saturating_sub(previous_reusable);
                }
                None => rewrite = true,
            }
        }
        let missed = !rewrite && read < ideal;
        if rewrite {
            summary.rewrites.push(ordinal);
        }
        if bust {
            summary.busts.push(ordinal);
        }
        if missed {
            summary.missed.push(ordinal);
        }
        let event = marks
            .iter()
            .rev()
            .find(|(start, _)| *start <= ordinal)
            .map_or("start", |(_, label)| label.as_str());
        let markers = record["body"]
            .to_string()
            .matches("\"cache_control\"")
            .count();
        summary.rows.push(json!({
            "ordinal": ordinal,
            "event": event,
            "reply": record["reply"],
            "messages": messages.len(),
            "snapshot_index": snapshot,
            "markers": markers,
            "tool_errors": tool_errors,
            "fixture_read": fixture_read,
            "logical": logical,
            "read": read,
            "ideal": ideal,
            "write": write,
            "fresh": logical - read - write,
            "previous_cached_end": previous_end,
            "previous_reusable": previous_reusable,
            // Content cached by the previous request only behind its
            // request-local snapshot, so it is written again here.
            "snapshot_rewrite": snapshot_rewrite,
            "legacy_bust": ordinal > 0 && read < previous_end,
            "rewrite": rewrite,
            "bust": bust,
            "missed": missed,
            "missed_after_rewrite": rewrite && read < ideal,
        }));
        previous = Some(PreviousRequest {
            body,
            usage: usage.clone(),
            marker_end,
            snapshot,
            cached_end: read + write,
        });
    }
    summary
}

fn save(name: &str, value: &Value) {
    if let Some(directory) = std::env::var_os("HAIDER_CACHE_EVIDENCE_DIR") {
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("evidence directory");
        std::fs::write(
            directory.join(name),
            serde_json::to_vec_pretty(value).expect("evidence JSON"),
        )
        .expect("save evidence");
    }
}

fn report(name: &str, world: &CacheWorld) -> Summary {
    let records = world.records();
    let summary = tabulate(&records, &world.marks);
    let total = |key: &str| {
        records
            .iter()
            .map(|record| record["usage"][key].as_u64().unwrap_or(0))
            .sum::<u64>()
    };
    save(
        &format!("{name}.json"),
        &json!({
            "scenario": name,
            "requests": summary.rows.len(),
            "marks": &world.marks,
            "busts": &summary.busts,
            "rewrites": &summary.rewrites,
            "missed": &summary.missed,
            "legacy_busts": summary.rows.iter().filter(|row| row["legacy_bust"] == true).map(|row| row["ordinal"].clone()).collect::<Vec<_>>(),
            "totals": {
                "logical": total("logical"),
                "read": total("read"),
                "write": total("write"),
                "snapshot_rewrite": summary.rows.iter().map(|row| row["snapshot_rewrite"].as_u64().unwrap_or(0)).sum::<u64>(),
            },
            "rows": &summary.rows,
        }),
    );
    save(&format!("{name}-requests.json"), &Value::Array(records));
    summary
}

fn assert_no_unchanged_busts(summary: &Summary) {
    assert!(
        summary.rows.iter().all(|row| row["tool_errors"] == 0),
        "fixture tools must succeed"
    );
    assert!(
        summary.rows.iter().any(|row| row["fixture_read"] == true),
        "actual fixture contents must reach the provider"
    );
    assert!(
        summary.missed.is_empty(),
        "missed reads at {:?}",
        summary.missed
    );
    assert!(
        summary.busts.is_empty(),
        "unchanged durable content re-written at {:?}",
        summary.busts
    );
}

fn assert_cold_then_warm(rows: &[Value]) {
    assert_eq!(rows[0]["read"], 0, "cold first request");
    assert!(
        rows[0]["write"].as_u64().expect("write") > 0,
        "first request writes"
    );
    for row in &rows[1..] {
        assert!(
            row["read"].as_u64().expect("read") > 0,
            "warm request {row}"
        );
    }
}

/// AHRB economy shape: one task, eight primary requests, 17 fs_read calls in
/// batches 5/5/3/1/1/1/1, then the closing answer.
#[tokio::test]
async fn anthropic_cache_ahrb_eight_request_task_has_no_busts() {
    let mut world = CacheWorld::boot("ahrb8", Arc::new(|_| vec![5, 5, 3, 1, 1, 1, 1])).await;
    world
        .run_turn(0, "Complete the standardized harness-economy task.")
        .await;
    let summary = report("ahrb-8-request-task", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 8);
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    assert!(
        summary.rewrites.is_empty(),
        "rewrites at {:?}",
        summary.rewrites
    );
    assert!(
        summary.rows.iter().all(|row| row["legacy_bust"] == false),
        "one turn never loses cached content"
    );
}

/// Eight accepted user turns, each with one to three growing tool reads.
#[tokio::test]
async fn anthropic_cache_eight_turn_session_has_no_busts() {
    let mut world = CacheWorld::boot("turns8", Arc::new(|turn| vec![1 + turn % 3])).await;
    for turn in 0..8 {
        world
            .run_turn(turn, &format!("Read the fixtures for step {turn}."))
            .await;
    }
    let summary = report("eight-turn-session", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 16);
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    assert!(
        summary.rewrites.is_empty(),
        "rewrites at {:?}",
        summary.rewrites
    );
}

/// A cached headless catalog changes once when discovery promotes a tool.
/// Repeating discovery, installing the next turn's catalog and reopening the
/// daemon must retain the promoted schemas and the durable cache breakpoints.
/// Twelve tool rounds exceed the twenty-block lookup window before the next turn.
#[tokio::test]
async fn anthropic_cache_discovery_turn_busts_only_when_tools_change() {
    let mut world = CacheWorld::boot_with_catalog(
        "discovery",
        Arc::new(|turn| vec![1; if turn == 1 { 12 } else { 1 }]),
        false,
        5,
        true,
    )
    .await;
    for turn in 0..4 {
        if turn == 3 {
            world.restart("after-discovery").await;
        }
        world
            .run_turn(turn, "Read a fixture; discover task tracking on step one.")
            .await;
    }
    let summary = report("discovery-turn", &world);
    world.fake.task.abort();
    let records = world.records();
    assert_eq!(records.len(), 21, "fifteen reads plus two discovery rounds");
    for turn in 0..4 {
        assert_eq!(
            completed_read_ids(&records, turn).len(),
            if turn == 1 { 12 } else { 1 },
            "turn {turn}"
        );
    }
    let names = |ordinal: usize| {
        records[ordinal]["body"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(0).len(), 8, "headless initial pack");
    assert!(!names(0).contains(&"todo_write"));
    assert!(!names(0).contains(&"task_outcome"));
    assert!(
        names(3).contains(&"todo_write"),
        "discovery must promote the tool"
    );
    // Marker placement can yield the tool slot to a third history anchor.
    // Compare the actual definitions separately from those placement controls.
    let definitions = records
        .iter()
        .map(|record| fake::neutral(&record["body"])["tools"].clone())
        .collect::<Vec<_>>();
    let changes = (1..records.len())
        .filter(|index| definitions[index - 1] != definitions[*index])
        .collect::<Vec<_>>();
    assert_eq!(changes, vec![3], "one actual tool-list change");
    assert_eq!(
        summary.rewrites, changes,
        "no extra prefix change from catalog setup"
    );
    assert_no_unchanged_busts(&summary);
    assert_eq!(
        summary.rows[3]["read"], 0,
        "changed tool schemas bust the prefix once"
    );
    assert!(
        summary
            .rows
            .iter()
            .skip(4)
            .all(|row| row["read"].as_u64().unwrap_or(0) > 0)
    );
    assert_eq!(
        summary
            .rows
            .iter()
            .skip(1)
            .filter(|row| row["read"] == 0)
            .count(),
        1
    );
    for id in ["toolu_discovery_1", "toolu_discovery_2"] {
        assert!(
            records
                .iter()
                .flat_map(|record| record["body"]["messages"].as_array().into_iter().flatten())
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .any(|block| block["tool_use_id"] == id && block["is_error"] != true),
            "successful discovery result {id} must reach the provider"
        );
    }
}

/// Long tool loops: each turn spans more than Anthropic's 20-block lookback,
/// so the next turn can reuse the durable history only through an entry the
/// previous turn wrote exactly at its pre-snapshot boundary.
#[tokio::test]
async fn anthropic_cache_long_tool_loop_turns_reuse_durable_history() {
    let mut world = CacheWorld::boot("loops4", Arc::new(|_| vec![1; 12])).await;
    for turn in 0..4 {
        world
            .run_turn(turn, &format!("Walk every fixture, pass {turn}."))
            .await;
    }
    let summary = report("long-tool-loop-turns", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 4 * 13);
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    assert!(
        summary.rewrites.is_empty(),
        "rewrites at {:?}",
        summary.rewrites
    );
}

/// Forty turns with one manual compaction after turn 20 and a daemon restart
/// after turn 30: exactly one history rewrite (the first post-compaction
/// request) and no other loss of unchanged content.
#[tokio::test]
async fn anthropic_cache_forty_turn_session_busts_once_per_compaction() {
    let mut world = CacheWorld::boot("long40", Arc::new(|_| vec![1])).await;
    for turn in 0..40 {
        if turn == 20 {
            world.compact("after-20").await;
        }
        if turn == 30 {
            world.restart("after-30").await;
        }
        world
            .run_turn(turn, &format!("Continue the long task, step {turn}."))
            .await;
    }
    let summary = report("forty-turn-session", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 40 * 2 + 1);
    let records = world.records();
    for turn in 0..40 {
        assert_eq!(completed_read_ids(&records, turn).len(), 1, "turn {turn}");
    }
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    assert_eq!(
        summary.rewrites.len(),
        1,
        "one rewrite for one compaction; rewrites at {:?}",
        summary.rewrites
    );
    let rewrite = summary.rewrites[0];
    assert_eq!(
        summary.rows[rewrite - 1]["reply"],
        "text",
        "the rewrite follows the compaction summary request"
    );
}

/// Fast mode enables structural trimming of stale tool pairs. Once the
/// session crosses the trim threshold, each later turn ages one more pair
/// into the stale set; an unbatched trim would rewrite the prefix every turn.
#[tokio::test]
async fn anthropic_cache_fast_mode_structural_trim_accounting() {
    let mut world = CacheWorld::boot_with("trim40", Arc::new(|_| vec![1]), true).await;
    let mut trim_from = None;
    let mut restart_at = None;
    for turn in 0..40 {
        if turn == 27 {
            // Size the window from the daemon's own estimate so the 60%
            // structural tier is crossed here and the 85% summary tier stays
            // out of reach for the remaining turns.
            let used = world.latest_used_tokens().await.expect("context footprint");
            world
                .factory
                .context_window
                .store(used * 100 / 65, std::sync::atomic::Ordering::SeqCst);
            trim_from = Some(world.request_count());
            world.mark("window-set");
        }
        if turn == 36 {
            restart_at = Some(world.request_count());
            world.restart("after-structural-trim").await;
        }
        world
            .run_turn(turn, &format!("Continue the fast task, step {turn}."))
            .await;
    }
    let summary = report("fast-structural-trim-session", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 40 * 2);
    let records = world.records();
    for turn in 0..40 {
        assert_eq!(completed_read_ids(&records, turn).len(), 1, "turn {turn}");
    }
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    let restart_at = restart_at.expect("restart after trim");
    assert!(
        summary.rewrites.iter().any(|ordinal| *ordinal < restart_at),
        "the restart must follow an actual structural rewrite"
    );
    assert!(
        !summary.rewrites.contains(&restart_at),
        "reopening the trimmed journal must not rewrite history again"
    );
    let trim_from = trim_from.expect("window set");
    assert!(
        summary.rewrites.iter().all(|ordinal| *ordinal >= trim_from),
        "no rewrite before the trim threshold: {:?}",
        summary.rewrites
    );
    // Thirteen turns past the threshold: trims are batched, so history is
    // rewritten at most once per batch (12 tier-one or 6 tier-two pairs),
    // never once per turn.
    assert!(
        !summary.rewrites.is_empty() && summary.rewrites.len() <= 2,
        "structural trims must run, batched; history rewritten at {:?}",
        summary.rewrites
    );
}

mod structural_trim_tests {
    //! Both structural tiers during one active tool loop must preserve cache continuity.
    use super::*;
    use haider_protocol::context::{
        CONTEXT_SAVINGS_EXTENSION_KIND, ContextCompactionTier, ContextSavingsEvent,
    };

    #[tokio::test]
    async fn anthropic_cache_fast_mode_long_tool_loop_crosses_both_trim_tiers() {
        let plan = Arc::new(|turn| if turn < 36 { vec![1] } else { vec![1; 30] });
        // Each read has a distinct path, with the same five fixture sizes repeated.
        let mut world = CacheWorld::boot_with_files("trim-loop", plan, true, 66).await;
        for turn in 0..36 {
            world
                .run_turn(turn, &format!("Build old history, step {turn}."))
                .await;
        }
        let used = world.latest_used_tokens().await.expect("context footprint");
        world
            .factory
            .context_window
            .store(used * 100 / 65, std::sync::atomic::Ordering::SeqCst);
        world
            .run_turn(36, "Read the remaining files in one active turn.")
            .await;
        let summary = report("fast-long-tool-loop", &world);
        world.fake.task.abort();
        assert_eq!(summary.rows.len(), 36 * 2 + 31);
        let records = world.records();
        let active_reads = completed_read_ids(&records, 36);
        assert_eq!(active_reads.len(), 30, "every active read must complete");
        let events = world
            .store()
            .read(&world.session_id, 0, JOURNAL_PAGE)
            .await
            .expect("journal");
        let tiers = events
            .iter()
            .filter_map(|event| match event.payload.decode_event().ok()? {
                EventPayload::Item(haider_protocol::item::ItemEvent::Completed {
                    item: haider_protocol::item::TurnItem::Extension { kind, data },
                    ..
                }) if kind == CONTEXT_SAVINGS_EXTENSION_KIND => {
                    serde_json::from_value::<ContextSavingsEvent>(data)
                        .ok()?
                        .conversation()
                        .map(|(tier, _)| tier)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        save("fast-long-tool-loop-tiers.json", &json!({"tiers":tiers}));
        assert_eq!(
            tiers,
            vec![
                ContextCompactionTier::StructuralTrim24,
                ContextCompactionTier::StructuralTrim12
            ]
        );
        assert_cold_then_warm(&summary.rows);
        assert_no_unchanged_busts(&summary);
        assert_eq!(
            summary.rewrites.len(),
            2,
            "one history rewrite per structural trim"
        );
    }
}
