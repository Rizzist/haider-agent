//! Report-only journal projection. The existing SessionFolder owns snapshot
//! replacement. Resolve ownership only for its surviving chunks, using the
//! context at dispatch, never the state at the end of the session.

use super::{SessionFolder, UsageChunk, UsageChunkKey, UsagePayload};
use haider_protocol::cache::CACHE_REQUEST_ATTEMPT_EXTENSION_KIND;
use haider_protocol::completion::CompletionProjection;
use haider_protocol::envelope::{PromptRender, RawEnvelope};
use haider_protocol::graph::{GraphPhase, GraphReductions};
use haider_protocol::ids::{BranchId, RunId, SessionId};
use haider_protocol::provider::{
    CacheBreakpointV1, CacheControlObservationV1, CacheMissClassificationV1, CachePrefixMatchV1,
    CacheRewarmReasonV1, CacheStatAvailability, ReasoningAccounting, RequestUsage,
    UsageRequestKind, UsageScope, UsageSource,
};
use haider_protocol::session_fork::SessionForked;
use haider_protocol::usage::{
    CacheMissReasonV1 as Reason, OriginTokensV1, PartialUsageV1, PromptCacheSummaryV1,
    UsageAttributionV1, UsageOriginRowV1, UsageOriginV1 as Origin,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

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
    graphs: GraphReductions,
    completions: CompletionProjection,
    runs: HashMap<String, RunContext>,
}

#[derive(Default)]
struct RunContext {
    skill: Option<Origin>,
    read_effects: HashSet<String>,
    last_read: Option<(u64, String)>,
    file_results: HashMap<String, PendingPage>,
    attempts: HashMap<u64, Dispatch>,
}

struct PendingPage {
    page: FilePage,
    local_path: Option<String>,
}

struct Dispatch {
    seq: u64,
    branch: Option<BranchId>,
    context: Option<Origin>,
}

impl SessionContext {
    pub(super) fn observe(&mut self, envelope: &RawEnvelope) {
        let payload = &envelope.payload;
        if payload.type_tag() == Some("session_forked")
            && SessionForked::from_payload_value(payload).is_some()
        {
            // A fork physically copies its parent's prefix. None of those
            // dispatches, reads or obligations authorize work in the child.
            *self = Self {
                inherited_through: envelope.seq,
                ..Self::default()
            };
            return;
        }
        // Only the graph forest knows whether a pin is an attached todo.
        // Derived Loom starts are not new roots, even during migration.
        self.graphs.apply_envelope(envelope);
        let pending = payload.type_tag() == Some("monitor_report_pending")
            || payload.pointer("/monitor_v2/type").and_then(Value::as_str)
                == Some("monitor_report_pending");
        if !pending
            || crate::monitor::pending_monitor_report(payload)
                .is_some_and(|report| report.session_id == envelope.session_id)
        {
            self.completions.apply(envelope);
        }

        let Some(run) = envelope.run_id.as_ref() else {
            return;
        };
        match payload.type_tag() {
            Some("effect") => self.observe_read_effect(run, envelope),
            Some("tool_result") => {
                let Some(call) = payload.get("call_id").and_then(Value::as_str) else {
                    return;
                };
                let state = self.runs.entry(run.to_string()).or_default();
                if envelope.render.prompt == PromptRender::Verbatim
                    && let Some(page) = payload.get("result").and_then(file_page)
                {
                    let local_path = state
                        .last_read
                        .take()
                        .filter(|(seq, _)| seq.checked_add(1) == Some(envelope.seq))
                        .map(|(_, path)| path);
                    state
                        .file_results
                        .insert(call.to_owned(), PendingPage { page, local_path });
                } else {
                    state.file_results.remove(call);
                }
            }
            Some("item") if payload.get("event").and_then(Value::as_str) == Some("completed") => {
                if crate::payload_select::completed_extension_kind(payload)
                    == Some(CACHE_REQUEST_ATTEMPT_EXTENSION_KIND)
                    && let Some(ordinal) = payload
                        .pointer("/item/data/ordinal")
                        .and_then(Value::as_u64)
                {
                    let context = self.dispatch_origin(run);
                    self.runs
                        .entry(run.to_string())
                        .or_default()
                        .attempts
                        .insert(
                            ordinal,
                            Dispatch {
                                seq: envelope.seq,
                                branch: envelope.branch_id.clone(),
                                context,
                            },
                        );
                } else if let Some(item) = payload.get("item")
                    && item.get("item").and_then(Value::as_str) == Some("tool_call")
                    && let Some(id) = item.get("call_id").and_then(Value::as_str)
                    && let Some(state) = self.runs.get_mut(run.as_str())
                    && let Some(page) = state.file_results.remove(id)
                    && envelope.render.prompt == PromptRender::Verbatim
                    && let Some(skill) = skill_read(item)
                {
                    state.skill = Some(page.owner(item, skill));
                }
            }
            _ => {}
        }
    }

    fn observe_read_effect(&mut self, run: &RunId, envelope: &RawEnvelope) {
        let payload = &envelope.payload;
        // Before tool activities were recorded, a local read left an
        // fs_read intent and a successful freshness observation just
        // before the result. A name alone cannot prove the route.
        let Some(effect) = payload.get("effect").and_then(Value::as_str) else {
            return;
        };
        match payload.get("phase").and_then(Value::as_str) {
            Some("intent")
                if payload.pointer("/class/class").and_then(Value::as_str) == Some("fs_read") =>
            {
                self.runs
                    .entry(run.to_string())
                    .or_default()
                    .read_effects
                    .insert(effect.to_owned());
            }
            Some("outcome") => {
                let Some(state) = self.runs.get_mut(run.as_str()) else {
                    return;
                };
                if state.read_effects.remove(effect)
                    && payload.pointer("/outcome/outcome").and_then(Value::as_str) == Some("ok")
                    && let Some(path) = payload.pointer("/freshness/path").and_then(Value::as_str)
                {
                    state.last_read = Some((envelope.seq, path.to_owned()));
                }
            }
            _ => {}
        }
    }

    fn dispatch_origin(&self, run: &RunId) -> Option<Origin> {
        if let Some(owner) = self
            .runs
            .get(run.as_str())
            .and_then(|state| state.skill.as_ref())
        {
            return Some(owner.clone());
        }
        let mut monitors = self.completions.active_monitors(run);
        if let Some(watch) = monitors.next() {
            return Some(if monitors.next().is_some() {
                Origin::Unattributed
            } else {
                Origin::Monitor {
                    id: display_id(watch),
                }
            });
        }
        let root = self.graphs.active()?.status.as_ref()?;
        (root.phase == GraphPhase::Active).then(|| Origin::Workflow {
            id: display_id(root.graph_id.as_str()),
        })
    }
}

// Keep only a small fact until the corresponding call supplies its arguments.
// A result known to contain no file text needs no pending entry.
enum FilePage {
    Visible,
    PossiblyMasked { minimum_column: usize },
}

impl PendingPage {
    fn owner(self, item: &Value, name: String) -> Origin {
        if item.get("activity").is_none()
            && self.local_path.as_deref() != item.pointer("/args/path").and_then(Value::as_str)
        {
            return Origin::Unattributed;
        }
        if let FilePage::PossiblyMasked { minimum_column } = self.page {
            let column = item.pointer("/args/column").map_or(Some(1), Value::as_u64);
            if column.is_none_or(|column| column == 0 || column >= minimum_column as u64) {
                // A plausible switch with no proof displaces the prior skill
                // and lower priority origins until the next proven read.
                return Origin::Unattributed;
            }
        }
        Origin::SkillRead { name }
    }
}

fn file_page(result: &Value) -> Option<FilePage> {
    if result.get("data").is_some_and(|data| !data.is_null())
        || result
            .get("status")
            .is_some_and(|status| status != "completed")
    {
        return None;
    }
    match result.get("visible_file_content") {
        Some(Value::Bool(true)) => Some(FilePage::Visible),
        Some(Value::Bool(false)) => None,
        Some(_) => Some(FilePage::PossiblyMasked { minimum_column: 1 }),
        None => legacy_file_page(result),
    }
}

// The previous writers used numbered rows. The continuation, footer and
// whole-file mask were unnumbered. Only the first row can start mid-marker.
// A single proven character on any row is sufficient for the whole page.
fn legacy_file_page(result: &Value) -> Option<FilePage> {
    let preview = result.get("preview")?.as_str()?;
    let unmasked =
        result.get("truncated") == Some(&Value::Bool(false)) && result.get("reason").is_none();
    let mut page = None;
    for (index, line) in preview.lines().enumerate() {
        let Some((number, body)) = numbered_row(line) else {
            continue;
        };
        if body.trim().is_empty() {
            continue;
        }
        // A column past the LF leaves the next label directly after this
        // one. It might also be literal file text. Wait for the column.
        if index == 0
            && let Some((next, rest)) = numbered_row(body)
            && number.checked_add(1) == Some(next)
            && (rest.trim().is_empty()
                || (!unmasked && haider_tools::legacy_marker_column(rest) == Some(1)))
        {
            page = Some(FilePage::PossiblyMasked { minimum_column: 2 });
            continue;
        }
        if unmasked {
            return Some(FilePage::Visible);
        }
        if body.trim() == "[REDACTED:sensitive_file]" && result.get("truncated").is_none() {
            continue;
        }
        let Some(minimum_column) = haider_tools::legacy_marker_column(body) else {
            return Some(FilePage::Visible);
        };
        if index > 0 && minimum_column > 1 {
            return Some(FilePage::Visible);
        }
        page.get_or_insert(FilePage::PossiblyMasked { minimum_column });
    }
    page
}

fn numbered_row(line: &str) -> Option<(usize, &str)> {
    // Regular previews use ": " and the lockdown reader uses a tab.
    let (number, rest) = line.split_at(line.find([':', '\t'])?);
    let body = rest
        .strip_prefix(": ")
        .or_else(|| rest.strip_prefix('\t'))?;
    Some((number.parse().ok()?, body))
}

/// A completed local read is evidence of context, not a claim that the
/// model applied the instructions. Never infer invocation from prompt prose,
/// an advertised skill list, failed calls, or provider-hosted tool names.
fn skill_read(item: &Value) -> Option<String> {
    if item.get("item")? != "tool_call"
        || item.get("status")? != "completed"
        || item.get("name")? != "fs_read"
        || item
            .get("activity")
            .is_some_and(|activity| activity != "read")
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
        chunks.sort_by_key(|(_, chunk)| chunk.seq);
        let mut previous = HashMap::new();
        let mut domain_heads = HashMap::new();
        for (key, chunk) in chunks {
            if chunk.seq <= context.inherited_through {
                continue;
            }
            let usage = &chunk.usage;
            let dispatch = usage
                .request
                .as_ref()
                .and_then(|r| context.runs.get(&key.run)?.attempts.get(&r.ordinal))
                .filter(|d| d.seq < chunk.seq);
            let scope = usage.scope.as_ref();
            let row = self.provider(scope);
            let owner = origin(key, scope, dispatch, autonomous.then_some(session));
            row.add(owner, usage);

            let Some(scope) = scope.filter(|s| {
                matches!(
                    s.request_kind,
                    UsageRequestKind::MainTurn
                        | UsageRequestKind::DelegatedAgent
                        | UsageRequestKind::Compaction
                )
            }) else {
                row.cache.unavailable += 1;
                continue;
            };
            let branch = dispatch.map_or(chunk.branch.as_ref(), |d| d.branch.as_ref());
            let prior = previous.insert((branch, &key.agent, key.request_kind), (key, chunk));
            // Setup selects the prefix by branch and agent, but takes a
            // cross-run gap from the most recent main request in the domain.
            // In-run gaps are sampled at consecutive sends by the actor.
            let domain = (
                scope.provider.as_str(),
                scope.model.as_str(),
                scope.account_scope.as_ref(),
                scope.auth_scope.as_str(),
            );
            let head: Option<(u64, u64)> = domain_heads.get(&domain).copied();
            let same_predecessor = prior.is_some_and(|(old_key, old)| {
                if dispatch.is_some_and(|d| old.seq >= d.seq) {
                    return false;
                }
                if old_key.run == key.run {
                    return old
                        .usage
                        .request
                        .as_ref()
                        .zip(usage.request.as_ref())
                        .is_some_and(|(a, b)| a.ordinal.checked_add(1) == Some(b.ordinal));
                }
                head == Some((old.committed_at_ms, old.seq))
            });
            if scope.request_kind == UsageRequestKind::MainTurn {
                let stamp = (chunk.committed_at_ms, chunk.seq);
                domain_heads.insert(domain, head.map_or(stamp, |last| last.max(stamp)));
            }
            summarize_cache(
                &mut row.cache,
                scope,
                usage.request.as_ref(),
                prior.map(|(_, old)| old),
                same_predecessor,
            );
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
    fn add(&mut self, owner: Origin, usage: &UsagePayload) {
        if usage.source != Some(UsageSource::ProviderReported) {
            self.cache.non_provider += 1;
            return;
        }
        let tokens = reported_tokens(usage);
        self.rows.entry(owner).or_default().add(&tokens);
    }
}

fn reported_tokens(usage: &UsagePayload) -> OriginTokensV1 {
    let (input, output, extra) = if let Some(n) = &usage.normalized {
        let extra = match n.reasoning_accounting {
            ReasoningAccounting::AdditionalToOutput => Some(n.reasoning_detail),
            ReasoningAccounting::SubsetOfOutput => Some(0),
            ReasoningAccounting::Unavailable => (n.reasoning_detail == 0).then_some(0),
        };
        (Some(n.logical_input), n.billed_output, extra)
    } else {
        // Old Messages and DeepSeek adapters recorded uncached input,
        // Responses recorded the inclusive input. Generic chat adapters
        // accepted either wire shape, so provider-like labels are not proof.
        use haider_provider::{
            ANTHROPIC_OAUTH_PROVIDER_NAME, ANTHROPIC_PROVIDER_NAME, DEEPSEEK_PROVIDER_NAME,
            OPENAI_OAUTH_PROVIDER_NAME, OPENAI_PROVIDER_NAME,
        };
        let family = usage.scope.as_ref().and_then(|s| s.api_family.as_deref());
        let provider = usage.scope.as_ref().map(|s| s.provider.as_str());
        let responses = family == Some("openai_responses")
            || (family.is_none()
                && matches!(
                    provider,
                    Some(OPENAI_PROVIDER_NAME | OPENAI_OAUTH_PROVIDER_NAME)
                ));
        let deepseek = provider == Some(DEEPSEEK_PROVIDER_NAME)
            && matches!(family, None | Some("openai_chat_completions"));
        let messages = family == Some("anthropic_messages")
            || (family.is_none()
                && matches!(
                    provider,
                    Some(ANTHROPIC_PROVIDER_NAME | ANTHROPIC_OAUTH_PROVIDER_NAME)
                ));
        let input = if usage.cached == 0 {
            Some(usage.input)
        } else if messages || deepseek {
            usage.input.checked_add(usage.cached)
        } else if responses && usage.cached <= usage.input {
            Some(usage.input)
        } else {
            None
        };
        let extra = (usage.reasoning == 0
            || ((responses || deepseek) && usage.reasoning <= usage.output))
            .then_some(0);
        (input, usage.output, extra)
    };
    let partial = (input.is_none() || extra.is_none()).then(|| PartialUsageV1 {
        input: Some(usage.input),
        cached: Some(usage.cached),
        reasoning: Some(
            usage
                .normalized
                .as_ref()
                .map_or(usage.reasoning, |n| n.reasoning_detail),
        ),
    });
    OriginTokensV1 {
        input,
        output: Some(output),
        additional_reasoning: extra,
        partial,
    }
}

fn summarize_cache(
    summary: &mut PromptCacheSummaryV1,
    scope: &UsageScope,
    request: Option<&RequestUsage>,
    prior: Option<&UsageChunk>,
    same_predecessor: bool,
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
    summary.add_input(Some(usage.logical_input), Some(usage.cache_read_input));
    let previous_scope = prior.and_then(|old| old.usage.scope.as_ref());
    let cold = prior
        .filter(|_| same_predecessor)
        .and_then(|old| compare_lifetime(scope, request, &old.usage));
    match cold {
        Some(true) => summary.cold += 1,
        Some(false) => summary.warm += 1,
        None => {}
    }
    if usage.cache_read_input > 0 {
        summary.hits += 1;
    } else {
        let reason = miss_reason(Some(scope), previous_scope, request, cold);
        summary.add_misses(reason, Some(1));
    }
}

fn compare_lifetime(
    scope: &UsageScope,
    request: &RequestUsage,
    prior: &UsagePayload,
) -> Option<bool> {
    let old = prior.scope.as_ref()?;
    let previous = prior.request.as_ref()?;
    let diag = request.cache.as_ref()?;
    let earlier = previous.cache.as_ref()?;
    let prefix_matches = match &diag.previous_breakpoint {
        Some(point) => {
            point.message_count == earlier.history_message_count
                && point.expected_hash == earlier.breakpoint_hashes.history
                && point.actual_hash.as_ref() == Some(&point.expected_hash)
        }
        None => diag.breakpoint_hashes == earlier.breakpoint_hashes,
    };
    if scope.provider != old.provider
        || scope.model != old.model
        || scope.account_scope != old.account_scope
        || scope.auth_scope != old.auth_scope
        || scope.cache_epoch.is_empty()
        || scope.cache_epoch != old.cache_epoch
        || scope.cache_boundaries != old.cache_boundaries
        || diag.cache_domain_hash != earlier.cache_domain_hash
        || diag.cache_domain_changed != Some(false)
        || diag.prefix_match != CachePrefixMatchV1::Same
        || diag.rewarm.is_some()
        || earlier.breakpoint_hashes.history.is_empty()
        || !prefix_matches
    {
        return None;
    }
    Some(diag.reuse_gap_ms? >= previous_ttl(previous)?)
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
