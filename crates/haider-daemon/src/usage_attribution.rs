//! Report-only journal projection. The existing SessionFolder owns snapshot
//! replacement. Resolve ownership only for its surviving chunks, using the
//! context at dispatch, never the state at the end of the session.

use super::{SessionFolder, UsageChunkKey};
use haider_protocol::cache::CACHE_REQUEST_ATTEMPT_EXTENSION_KIND;
use haider_protocol::envelope::{PromptRender, RawEnvelope};
use haider_protocol::ids::{BranchId, SessionId};
use haider_protocol::provider::{
    CacheBreakpointV1, CacheControlObservationV1, CacheMissClassificationV1, CachePrefixMatchV1,
    CacheRewarmReasonV1, CacheStatAvailability, NormalizedUsage, ReasoningAccounting, RequestUsage,
    UsageRequestKind, UsageScope, UsageSource,
};
use haider_protocol::session_fork::SessionForked;
use haider_protocol::usage::{
    CacheMissReasonV1 as Reason, OriginTokensV1, PromptCacheSummaryV1, UsageAttributionV1,
    UsageOriginRowV1, UsageOriginV1 as Origin,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// The account reducer historically ignored this field. Do not lose an
/// entire legacy usage item if a future writer adds a source variant.
pub(super) fn usage_source<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<UsageSource>, D::Error> {
    let source = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(source).ok())
}

#[derive(Default)]
pub(super) struct SessionContext {
    inherited_through: u64,
    workflow: Option<String>,
    monitors: HashMap<String, String>,
    runs: HashMap<String, RunContext>,
}

#[derive(Default)]
struct RunContext {
    skill: Option<String>,
    monitor: Option<String>,
    attempts: HashMap<u64, Dispatch>,
}

struct Dispatch {
    branch: Option<BranchId>,
    context: Option<Origin>,
}

impl SessionContext {
    pub(super) fn observe(&mut self, envelope: &RawEnvelope) {
        let payload = &envelope.payload;
        match payload.type_tag() {
            Some("session_forked") if SessionForked::from_payload_value(payload).is_some() => {
                // A fork physically copies its parent's prefix. As in the
                // device ledger, that prefix is not new provider work.
                *self = Self {
                    inherited_through: envelope.seq,
                    ..Self::default()
                };
            }
            Some("graph_pinned" | "workflow_graph_started") => {
                self.workflow = payload
                    .get("graph_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            Some("graph_completed" | "graph_abandoned" | "graph_superseded")
                if self.workflow.as_deref()
                    == payload
                        .get("graph_id")
                        .or_else(|| payload.get("old"))
                        .and_then(Value::as_str) =>
            {
                self.workflow = None;
            }
            Some("monitor_report_pending") => {
                if let Some(report) = payload.pointer("/pending/report")
                    && report.get("session_id").and_then(Value::as_str)
                        == Some(envelope.session_id.as_str())
                    && let Some(id) = report.get("report_id").and_then(Value::as_str)
                    && let Some(watch) = report.get("monitor_id").and_then(Value::as_str)
                {
                    self.monitors
                        .insert(format!("monitor:{id}"), display_id(watch));
                }
            }
            Some("completion_admitted") => {
                if let Some(id) = payload.get("obligation_id").and_then(Value::as_str)
                    && let Some(watch) = self.monitors.get(id)
                    && let Some(run) = payload.get("run_id").and_then(Value::as_str)
                {
                    self.runs.entry(run.to_owned()).or_default().monitor = Some(watch.clone());
                }
            }
            Some("item") if payload.get("event").and_then(Value::as_str) == Some("completed") => {
                let Some(run) = envelope.run_id.as_ref() else {
                    return;
                };
                if crate::payload_select::completed_extension_kind(payload)
                    == Some(CACHE_REQUEST_ATTEMPT_EXTENSION_KIND)
                    && let Some(ordinal) = payload
                        .pointer("/item/data/ordinal")
                        .and_then(Value::as_u64)
                {
                    let state = self.runs.entry(run.to_string()).or_default();
                    let context = state
                        .skill
                        .as_ref()
                        .map(|name| Origin::SkillRead { name: name.clone() })
                        .or_else(|| {
                            state
                                .monitor
                                .as_ref()
                                .map(|id| Origin::Monitor { id: id.clone() })
                        })
                        .or_else(|| {
                            self.workflow
                                .as_ref()
                                .map(|id| Origin::Workflow { id: display_id(id) })
                        });
                    state.attempts.insert(
                        ordinal,
                        Dispatch {
                            branch: envelope.branch_id.clone(),
                            context,
                        },
                    );
                } else if envelope.render.prompt == PromptRender::Verbatim
                    && let Some(item) = payload.get("item")
                    && let Some(skill) = skill_read(item)
                {
                    self.runs.entry(run.to_string()).or_default().skill = Some(skill);
                }
            }
            _ => {}
        }
    }
}

/// A completed local read is evidence of context, not a claim that the
/// model applied the instructions. Never infer invocation from prompt prose,
/// an advertised skill list, failed calls, or provider-hosted tool names.
fn skill_read(item: &Value) -> Option<String> {
    if item.get("item")? != "tool_call"
        || item.get("status")? != "completed"
        || item.get("name")? != "fs_read"
        || item.get("activity")? != "read"
    {
        return None;
    }
    let mut parts = item
        .pointer("/args/path")?
        .as_str()?
        .rsplit(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".");
    if !parts.next()?.eq_ignore_ascii_case("SKILL.md") {
        return None;
    }
    let name = parts.next()?;
    if !parts.next()?.eq_ignore_ascii_case("skills") || name == ".." {
        return None;
    }
    // Never publish the path. Unsafe or free-form components get a stable
    // opaque label instead of being copied to a report or terminal.
    Some(display_id(name))
}

fn display_id(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && haider_tools::redact_lockdown_text(id) == id
    {
        id.to_owned()
    } else {
        format!("#{}", &blake3::hash(id.as_bytes()).to_hex()[..16])
    }
}

fn origin(
    key: &UsageChunkKey,
    scope: Option<&UsageScope>,
    dispatch: Option<&Dispatch>,
    automation: Option<&SessionId>,
) -> Origin {
    let Some(scope) = scope else {
        return Origin::Unattributed;
    };
    match scope.request_kind {
        UsageRequestKind::Compaction => return Origin::Compaction,
        UsageRequestKind::DelegatedAgent | UsageRequestKind::MainTurn => {}
        _ => return Origin::Unattributed,
    }
    // A workflow run can itself be delegated. Explicit dispatch context
    // wins over the generic worker or session identity.
    if let Some(context) = dispatch.and_then(|d| d.context.as_ref()) {
        return context.clone();
    }
    let agent = scope
        .agent
        .as_ref()
        .map_or(key.agent.as_str(), |agent| agent.as_str());
    if !agent.is_empty() {
        // Keep generated IDs intact for matching the TUI's local chip roster.
        let id = if agent
            .strip_prefix("agent-")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            agent.to_owned()
        } else {
            display_id(agent)
        };
        return Origin::Subagent { id };
    }
    if scope.request_kind == UsageRequestKind::DelegatedAgent || scope.agent.is_some() {
        return Origin::Unattributed;
    }
    if let Some(session) = automation {
        return Origin::Automation {
            id: display_id(session.as_str()),
        };
    }
    Origin::Main
}

#[derive(Default)]
pub(super) struct DeviceOrigins(BTreeMap<String, ProviderOrigins>);

#[derive(Default)]
struct ProviderOrigins {
    rows: BTreeMap<Origin, OriginTokensV1>,
    cache: PromptCacheSummaryV1,
}

impl DeviceOrigins {
    pub(super) fn include(
        &mut self,
        folder: &SessionFolder,
        context: &SessionContext,
        session: &SessionId,
        autonomous: bool,
    ) {
        let mut chunks = folder.chunks.iter().collect::<Vec<_>>();
        chunks.sort_by_key(|(_, (_, _, seq))| *seq);
        let mut previous = HashMap::new();
        for (key, (usage, _, seq)) in chunks {
            if *seq <= context.inherited_through {
                continue;
            }
            let request = usage.request.as_ref();
            let dispatch =
                request.and_then(|req| context.runs.get(&key.run)?.attempts.get(&req.ordinal));
            let scope = usage.scope.as_ref();
            let automation = autonomous.then_some(session);
            if !usage.accounts.is_empty() {
                // Legacy multi-account totals are cumulative. There is no
                // evidence assigning a fraction to any one physical request.
                for part in &usage.accounts {
                    let scope = part.scope.as_ref().or(scope);
                    let row = self.provider(scope);
                    row.add(
                        origin(key, scope, None, automation),
                        part.source,
                        part.input,
                        part.output,
                        part.normalized.as_ref(),
                    );
                    row.cache.unavailable += 1;
                }
                continue;
            }
            let lane = (
                dispatch.and_then(|d| d.branch.as_ref()),
                &key.agent,
                key.request_kind,
            );
            let prior = previous.insert(lane, (scope, request));
            let row = self.provider(scope);
            let source = request.map(|r| r.source).or(usage.source);
            row.add(
                origin(key, scope, dispatch, automation),
                source,
                usage.input,
                usage.output,
                usage.normalized.as_ref(),
            );
            summarize_cache(&mut row.cache, scope, request, prior);
        }
    }

    fn provider(&mut self, scope: Option<&UsageScope>) -> &mut ProviderOrigins {
        let provider = scope.map_or("", |s| s.provider.as_str());
        self.0.entry(provider.to_owned()).or_default()
    }

    pub(super) fn finish(self) -> Vec<UsageAttributionV1> {
        self.0
            .into_iter()
            .map(|(provider, totals)| UsageAttributionV1 {
                provider,
                origins: totals
                    .rows
                    .into_iter()
                    .map(|(origin, tokens)| UsageOriginRowV1 { origin, tokens })
                    .collect(),
                cache: totals.cache,
            })
            .collect()
    }
}

impl ProviderOrigins {
    fn add(
        &mut self,
        owner: Origin,
        source: Option<UsageSource>,
        input: u64,
        output: u64,
        normalized: Option<&NormalizedUsage>,
    ) {
        if source != Some(UsageSource::ProviderReported) {
            self.cache.non_provider += 1;
            return;
        }
        let tokens = normalized.map_or_else(
            || OriginTokensV1 {
                input,
                output,
                additional_reasoning: 0,
            },
            |n| OriginTokensV1 {
                input: n.logical_input,
                output: n.billed_output,
                additional_reasoning: if n.reasoning_accounting
                    == ReasoningAccounting::AdditionalToOutput
                {
                    n.reasoning_detail
                } else {
                    0
                },
            },
        );
        self.rows.entry(owner).or_default().add(&tokens);
    }
}

type Previous<'a> = (Option<&'a UsageScope>, Option<&'a RequestUsage>);

fn summarize_cache(
    summary: &mut PromptCacheSummaryV1,
    scope: Option<&UsageScope>,
    request: Option<&RequestUsage>,
    prior: Option<Previous<'_>>,
) {
    let Some((request, usage)) = request
        .and_then(|r| r.normalized.as_ref().map(|n| (r, n)))
        .filter(|(r, n)| {
            r.source == UsageSource::ProviderReported
                && n.cache_status == CacheStatAvailability::Present
                && n.logical_input > 0
                && n.cache_telemetry_input == n.logical_input
                && n.cache_read_input.checked_add(n.uncached_input) == Some(n.logical_input)
        })
    else {
        summary.unavailable += 1;
        return;
    };
    summary.covered_input = summary.covered_input.saturating_add(usage.logical_input);
    summary.read_input = summary.read_input.saturating_add(usage.cache_read_input);
    let previous_scope = prior.and_then(|(old, _)| old);
    let ttl = prior.and_then(|(_, req)| req).and_then(previous_ttl);
    let gap = request.cache.as_ref().and_then(|d| d.reuse_gap_ms);
    let comparable = scope.zip(previous_scope).is_some_and(|(new, old)| {
        new.provider == old.provider
            && new.model == old.model
            && new.account_scope == old.account_scope
            && new.auth_scope == old.auth_scope
            && !new.cache_epoch.is_empty()
            && new.cache_epoch == old.cache_epoch
            && new.cache_boundaries == old.cache_boundaries
    }) && request.cache.as_ref().is_some_and(|d| {
        d.cache_domain_changed == Some(false)
            && d.prefix_match == CachePrefixMatchV1::Same
            && d.rewarm.is_none()
    });
    let cold = if comparable {
        gap.zip(ttl).map(|(gap, ttl)| gap >= ttl)
    } else {
        None
    };
    match cold {
        Some(true) => summary.cold += 1,
        Some(false) => summary.warm += 1,
        None => {}
    }
    if usage.cache_read_input > 0 {
        summary.hits += 1;
    } else {
        let reason = miss_reason(scope, previous_scope, request, cold);
        *summary.misses.entry(reason).or_default() += 1;
    }
}

/// A new request may select a longer TTL precisely because of a long gap.
/// Its setting cannot extend the previous write retroactively.
fn previous_ttl(request: &RequestUsage) -> Option<u64> {
    if request.source != UsageSource::ProviderReported {
        return None;
    }
    if let Some(n) = &request.normalized
        && n.cache_write_ttl_status == CacheStatAvailability::Present
        && n.cache_write_input > 0
    {
        return match (n.cache_write_5m_input, n.cache_write_1h_input) {
            (five, 0) if five == n.cache_write_input => Some(300_000),
            (0, hour) if hour == n.cache_write_input => Some(3_600_000),
            _ => None,
        };
    }
    match request.cache.as_ref()?.control {
        CacheControlObservationV1::Emitted { ttl_ms } => ttl_ms.filter(|ttl| *ttl > 0),
        _ => None,
    }
}

fn miss_reason(
    scope: Option<&UsageScope>,
    previous: Option<&UsageScope>,
    request: &RequestUsage,
    cold: Option<bool>,
) -> Reason {
    let diagnostic = request.cache.as_ref();
    if diagnostic.is_some_and(|d| {
        d.rewarm == Some(CacheRewarmReasonV1::PlannedCompaction)
            || d.classification == Some(CacheMissClassificationV1::PlannedCompaction)
    }) {
        return Reason::Compaction;
    }
    if let Some((current, old)) = scope.zip(previous) {
        if current.model != old.model && !old.model.is_empty() && !current.model.is_empty() {
            return Reason::ModelSwitch;
        }
        if let Some((new, old)) = current
            .cache_boundaries
            .as_ref()
            .zip(old.cache_boundaries.as_ref())
            && ((!new.tool_pack.is_empty()
                && !old.tool_pack.is_empty()
                && new.tool_pack != old.tool_pack)
                || (!new.web_tools.is_empty()
                    && !old.web_tools.is_empty()
                    && new.web_tools != old.web_tools))
        {
            return Reason::ToolList;
        }
    }
    match diagnostic.and_then(|d| d.classification) {
        Some(CacheMissClassificationV1::PrefixChanged { first }) => match first {
            CacheBreakpointV1::Tools => Reason::ToolList,
            CacheBreakpointV1::System => Reason::System,
            CacheBreakpointV1::History => Reason::History,
            _ => Reason::Unknown,
        },
        Some(CacheMissClassificationV1::ConfigurationChange) => Reason::Configuration,
        Some(CacheMissClassificationV1::BelowMinimum) => Reason::BelowMinimum,
        // An adapter that did not emit controls can still report
        // provider-managed cache writes with an explicit lifetime.
        Some(CacheMissClassificationV1::ControlNotEmitted { .. }) if cold.is_none() => {
            Reason::NoControl
        }
        _ => match cold {
            Some(true) => Reason::TtlElapsed,
            Some(false) => Reason::WithinTtl,
            None => Reason::Unknown,
        },
    }
}
