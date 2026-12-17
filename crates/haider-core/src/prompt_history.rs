//! Deterministic reconstruction of provider messages from the durable history
//! tree and its byte-preserving journal sidecars.

use crate::actor::model_tool_result_preview_for_call;
use crate::{SessionProjectionCheckpoint, StoreHandle};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use haider_protocol::EventPayload;
use haider_protocol::branch::{BranchCreated, BranchDescriptor};
use haider_protocol::context::{
    CONTEXT_SAVINGS_EXTENSION_KIND, ContextSavingsEvent, OutputSavings,
};
use haider_protocol::envelope::{PromptRender, RawEnvelope, envelope_weight_bytes};
use haider_protocol::error::{ErrorAction, ErrorCode, HaiderError};
use haider_protocol::history::{CompactionIntent, CompactionResume, NodeKind, TreeNode};
use haider_protocol::ids::{
    AgentId, ArtifactRef, BranchId, EventId, ItemId, MenuId, NodeId, RunId, SessionId,
};
use haider_protocol::item::{ItemDelta, ItemEvent, OutputStream, TurnItem, UserCommandOriginV1};
use haider_protocol::menu::{ErrorRecoveryCardKind, MenuKind};
use haider_protocol::pipe::TranscriptProjector;
use haider_protocol::provider::{Block, PROVIDER_OPAQUE_EXTENSION_KIND};
use haider_protocol::reply::{ReplyArenaWriter, ReplyText};
use haider_protocol::state::RunState;
use haider_protocol::task::{
    TASK_OUTPUT_RETAIN_BYTES, TASK_TAIL_BYTES, TaskEventPayload, TaskTerminalState,
};
use haider_protocol::tool::{AttachmentBlock, BoundedResult};
use haider_provider::{Message, MessageRole, UserCommandRecord};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;

#[cfg(test)]
#[path = "prompt_history_cache_tests.rs"]
mod prompt_history_cache_tests;

use haider_protocol::item::AUTOMATIC_USAGE_CONTINUATION_EXTENSION_KIND as AUTOMATIC_CONTINUATION_KIND;
pub(crate) const AUTOMATIC_CONTINUATION_NOTE: &str = "The previous response was interrupted. Continue exactly where it stopped without repeating any completed text or completed tool effects.";

const HISTORY_PAGE: usize = 256;
const PROMPT_CACHE_SESSION_LIMIT: usize = 16;

#[cfg(feature = "rss-census")]
struct PromptSessionLimit(usize);

#[cfg(feature = "rss-census")]
impl Default for PromptSessionLimit {
    fn default() -> Self {
        Self(
            match std::env::var("HAIDER_RSS_CENSUS_PROMPT_CAP").as_deref() {
                Ok("8") => 8,
                _ => PROMPT_CACHE_SESSION_LIMIT,
            },
        )
    }
}

const PROMPT_SUFFIX_PAGE_BYTES: usize = 8 * 1024 * 1024;
/// Every outer journal kind read by prompt reconstruction.
///
/// This is an invalidation matrix, not a second schema. The journal remains
/// authoritative and filtered reads fall back to the ordinary full decoder
/// when an eligible row is malformed. Keep this list in lockstep with
/// `JournalFacts::push`, `render_journal_with_facts`, `legacy_journal_only`,
/// and `TreeProjection::push`.
const PROMPT_PROJECTION_PAYLOAD_KINDS: &[&str] = &[
    "branch_created",
    "item",
    "item_tool_call",
    "menu_answered",
    "menu_opened",
    "node_committed",
    "peer.message",
    "process_signal_recorded",
    "prompt_retracted",
    "run_state",
    "task_completed",
    "task_started",
    "tool_result",
    "user_message",
];
/// Estimated retained heap across all prompt-cache sessions. In particular,
/// `RawEnvelope` JSON value trees commonly retain about 3–4× their serialized
/// body for short deltas; `envelope_weight_bytes` walks the actual owned IDs,
/// arrays, objects, and strings instead of applying a wire-size multiplier.
/// Durable journals remain authoritative. Over-cap LRU entries first retain a
/// compiled terminal prefix plus its revision and node spine; if those derived
/// bodies alone still exceed the cap, the entry falls back to a cursor shell
/// and rebuilds from the journal on the next touch.
const PROMPT_CACHE_RETAINED_BYTES_LIMIT: usize = 32 * 1024 * 1024;
const PROMPT_CHECKPOINT_PROJECTION: &str = "prompt_history";
const PROMPT_CHECKPOINT_SHAPE_VERSION: u32 = 1;
/// Semantic compatibility of the prompt-history reducer.
///
/// Bump this only when projection/folding logic changes such that a prefix
/// produced by the previous reducer can differ from a full replay under the
/// new reducer. Ordinary package releases do not invalidate checkpoints;
/// payload layout changes are governed separately by
/// `PROMPT_CHECKPOINT_SHAPE_VERSION`.
const PROMPT_CHECKPOINT_REDUCER_VERSION: &str = "prompt-history-v5-usage-continuation-rounds";
pub const USER_COMMAND_OUTPUT_PREVIEW_BYTES: usize = 8 * 1024;
/// Recent provider-message budget retained verbatim across model summaries.
/// The unit is the same honest provider-neutral bytes/4 estimate used by the
/// conversation savings ledger, not an exact model tokenizer.
pub const COMPACTION_RECENT_ESTIMATED_TOKENS: u64 = 24_000;
const COMPACTION_MIN_RECENT_PRIOR_TURNS: usize = 2;

/// Read-only CAS port used only when a durable compaction node is projected.
///
/// Keeping this separate from [`StoreHandle`] prevents ordinary event-store
/// implementations from acquiring an unrelated artifact-storage obligation.
#[async_trait]
pub trait ArtifactReader: Send + Sync {
    async fn read_artifact(&self, artifact: &ArtifactRef) -> Result<Vec<u8>, HaiderError>;
}

/// Branch/agent-scoped committed-history compiler.
pub struct PromptHistoryCompiler;

#[derive(Debug)]
pub struct PromptCompactionPlanRequest<'a> {
    pub session_id: &'a SessionId,
    pub branch_id: Option<&'a BranchId>,
    pub agent_id: Option<&'a AgentId>,
    pub current_run: &'a RunId,
    pub operation_id: String,
    pub resume_cause: CompactionResume,
}

/// Daemon-lifetime prompt cache.
///
/// Durable journal bytes remain the only authority: the cache first samples
/// the session head, reads only the missing suffix, and keys a compiled
/// projection by that head plus its compaction epoch and complete branch,
/// agent, and current-run scope. Resident journals are capped across sessions,
/// and each retained session owns one incrementally updated tree/fact index.
/// On restart the cache may seed one exact timeline from a validated terminal
/// compaction-boundary checkpoint; any absent or unreadable checkpoint falls
/// back to the same journal fold from zero.
#[derive(Default)]
pub struct PromptHistoryCache {
    #[cfg(feature = "rss-census")]
    session_limit: PromptSessionLimit,
    sessions: Mutex<HashMap<SessionId, CachedPromptSession>>,
    // Compilation temporarily owns a session outside `sessions` across store
    // awaits. Serialize its readers and idle compaction so an overlapping
    // caller cannot mistake that ownership transfer for a cold cache.
    operations: Mutex<HashMap<SessionId, std::sync::Weak<Mutex<()>>>>,
    touch_clock: AtomicU64,
}

/// Opt-in daemon-retention counters. They expose only allocation/count shape;
/// journal content never crosses this diagnostic seam.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct PromptHistoryRetentionStats {
    pub sessions: usize,
    #[cfg_attr(feature = "rss-census", serde(rename = "body_policy_charge_bytes"))]
    pub body_bytes: usize,
    #[cfg_attr(feature = "rss-census", serde(rename = "envelope_policy_charge_bytes"))]
    pub envelope_bytes: usize,
    #[cfg_attr(
        feature = "rss-census",
        serde(rename = "projection_policy_charge_bytes")
    )]
    pub projection_bytes: usize,
    pub envelopes: usize,
    pub exact_projections: usize,
    pub append_prefixes: usize,
    pub journal_index_entries: usize,
    pub tree_entries: usize,
}

#[cfg(feature = "rss-census")]
#[derive(Serialize)]
struct PromptCensusRow {
    session_id: SessionId,
    envelope_policy_charge_bytes: usize,
    projection_policy_charge_bytes: usize,
    node_spine_bytes_estimate: usize,
    index_slots_bytes_lower_bound: usize,
    retained_reply_text_bytes: Option<usize>,
    active_reply_arenas: usize,
    completed_reply_arenas: usize,
    bodies_evicted: bool,
    head_seq: u64,
}

#[derive(Default)]
struct CachedPromptSession {
    last_touched: u64,
    bodies_evicted: bool,
    retained_envelope_bytes: usize,
    head_seq: u64,
    revision: Option<PromptJournalRevision>,
    mutation_generation: Option<u64>,
    journal_prefix_compacted: bool,
    compaction_epochs: HashMap<PromptTimelineKey, u64>,
    envelopes: Vec<RawEnvelope>,
    projections: HashMap<PromptProjectionKey, CachedExactProjection>,
    append_prefixes: HashMap<PromptProjectionScope, CachedCompiledPrefix>,
    render_facts: JournalFactsIndex,
    tree_index: TreeProjection,
    lineage_scopes: HashMap<Option<BranchId>, LineageIndex>,
    checkpoint_base: Option<PromptCheckpointBase>,
    checkpoint_node_collision: bool,
    boundary_projector: TranscriptProjector,
    boundaries: HashMap<PromptTimelineKey, PromptBoundary>,
    saved_boundaries: HashMap<PromptTimelineKey, u64>,
    active_reply_arenas: HashMap<ReplyActiveKey, (u8, ReplyArenaWriter)>,
    completed_reply_arenas: HashMap<ReplyCompletedKey, (u64, ReplyText)>,
}

#[derive(Clone, PartialEq, Eq)]
struct PromptJournalRevision {
    head_seq: u64,
    head_event_id: EventId,
}

impl From<(u64, EventId)> for PromptJournalRevision {
    fn from((head_seq, head_event_id): (u64, EventId)) -> Self {
        Self {
            head_seq,
            head_event_id,
        }
    }
}

type ReplyScope = (Option<RunId>, Option<BranchId>, Option<AgentId>);
type ReplyActiveKey = (ReplyScope, ItemId);
type ReplyCompletedKey = (ReplyScope, u8, usize, blake3::Hash);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PromptProjectionKey {
    head_seq: u64,
    compaction_epoch: u64,
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
    current_run: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PromptProjectionScope {
    compaction_epoch: u64,
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PromptTimelineKey {
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
}

struct PromptCheckpointBase {
    timeline: PromptTimelineKey,
    prefix_node_ids: Vec<NodeId>,
    prefix_run_ids: Vec<RunId>,
}

#[derive(Clone)]
struct PromptBoundary {
    through_seq: u64,
    event_id: EventId,
    run_id: RunId,
}

#[derive(Clone)]
struct CachedCompiledPrefix {
    head_seq: u64,
    current_run: RunId,
    current_run_terminal: bool,
    projection: Option<Arc<CompiledPromptProjection>>,
    body_bytes: usize,
    cursor: PromptProjectionCursor,
}

#[derive(Clone)]
struct CachedExactProjection {
    projection: Option<Arc<CompiledPromptProjection>>,
    body_bytes: usize,
    cursor: PromptProjectionCursor,
}

#[derive(Clone)]
enum PromptProjectionCursor {
    Journal,
    Tree { head_node: NodeId },
}

#[derive(Serialize, Deserialize)]
struct DurablePromptCheckpoint {
    shape_version: u32,
    reducer_version: String,
    through_seq: u64,
    boundary_event_id: EventId,
    boundary_run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch_id: Option<BranchId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_id: Option<AgentId>,
    compaction_epoch: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prefix_node_ids: Vec<NodeId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prefix_run_ids: Vec<RunId>,
    messages: Vec<serde_json::Value>,
    stable_history_end: usize,
    current_user_start: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_compaction_summary_end: Option<usize>,
}

/// Provider-facing prompt projection plus ephemeral cache boundaries.
///
/// The message vector is byte-for-byte the same projection returned by the
/// legacy compiler entry points. Boundary metadata is deliberately separate
/// from the journal so request adapters can annotate cacheable prefixes
/// without changing replay or compaction semantics.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledPromptProjection {
    pub messages: Vec<Message>,
    /// Exclusive end of immutable completed history.
    pub stable_history_end: usize,
    /// Index of the accepted current-user message, or `messages.len()` for an
    /// idle projection.
    pub current_user_start: usize,
    /// Exclusive end of the latest active compaction-summary message.
    pub latest_compaction_summary_end: Option<usize>,
}

impl CompiledPromptProjection {
    /// Signed/native blocks are route-specific. Removing foreign blocks also
    /// remaps the cache and compaction boundaries through any emptied message.
    pub fn retain_opaque_family(&mut self, family: &str) {
        let mut boundaries = vec![0];
        let mut retained = 0_usize;
        for message in &mut self.messages {
            message.blocks.retain(|block| !matches!(block, Block::ProviderOpaque { provider, .. } if provider != family));
            retained += usize::from(!message.blocks.is_empty());
            boundaries.push(retained);
        }
        self.messages.retain(|message| !message.blocks.is_empty());
        let remap = |boundary: usize| boundaries[boundary.min(boundaries.len() - 1)];
        self.stable_history_end = remap(self.stable_history_end);
        self.current_user_start = remap(self.current_user_start);
        self.latest_compaction_summary_end = self.latest_compaction_summary_end.map(remap);
    }

    fn from_rendered(rendered: RenderedJournal) -> Self {
        let current_user_start = rendered
            .current_user_start
            .unwrap_or(rendered.messages.len());
        Self {
            stable_history_end: current_user_start,
            current_user_start,
            latest_compaction_summary_end: None,
            messages: rendered.messages,
        }
    }
}

impl PromptHistoryCompiler {
    /// Reduces the newest durable conversation-savings event. This journal
    /// fallback heals the narrow crash window between the authoritative event
    /// append and its redundant `sessions.meta_json` projection update.
    pub async fn latest_context_economy(
        store: &dyn StoreHandle,
        session_id: &SessionId,
    ) -> Result<Option<haider_protocol::context::ContextEconomy>, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        let mut latest: Option<haider_protocol::context::ContextSavingsEvent> = None;
        let mut last_conversation = None;
        let mut last_output = None;
        for envelope in envelopes {
            let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
                envelope.payload.decode_event()
            else {
                continue;
            };
            let Some(event) = ContextSavingsEvent::try_from_extension_item(&item)
                .map_err(|error| corrupt(format!("context-savings event is malformed: {error}")))?
            else {
                continue;
            };
            if let Some(existing) = &latest {
                if event.session_operation_count < existing.session_operation_count {
                    return Err(corrupt("context-savings operation count moved backwards"));
                }
                if event.session_operation_count == existing.session_operation_count
                    && event != *existing
                {
                    return Err(corrupt("equal context-savings coordinates disagree"));
                }
            }
            match event.layer {
                haider_protocol::context::ContextSavingsLayer::Conversation => {
                    last_conversation = Some(event.clone());
                }
                haider_protocol::context::ContextSavingsLayer::ToolOutput => {
                    last_output = Some(event.clone());
                }
            }
            latest = Some(event);
        }
        Ok(
            latest.map(|event| haider_protocol::context::ContextEconomy {
                cumulative_estimated_tokens_saved: event.session_cumulative_estimated_tokens_saved,
                operation_count: event.session_operation_count,
                last_event: last_conversation,
                last_output_event: last_output,
            }),
        )
    }

    /// Compiles the active durable tree. This entry point is sufficient for an
    /// uncompacted tree; encountering a committed compaction without a CAS
    /// reader is store corruption, never permission to resurrect its prefix.
    pub async fn compile(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<Vec<Message>, HaiderError> {
        Self::compile_provider_projection(store, session_id, branch_id, agent_id, current_run)
            .await
            .map(|projection| projection.messages)
    }

    /// Compiles the active durable tree with provider-neutral cache boundary
    /// metadata. This is additive; [`Self::compile`] retains its exact return
    /// type and message bytes for existing consumers.
    pub async fn compile_provider_projection(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<CompiledPromptProjection, HaiderError> {
        Self::compile_projection(store, None, session_id, branch_id, agent_id, current_run).await
    }

    /// Compiles the active durable tree and resolves committed compaction
    /// summaries through `artifacts`.
    pub async fn compile_with_artifacts(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<Vec<Message>, HaiderError> {
        Self::compile_provider_projection_with_artifacts(
            store,
            artifacts,
            session_id,
            branch_id,
            agent_id,
            current_run,
        )
        .await
        .map(|projection| projection.messages)
    }

    /// Artifact-resolving compiler entry point with ephemeral cache boundary
    /// metadata for the live provider projection.
    pub async fn compile_provider_projection_with_artifacts(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<CompiledPromptProjection, HaiderError> {
        Self::compile_projection(
            store,
            Some(artifacts),
            session_id,
            branch_id,
            agent_id,
            current_run,
        )
        .await
    }

    /// Legacy journal renderer retained as an explicit equivalence oracle.
    /// Production calls [`Self::compile`] or [`Self::compile_with_artifacts`].
    #[doc(hidden)]
    pub async fn compile_journal(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<Vec<Message>, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        render_journal(
            &envelopes,
            &envelopes,
            branch_id,
            agent_id,
            Some(current_run),
            true,
        )
        .map(|rendered| rendered.messages)
    }

    async fn compile_projection(
        store: &dyn StoreHandle,
        artifacts: Option<&dyn ArtifactReader>,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<CompiledPromptProjection, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        compile_projection_from_envelopes(
            store,
            artifacts,
            session_id,
            branch_id,
            agent_id,
            current_run,
            &envelopes,
        )
        .await
    }

    /// Creates an empty daemon-lifetime incremental cache.
    #[must_use]
    pub fn cache() -> PromptHistoryCache {
        PromptHistoryCache::default()
    }

    /// Compiles through a daemon-lifetime incremental journal/projection
    /// cache. The returned value is always equivalent to a fresh compile at
    /// the sampled durable head.
    pub async fn compile_cached_provider_projection_with_artifacts(
        cache: &PromptHistoryCache,
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<CompiledPromptProjection, HaiderError> {
        cache
            .compile_provider_projection_with_artifacts(
                store,
                artifacts,
                session_id,
                branch_id,
                agent_id,
                current_run,
            )
            .await
    }

    /// Compiles the terminal active head without inventing a current user
    /// turn. Used by the idle-only manual compaction operation.
    pub async fn compile_idle_with_artifacts(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<Vec<Message>, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        let ancestry = tree
            .latest_ancestry(&envelopes, &lineage, agent_id, lineage.head.as_ref())?
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "there is no durable history to compact",
                    false,
                )
            })?;
        let tree_head_seq = ancestry.last().map_or(0, |entry| entry.seq);
        let mut projection =
            compile_ancestry(&envelopes, &ancestry, None, Some(artifacts), agent_id, None).await?;
        let tail = envelopes
            .iter()
            .filter(|envelope| {
                envelope.seq > tree_head_seq && scoped(envelope, branch_id, agent_id)
            })
            .cloned()
            .collect::<Vec<_>>();
        let rendered = render_journal(&tail, &envelopes, branch_id, agent_id, None, false)?;
        projection.messages.extend(rendered.messages);
        Ok(projection.messages)
    }

    /// Round 5 — the idle compile plus its latest prior-compaction boundary,
    /// so a MANUAL compaction's replay request marks the same breakpoint the
    /// live lane would (metadata parity, not a fresh cache epoch claim).
    pub async fn compile_idle_with_artifacts_and_boundary(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<(Vec<Message>, Option<usize>), HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        let ancestry = tree
            .latest_ancestry(&envelopes, &lineage, agent_id, lineage.head.as_ref())?
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "there is no durable history to compact",
                    false,
                )
            })?;
        let tree_head_seq = ancestry.last().map_or(0, |entry| entry.seq);
        let mut projection =
            compile_ancestry(&envelopes, &ancestry, None, Some(artifacts), agent_id, None).await?;
        let boundary = projection.latest_compaction_summary_end;
        let tail = envelopes
            .iter()
            .filter(|envelope| {
                envelope.seq > tree_head_seq && scoped(envelope, branch_id, agent_id)
            })
            .cloned()
            .collect::<Vec<_>>();
        let rendered = render_journal(&tail, &envelopes, branch_id, agent_id, None, false)?;
        projection.messages.extend(rendered.messages);
        Ok((projection.messages, boundary))
    }

    /// Returns the latest committed tree head in one branch/agent scope.
    #[doc(hidden)]
    pub async fn latest_head(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<Option<NodeId>, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        if legacy_journal_only(&envelopes, branch_id, agent_id) {
            return Ok(None);
        }
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        Ok(tree
            .latest_ancestry(&envelopes, &lineage, agent_id, lineage.head.as_ref())?
            .and_then(|ancestry| ancestry.last().map(|entry| entry.node.node.clone())))
    }

    /// Plans the largest safe prefix preceding `current_run`. The caller must
    /// durably append the returned intent before private summarization.
    pub async fn plan_compaction(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        request: PromptCompactionPlanRequest<'_>,
    ) -> Result<crate::PlannedContextCompaction, HaiderError> {
        let PromptCompactionPlanRequest {
            session_id,
            branch_id,
            agent_id,
            current_run,
            operation_id,
            resume_cause,
        } = request;
        let envelopes = read_all(store, session_id).await?;
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        let ancestry = tree
            .ancestry_for_run(&envelopes, &lineage, agent_id, current_run)?
            .ok_or_else(|| {
                corrupt(format!(
                    "cannot compact run {current_run} without a durable tree head"
                ))
            })?;
        let current_start = ancestry
            .iter()
            .position(|entry| entry.run_id.as_ref() == Some(current_run))
            .ok_or_else(|| corrupt(format!("tree ancestry omits current run {current_run}")))?;
        let prior_user_turns = ancestry[..current_start]
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(
                    entry.node.kind,
                    NodeKind::UserTurn { .. } | NodeKind::PeerTurn { .. } | NodeKind::Agent { .. }
                )
                .then_some(index)
            })
            .collect::<Vec<_>>();
        if prior_user_turns.len() < COMPACTION_MIN_RECENT_PRIOR_TURNS.saturating_add(1) {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "there is not enough older clean-turn history to compact",
                false,
            ));
        }
        let full_projection = compile_ancestry(
            &envelopes,
            &ancestry,
            None,
            Some(artifacts),
            agent_id,
            Some(current_run),
        )
        .await?;
        let mut retained_turns = 0_usize;
        let mut retain_from = current_start;
        for candidate in prior_user_turns.iter().rev().copied() {
            retained_turns = retained_turns.saturating_add(1);
            retain_from = candidate;
            let covered_projection = compile_ancestry(
                &envelopes,
                &ancestry[..candidate],
                None,
                Some(artifacts),
                agent_id,
                None,
            )
            .await?;
            let retained = full_projection
                .messages
                .get(covered_projection.messages.len()..full_projection.current_user_start)
                .ok_or_else(|| corrupt("clean compaction boundary exceeds active projection"))?;
            let retained_tokens = serde_json::to_vec(retained)
                .map(|bytes| {
                    u64::try_from(bytes.len())
                        .unwrap_or(u64::MAX)
                        .saturating_add(3)
                        / 4
                })
                .unwrap_or(u64::MAX);
            if retained_turns >= COMPACTION_MIN_RECENT_PRIOR_TURNS
                && retained_tokens >= COMPACTION_RECENT_ESTIMATED_TOKENS
            {
                break;
            }
        }

        let protected_runs = envelopes
            .iter()
            .filter_map(|envelope| {
                let EventPayload::ToolResult { result, .. } =
                    envelope.payload.decode_event().ok()?
                else {
                    return None;
                };
                (!result.images.is_empty())
                    .then(|| envelope.run_id.clone())
                    .flatten()
            })
            .collect::<HashSet<_>>();
        let protected_from = ancestry[..current_start]
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let protected_attachment = match &entry.node.kind {
                    NodeKind::UserTurn { attachments, .. } => {
                        attachments.iter().any(|attachment| {
                            matches!(
                                attachment,
                                AttachmentBlock::Image { .. } | AttachmentBlock::Skill { .. }
                            )
                        })
                    }
                    NodeKind::Agent { .. } | NodeKind::PeerTurn { .. } => false,
                    _ => return None,
                };
                (protected_attachment
                    || entry
                        .run_id
                        .as_ref()
                        .is_some_and(|run_id| protected_runs.contains(run_id)))
                .then_some(index)
            })
            .min();
        if let Some(protected_from) = protected_from {
            retain_from = retain_from.min(protected_from);
        }

        let latest_prior_compaction = ancestry[..current_start]
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry.node.kind, NodeKind::Compaction { .. }).then_some(index)
            })
            .next_back();
        if latest_prior_compaction.is_some_and(|index| retain_from <= index) {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "protected or recent history reaches an active prior compaction boundary",
                false,
            ));
        }
        let covers_to = retain_from.checked_sub(1).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                "there is no prior history prefix to compact",
                false,
            )
        })?;
        let covered_projection = compile_ancestry(
            &envelopes,
            &ancestry[..retain_from],
            None,
            Some(artifacts),
            agent_id,
            None,
        )
        .await?;
        if covered_projection.messages.is_empty()
            || covered_projection.messages.len() > full_projection.current_user_start
        {
            return Err(corrupt(
                "compaction planner produced an invalid message boundary",
            ));
        }
        Ok(crate::PlannedContextCompaction {
            intent: CompactionIntent {
                operation_id,
                covers_from: ancestry[0].node.node.clone(),
                covers_to: ancestry[covers_to].node.node.clone(),
                resume_cause,
            },
            covered_message_count: covered_projection.messages.len(),
        })
    }

    /// Rebuilds the exact original messages named by a compaction intent.
    /// Active summary artifacts are deliberately ignored, so a replacement
    /// summary never receives an older summary as input.
    pub async fn compile_compaction_source(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
        intent: &CompactionIntent,
    ) -> Result<Vec<Message>, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        let ancestry = match tree.ancestry_for_run(&envelopes, &lineage, agent_id, current_run)? {
            Some(ancestry) => ancestry,
            None => tree
                .latest_ancestry(&envelopes, &lineage, agent_id, lineage.head.as_ref())?
                .ok_or_else(|| corrupt("compaction source has no active ancestry"))?,
        };
        let from = ancestry
            .iter()
            .position(|entry| entry.node.node == intent.covers_from)
            .ok_or_else(|| corrupt("compaction source is missing covers_from"))?;
        let to = ancestry
            .iter()
            .position(|entry| entry.node.node == intent.covers_to)
            .ok_or_else(|| corrupt("compaction source is missing covers_to"))?;
        if from > to {
            return Err(corrupt("compaction source coverage is reversed"));
        }
        let indexed_facts = JournalFactsIndex::build(&envelopes);
        let mut fragments = HashMap::<Option<BranchId>, Vec<&RawEnvelope>>::new();
        for envelope in &envelopes {
            if envelope.agent_id.as_ref() == agent_id {
                fragments
                    .entry(envelope.branch_id.clone())
                    .or_default()
                    .push(envelope);
            }
        }
        let mut messages = Vec::new();
        let mut selected = Vec::new();
        let mut owner = None::<Option<BranchId>>;
        let mut current_user_seen = false;
        let mut current_user_start = None;
        for entry in &ancestry[from..=to] {
            if owner.as_ref() != Some(&entry.owner_branch) {
                if let Some(previous_owner) = owner.take() {
                    flush_verbatim(
                        &mut selected,
                        &indexed_facts,
                        previous_owner.as_ref(),
                        agent_id,
                        None,
                        &mut current_user_seen,
                        &mut current_user_start,
                        &mut messages,
                    )?;
                }
                owner = Some(entry.owner_branch.clone());
            }
            if let Some(scoped) = fragments.get(&entry.owner_branch) {
                let start = scoped.partition_point(|envelope| envelope.seq <= entry.fragment_after);
                let end = scoped.partition_point(|envelope| envelope.seq <= entry.seq);
                selected.extend(
                    scoped[start..end]
                        .iter()
                        .map(|envelope| (*envelope).clone()),
                );
            }
        }
        if let Some(owner) = owner {
            flush_verbatim(
                &mut selected,
                &indexed_facts,
                owner.as_ref(),
                agent_id,
                None,
                &mut current_user_seen,
                &mut current_user_start,
                &mut messages,
            )?;
        }
        let boundary = messages.len();
        let mut projection = CompiledPromptProjection {
            messages,
            stable_history_end: boundary,
            current_user_start: boundary,
            latest_compaction_summary_end: None,
        };
        apply_structural_trim_events(&envelopes, &ancestry, agent_id, None, &mut projection)?;
        Ok(projection.messages)
    }

    /// Plans an idle compaction while retaining the same protected recent
    /// suffix as automatic summarization.
    pub async fn plan_idle_compaction(
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        operation_id: String,
    ) -> Result<crate::PlannedContextCompaction, HaiderError> {
        let envelopes = read_all(store, session_id).await?;
        let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
        let tree = TreeProjection::build(&envelopes);
        let ancestry = tree
            .latest_ancestry(&envelopes, &lineage, agent_id, lineage.head.as_ref())?
            .ok_or_else(|| {
                HaiderError::new(
                    ErrorCode::InvalidArgument,
                    "there is no durable history to compact",
                    false,
                )
            })?;
        let full_projection =
            compile_ancestry(&envelopes, &ancestry, None, Some(artifacts), agent_id, None).await?;
        let mut retain_from = ancestry.len();
        let protected_runs = envelopes
            .iter()
            .filter_map(|envelope| {
                let EventPayload::ToolResult { result, .. } =
                    envelope.payload.decode_event().ok()?
                else {
                    return None;
                };
                (!result.images.is_empty())
                    .then(|| envelope.run_id.clone())
                    .flatten()
            })
            .collect::<HashSet<_>>();
        if let Some(protected_from) = ancestry
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let protected_attachment = match &entry.node.kind {
                    NodeKind::UserTurn { attachments, .. } => {
                        attachments.iter().any(|attachment| {
                            matches!(
                                attachment,
                                AttachmentBlock::Image { .. } | AttachmentBlock::Skill { .. }
                            )
                        })
                    }
                    NodeKind::Agent { .. } | NodeKind::PeerTurn { .. } => false,
                    _ => return None,
                };
                (protected_attachment
                    || entry
                        .run_id
                        .as_ref()
                        .is_some_and(|run_id| protected_runs.contains(run_id)))
                .then_some(index)
            })
            .min()
        {
            retain_from = retain_from.min(protected_from);
        }
        let latest_prior_compaction = ancestry
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry.node.kind, NodeKind::Compaction { .. }).then_some(index)
            })
            .next_back();
        if latest_prior_compaction.is_some_and(|index| retain_from <= index) {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "protected history reaches an active prior compaction boundary",
                false,
            ));
        }
        let covers_to = retain_from.checked_sub(1).ok_or_else(|| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                "there is no clean history prefix to compact",
                false,
            )
        })?;
        let covered_projection = compile_ancestry(
            &envelopes,
            &ancestry[..retain_from],
            None,
            Some(artifacts),
            agent_id,
            None,
        )
        .await?;
        if covered_projection.messages.is_empty()
            || covered_projection.messages.len() > full_projection.messages.len()
        {
            return Err(corrupt(
                "idle compaction planner produced an invalid message boundary",
            ));
        }
        Ok(crate::PlannedContextCompaction {
            intent: CompactionIntent {
                operation_id,
                covers_from: ancestry[0].node.node.clone(),
                covers_to: ancestry[covers_to].node.node.clone(),
                resume_cause: CompactionResume::ManualIdle,
            },
            covered_message_count: covered_projection.messages.len(),
        })
    }
}

impl PromptHistoryCache {
    async fn lock_session(&self, session_id: &SessionId) -> tokio::sync::OwnedMutexGuard<()> {
        let mut operations = self.operations.lock().await;
        operations.retain(|_, operation| operation.strong_count() > 0);
        let operation = operations
            .get(session_id)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| {
                let operation = Arc::new(Mutex::new(()));
                operations.insert(session_id.clone(), Arc::downgrade(&operation));
                operation
            });
        drop(operations);
        operation.lock_owned().await
    }

    /// Samples one cache's retained shape for the opt-in memory-attribution
    /// harness. This is diagnostic only; cache admission never reads it.
    #[cfg(feature = "rss-census")]
    pub async fn rss_census_retention(&self) -> (PromptHistoryRetentionStats, serde_json::Value) {
        let sessions = self.sessions.lock().await;
        let mut stats = PromptHistoryRetentionStats {
            sessions: sessions.len(),
            ..PromptHistoryRetentionStats::default()
        };
        let mut per_session = Vec::with_capacity(sessions.len());
        let mut projections = Vec::with_capacity(sessions.len());
        for (id, cached) in sessions.iter() {
            stats.envelopes += cached.envelopes.len();
            stats.exact_projections += cached.projections.len();
            stats.append_prefixes += cached.append_prefixes.len();
            stats.journal_index_entries += cached.render_facts.entry_count();
            stats.tree_entries += cached.tree_index.ordered.len();
            let slots = [
                cached.projections.capacity(),
                cached.append_prefixes.capacity(),
                cached.render_facts.timelines.capacity(),
                cached.tree_index.by_id.capacity(),
                cached.tree_index.by_run.capacity(),
                cached.lineage_scopes.capacity(),
            ]
            .into_iter()
            .fold(0, usize::saturating_add);
            projections.push(cached.projection_charges().collect::<Vec<_>>());
            per_session.push(PromptCensusRow {
                session_id: id.clone(),
                envelope_policy_charge_bytes: cached.retained_envelope_allocation_bytes(),
                projection_policy_charge_bytes: 0,
                node_spine_bytes_estimate: cached
                    .tree_index
                    .ordered
                    .capacity()
                    .saturating_mul(size_of::<IndexedTreeEntry>()),
                index_slots_bytes_lower_bound: slots.saturating_mul(4 * size_of::<usize>()),
                retained_reply_text_bytes: None,
                active_reply_arenas: cached.active_reply_arenas.len(),
                completed_reply_arenas: cached.completed_reply_arenas.len(),
                bodies_evicted: cached.bodies_evicted,
                head_seq: cached.head_seq,
            });
        }
        drop(sessions);

        let mut total_spine = 0_usize;
        let mut total_slots = 0_usize;
        for (row, charges) in per_session.iter_mut().zip(projections) {
            row.projection_policy_charge_bytes = CachedPromptSession::projection_charge(charges);
            stats.envelope_bytes = stats
                .envelope_bytes
                .saturating_add(row.envelope_policy_charge_bytes);
            stats.projection_bytes = stats
                .projection_bytes
                .saturating_add(row.projection_policy_charge_bytes);
            total_spine = total_spine.saturating_add(row.node_spine_bytes_estimate);
            total_slots = total_slots.saturating_add(row.index_slots_bytes_lower_bound);
        }
        stats.body_bytes = stats.envelope_bytes.saturating_add(stats.projection_bytes);
        let detail = serde_json::json!({
            "estimate_notice": "Logical policy charge can count shared text more than once. Retained reply text is unmeasured. Slot estimates exclude nested allocations.",
            "sessions": stats.sessions,
            "projection_policy_charge_bytes": stats.projection_bytes,
            "envelope_policy_charge_bytes": stats.envelope_bytes,
            "node_spine_bytes_estimate": total_spine,
            "index_slots_bytes_lower_bound": total_slots,
            "retained_reply_text_bytes": null,
            "per_session": per_session,
        });
        (stats, detail)
    }

    pub async fn retention_stats(&self) -> PromptHistoryRetentionStats {
        let sessions = self.sessions.lock().await;
        let mut stats = PromptHistoryRetentionStats {
            sessions: sessions.len(),
            ..PromptHistoryRetentionStats::default()
        };
        for cached in sessions.values() {
            let envelope_bytes = cached.retained_envelope_allocation_bytes();
            let projection_bytes = cached.retained_projection_bytes();
            stats.body_bytes = stats
                .body_bytes
                .saturating_add(envelope_bytes)
                .saturating_add(projection_bytes);
            stats.envelope_bytes = stats.envelope_bytes.saturating_add(envelope_bytes);
            stats.projection_bytes = stats.projection_bytes.saturating_add(projection_bytes);
            stats.envelopes = stats.envelopes.saturating_add(cached.envelopes.len());
            stats.exact_projections = stats
                .exact_projections
                .saturating_add(cached.projections.len());
            stats.append_prefixes = stats
                .append_prefixes
                .saturating_add(cached.append_prefixes.len());
            stats.journal_index_entries = stats
                .journal_index_entries
                .saturating_add(cached.render_facts.entry_count());
            stats.tree_entries = stats
                .tree_entries
                .saturating_add(cached.tree_index.ordered.len());
        }
        stats
    }

    /// Retains the compiled cross-run prefix and only the journal suffix after
    /// that prefix. A terminal idle boundary makes the older decoded journal
    /// and its indexes redundant: the next run can extend from the compiled
    /// prefix, while a shape the suffix cannot prove still falls back to a
    /// complete journal replay.
    pub async fn compact_session_history(&self, session_id: &SessionId) -> usize {
        let _operation = self.lock_session(session_id).await;
        haider_platform::phase_trace::measure_active(
            haider_platform::phase_trace::Phase::ProviderViewCompile,
            async {
                let mut sessions = self.sessions.lock().await;
                let Some(cached) = sessions.get_mut(session_id) else {
                    return 0;
                };
                let before = cached.retained_heap_bytes();
                cached.compact_to_append_prefixes();
                before.saturating_sub(cached.retained_heap_bytes())
            },
        )
        .await
    }

    /// Resolves the latest selected tree node from the same transactionally
    /// advanced projection used to compile provider history. `None` means the
    /// caller must use the journal oracle because no usable resident revision
    /// exists; `Some(None)` proves that the selected timeline is node-less.
    pub async fn latest_tree_head(
        &self,
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<Option<Option<NodeId>>, HaiderError> {
        let _operation = self.lock_session(session_id).await;
        haider_platform::phase_trace::measure_active(
            haider_platform::phase_trace::Phase::ProviderViewCompile,
            async {
                let Some(mut cached) = self.sessions.lock().await.remove(session_id) else {
                    return Ok(None);
                };
                let timeline = PromptTimelineKey {
                    branch_id: branch_id.cloned(),
                    agent_id: agent_id.cloned(),
                };
                let resolved: Result<Option<Option<NodeId>>, HaiderError> = async {
                    if cached.bodies_evicted
                        || cached.revision.is_none()
                        || cached
                            .checkpoint_base
                            .as_ref()
                            .is_some_and(|base| base.timeline != timeline)
                    {
                        return Ok(None);
                    }
                    if advance_cached_prompt_suffix(store, session_id, &timeline, &mut cached)
                        .await?
                        .is_none()
                    {
                        return Ok(None);
                    }
                    if cached.checkpoint_base.is_some() {
                        // A restored checkpoint omits ancestor nodes. Rebuild
                        // their resident index once, rather than treating the
                        // omitted parent as corruption or replaying every actor.
                        let mut rebuilt =
                            replay_cached_session(store, session_id, cached.head_seq).await?;
                        if rebuilt.revision == cached.revision
                            && rebuilt.mutation_generation == cached.mutation_generation
                        {
                            // Keep the validated prefix through idle compaction.
                            // A concurrent journal rewrite must discard it.
                            rebuilt.projections = std::mem::take(&mut cached.projections);
                            rebuilt.append_prefixes = std::mem::take(&mut cached.append_prefixes);
                            rebuilt.saved_boundaries = std::mem::take(&mut cached.saved_boundaries);
                        }
                        cached = rebuilt;
                    }
                    if legacy_journal_only(&cached.envelopes, branch_id, agent_id) {
                        return Ok(Some(None));
                    }
                    let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
                    cached
                        .tree_index
                        .latest_ancestry(
                            &cached.envelopes,
                            &lineage,
                            agent_id,
                            lineage.head.as_ref(),
                        )
                        .map(|ancestry| {
                            Some(ancestry.and_then(|ancestry| {
                                ancestry.last().map(|entry| entry.node.node.clone())
                            }))
                        })
                }
                .await;
                self.install(session_id.clone(), cached).await;
                resolved
            },
        )
        .await
    }

    /// Drops journal-reconstructible bodies and compiled cursor shells for one
    /// quiescent session. The daemon calls this only after proving the journal
    /// is still at the same idle head.
    pub async fn evict_session_bodies(&self, session_id: &SessionId) -> usize {
        let _operation = self.lock_session(session_id).await;
        let mut sessions = self.sessions.lock().await;
        let Some(cached) = sessions.get_mut(session_id) else {
            return 0;
        };
        let released = cached.retained_heap_bytes();
        cached.evict_bodies();
        released
    }

    async fn compile_provider_projection_with_artifacts(
        &self,
        store: &dyn StoreHandle,
        artifacts: &dyn ArtifactReader,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<CompiledPromptProjection, HaiderError> {
        let _operation = self.lock_session(session_id).await;
        haider_platform::phase_trace::measure_active(
            haider_platform::phase_trace::Phase::ProviderViewCompile,
            async {
            let timeline = PromptTimelineKey {
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
            };
            let mut cached = self
                .sessions
                .lock()
                .await
                .remove(session_id)
                .unwrap_or_default();
            let transactionally_observed_head = if !cached.bodies_evicted && cached.revision.is_some() {
                advance_cached_prompt_suffix(store, session_id, &timeline, &mut cached).await?
            } else {
                None
            };
            let mut cold_mutation_generation = None;
            let head_seq = match transactionally_observed_head {
                Some(head_seq) => head_seq,
                None => {
                    let latest = store.latest_seq(session_id).await?;
                    let boundary = prompt_authority_probe(store, session_id, latest).await?;
                    cold_mutation_generation = boundary.observed_mutation_generation;
                    boundary
                        .observed_head
                        .as_ref()
                        .map_or(latest, |(seq, _)| *seq)
                }
            };
            if transactionally_observed_head.is_none()
                && cached.revision.is_some()
                && cached.mutation_generation.is_none()
            {
                cached = CachedPromptSession::default();
            }
            if cached.head_seq > head_seq {
                cached = CachedPromptSession::default();
            } else if cached.bodies_evicted {
                let saved_boundaries = std::mem::take(&mut cached.saved_boundaries);
                let retained_projections = std::mem::take(&mut cached.projections);
                let retained_append_prefixes = std::mem::take(&mut cached.append_prefixes);
                cached = replay_cached_session(store, session_id, head_seq).await?;
                cached.saved_boundaries = saved_boundaries;
                if !cached.envelopes.iter().any(|envelope| {
                    haider_protocol::retraction::PromptRetractedV1::from_payload_value(
                        &envelope.payload,
                    )
                    .is_some()
                }) {
                    cached.projections = retained_projections;
                    cached.append_prefixes = retained_append_prefixes;
                }
            }

            // A checkpoint truncates only ONE exact branch+agent timeline. A
            // later request for another timeline must not inherit that prefix.
            if cached
                .checkpoint_base
                .as_ref()
                .is_some_and(|base| base.timeline != timeline)
            {
                cached = CachedPromptSession::default();
            }
            if cached.head_seq == 0
                && let Some(loaded) =
                    load_prompt_checkpoint(store, session_id, &timeline, head_seq, current_run).await
            {
                let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
                let scope = PromptProjectionScope {
                    compaction_epoch: loaded.compaction_epoch,
                    branch_id: timeline.branch_id.clone(),
                    agent_id: timeline.agent_id.clone(),
                };
                cached.head_seq = loaded.prefix.head_seq;
                cached.revision = Some(PromptJournalRevision {
                    head_seq: loaded.prefix.head_seq,
                    head_event_id: loaded.boundary_event_id,
                });
                cached
                    .compaction_epochs
                    .insert(timeline.clone(), loaded.compaction_epoch);
                cached.checkpoint_base = Some(PromptCheckpointBase {
                    timeline: timeline.clone(),
                    prefix_node_ids: loaded.prefix_node_ids,
                    prefix_run_ids: loaded.prefix_run_ids,
                });
                cached
                    .lineage_scopes
                    .insert(timeline.branch_id.clone(), lineage.index);
                cached.append_prefixes.insert(scope, loaded.prefix);
            }

            let previous_compaction_epochs = cached.compaction_epochs.clone();
            let mut cursor = cached.head_seq;
            let mut invalidation_after_omitted_prefix = false;
            'read_suffix: while cursor < head_seq {
                let page = store
                    .read_for(
                        haider_platform::phase_trace::StoreReadCaller::PromptHistory,
                        session_id,
                        cursor,
                        crate::sealed_read_limit(cursor, head_seq, HISTORY_PAGE),
                    )
                    .await?;
                let before = cached.envelopes.len();
                for envelope in page {
                    if envelope.seq > head_seq {
                        break;
                    }
                    if haider_protocol::retraction::PromptRetractedV1::from_payload_value(
                        &envelope.payload,
                    )
                    .is_some_and(|fact| fact.prompt_seq <= cached.head_seq)
                    {
                        cached = replay_cached_session(store, session_id, head_seq).await?;
                        break 'read_suffix;
                    }
                    cursor = envelope.seq;
                    let affects_checkpoint_timeline = envelope.branch_id == timeline.branch_id
                        && envelope.agent_id == timeline.agent_id;
                    if cached.push_envelope(envelope) {
                        invalidation_after_omitted_prefix |=
                            cached.has_omitted_journal_prefix() && affects_checkpoint_timeline;
                    }
                }
                if cached.envelopes.len() == before {
                    return Err(corrupt(format!(
                        "prompt cache could not read durable head {head_seq} after sequence {cursor}"
                    )));
                }
            }
            cached.flush_boundary_rows();

            // A later compaction resets the model context again. The prior
            // checkpoint cannot derive the new overlay without its omitted tree;
            // replay once from zero, then install the newer boundary checkpoint.
            if invalidation_after_omitted_prefix || cached.checkpoint_node_collision {
                cached = replay_cached_session(store, session_id, head_seq).await?;
            }
            if cached.head_seq < head_seq {
                cached.head_seq = head_seq;
                let changed_timelines = cached
                    .compaction_epochs
                    .iter()
                    .filter(|(timeline, epoch)| {
                        previous_compaction_epochs.get(*timeline) != Some(*epoch)
                    })
                    .map(|(timeline, _)| timeline.clone())
                    .collect::<HashSet<_>>();
                if !changed_timelines.is_empty() {
                    cached.append_prefixes.retain(|scope, _| {
                        !changed_timelines.contains(&PromptTimelineKey {
                            branch_id: scope.branch_id.clone(),
                            agent_id: scope.agent_id.clone(),
                        })
                    });
                    cached.projections.retain(|key, _| {
                        !changed_timelines.contains(&PromptTimelineKey {
                            branch_id: key.branch_id.clone(),
                            agent_id: key.agent_id.clone(),
                        })
                    });
                }
            }
            if cached.mutation_generation.is_none()
                && let Some(expected_generation) = cold_mutation_generation
            {
                let boundary = prompt_authority_probe(store, session_id, cached.head_seq).await?;
                let confirms_revision = match cached.revision.as_ref() {
                    Some(revision) => boundary.confirms_fence(
                        revision.head_seq,
                        &revision.head_event_id,
                        expected_generation,
                    ),
                    None => cached.head_seq == 0 && boundary.observed_head.is_none(),
                };
                if boundary.observed_mutation_generation == Some(expected_generation)
                    && confirms_revision
                {
                    cached.mutation_generation = Some(expected_generation);
                } else {
                    let replay_head = boundary
                        .observed_head
                        .as_ref()
                        .map_or(cached.head_seq, |(seq, _)| *seq);
                    cached = replay_cached_session(store, session_id, replay_head).await?;
                }
            }

            let compaction_epoch = cached.compaction_epoch(&timeline);
            let scope = PromptProjectionScope {
                compaction_epoch,
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
            };
            if cached.has_omitted_journal_prefix() && !cached.append_prefixes.contains_key(&scope) {
                // A decoded checkpoint that cannot enter the existing suffix
                // extension seam proves nothing; rebuild with the oracle.
                cached = replay_cached_session(store, session_id, head_seq).await?;
            }
            let compaction_epoch = cached.compaction_epoch(&timeline);
            let scope = PromptProjectionScope {
                compaction_epoch,
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
            };
            let key = PromptProjectionKey {
                head_seq,
                compaction_epoch,
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
                current_run: current_run.clone(),
            };
            if let Some(projection) = cached
                .projections
                .get(&key)
                .and_then(|cached| cached.projection.as_ref())
                .cloned()
            {
                let projection = projection.as_ref().clone();
                self.install(session_id.clone(), cached).await;
                return Ok(projection);
            }
            let previous_exact = cached
                .projections
                .iter()
                .filter(|(candidate, _)| {
                    candidate.head_seq < head_seq
                        && candidate.compaction_epoch == compaction_epoch
                        && candidate.branch_id == key.branch_id
                        && candidate.agent_id == key.agent_id
                        && candidate.current_run == *current_run
                })
                .filter(|(_, projection)| projection.projection.is_some())
                .max_by_key(|(candidate, _)| candidate.head_seq)
                .map(|(candidate, projection)| (candidate.head_seq, projection.clone()));
            let append_prefix = cached
                .append_prefixes
                .get(&scope)
                .filter(|prefix| {
                    prefix.projection.is_some()
                        && prefix.head_seq < head_seq
                        && prefix.current_run != *current_run
                })
                .cloned();
            let (projection, projection_cursor) = if let Some(prefix) = append_prefix {
                if let Some(extended) =
                    extend_compiled_projection(&prefix, &cached, branch_id, agent_id, current_run)?
                {
                    extended
                } else {
                    if cached.has_omitted_journal_prefix() {
                        cached = replay_cached_session(store, session_id, head_seq).await?;
                    }
                    compile_projection_from_cache(
                        &mut cached,
                        store,
                        Some(artifacts),
                        session_id,
                        branch_id,
                        agent_id,
                        current_run,
                    )
                    .await?
                }
            } else if previous_exact.is_some() {
                let (prefix_head_seq, prefix) = previous_exact
                    .as_ref()
                    .ok_or_else(|| corrupt("exact prompt prefix disappeared"))?;
                if let Some(extended) = extend_exact_projection(
                    *prefix_head_seq,
                    prefix,
                    &cached,
                    branch_id,
                    agent_id,
                    current_run,
                )? {
                    extended
                } else {
                    if cached.has_omitted_journal_prefix() {
                        cached = replay_cached_session(store, session_id, head_seq).await?;
                    }
                    compile_projection_from_cache(
                        &mut cached,
                        store,
                        Some(artifacts),
                        session_id,
                        branch_id,
                        agent_id,
                        current_run,
                    )
                    .await?
                }
            } else {
                compile_projection_from_cache(
                    &mut cached,
                    store,
                    Some(artifacts),
                    session_id,
                    branch_id,
                    agent_id,
                    current_run,
                )
                .await?
            };
            let projection_body_bytes = serialized_body_bytes(&projection.messages);
            let projection = Arc::new(projection);
            // Keep the earliest request boundary for a live run. Later tool-round
            // recompiles intentionally suppress that run's assistant/tool output;
            // replacing this prefix at their later head would make those facts
            // fall before the next run's suffix and disappear permanently.
            if cached
                .append_prefixes
                .get(&scope)
                .is_none_or(|prefix| prefix.projection.is_none() || prefix.current_run != *current_run)
                && cached.can_seed_append_prefix(branch_id, agent_id, current_run, head_seq)
            {
                let current_run_terminal = cached
                    .render_facts
                    .facts(branch_id, agent_id)?
                    .and_then(|facts| facts.terminal.get(current_run))
                    .is_some_and(RunState::is_terminal);
                cached.append_prefixes.insert(
                    scope,
                    CachedCompiledPrefix {
                        head_seq,
                        current_run: current_run.clone(),
                        current_run_terminal,
                        projection: Some(Arc::clone(&projection)),
                        body_bytes: projection_body_bytes,
                        cursor: projection_cursor.clone(),
                    },
                );
            }
            // One exact projection per branch+agent timeline is sufficient. The
            // append prefix above keeps the earlier live-run boundary when it is
            // semantically distinct; both maps share the same Arc at installation
            // instead of cloning the complete message vector.
            cached.projections.retain(|candidate, _| {
                candidate.branch_id != key.branch_id || candidate.agent_id != key.agent_id
            });
            cached.projections.insert(
                key,
                CachedExactProjection {
                    projection: Some(Arc::clone(&projection)),
                    body_bytes: projection_body_bytes,
                    cursor: projection_cursor,
                },
            );

            if cached.checkpoint_base.is_none()
                && let Some(boundary) = cached.boundaries.get(&timeline).cloned()
                && cached
                    .saved_boundaries
                    .get(&timeline)
                    .is_none_or(|saved| *saved < boundary.through_seq)
            {
                match build_prompt_checkpoint(
                    store,
                    artifacts,
                    session_id,
                    &timeline,
                    &boundary,
                    &cached.envelopes,
                )
                .await
                {
                    Ok(checkpoint) => match store.put_projection_checkpoint(checkpoint).await {
                        Ok(()) => {
                            cached
                                .saved_boundaries
                                .insert(timeline.clone(), boundary.through_seq);
                        }
                        Err(error) => tracing::debug!(
                            session_id = %session_id,
                            boundary_seq = boundary.through_seq,
                            ?error,
                            "prompt projection checkpoint write failed; journal replay remains authoritative"
                        ),
                    },
                    Err(error) => tracing::debug!(
                        session_id = %session_id,
                        boundary_seq = boundary.through_seq,
                        ?error,
                        "prompt projection checkpoint build failed; journal replay remains authoritative"
                    ),
                }
            }
            self.install(session_id.clone(), cached).await;
            Ok(projection.as_ref().clone())
            },
        )
        .await
    }

    async fn install(&self, session_id: SessionId, mut cached: CachedPromptSession) {
        let last_touched = self
            .touch_clock
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        cached.last_touched = last_touched;
        let mut sessions = self.sessions.lock().await;
        #[cfg(feature = "rss-census")]
        let session_limit = self.session_limit.0;
        #[cfg(not(feature = "rss-census"))]
        let session_limit = PROMPT_CACHE_SESSION_LIMIT;
        let candidate_is_current = sessions.get(&session_id).is_none_or(|current| {
            cached.mutation_generation > current.mutation_generation
                || (cached.mutation_generation == current.mutation_generation
                    && cached.head_seq >= current.head_seq)
        });
        if candidate_is_current {
            if !sessions.contains_key(&session_id)
                && sessions.len() >= session_limit
                && let Some(evicted) = sessions
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_touched)
                    .map(|(session_id, _)| session_id.clone())
            {
                sessions.remove(&evicted);
            }
            sessions.insert(session_id, cached);
            while sessions
                .values()
                .map(CachedPromptSession::retained_heap_bytes)
                .fold(0_usize, usize::saturating_add)
                > PROMPT_CACHE_RETAINED_BYTES_LIMIT
            {
                let Some(compacted) = sessions
                    .iter()
                    .filter(|(_, entry)| !entry.bodies_evicted && !entry.journal_prefix_compacted)
                    .min_by_key(|(_, entry)| entry.last_touched)
                    .map(|(session_id, _)| session_id.clone())
                else {
                    break;
                };
                if let Some(entry) = sessions.get_mut(&compacted) {
                    entry.compact_to_append_prefixes();
                }
            }
            while sessions
                .values()
                .map(CachedPromptSession::retained_heap_bytes)
                .fold(0_usize, usize::saturating_add)
                > PROMPT_CACHE_RETAINED_BYTES_LIMIT
            {
                let Some(evicted) = sessions
                    .iter()
                    .filter(|(_, entry)| !entry.bodies_evicted)
                    .min_by_key(|(_, entry)| entry.last_touched)
                    .map(|(session_id, _)| session_id.clone())
                else {
                    break;
                };
                if let Some(entry) = sessions.get_mut(&evicted) {
                    entry.evict_bodies();
                }
            }
        } else if let Some(current) = sessions.get_mut(&session_id) {
            current.last_touched = last_touched;
        }
    }
}

/// Advances a resident compiled projection from one transactionally bounded
/// prompt-relevant suffix. A revision mismatch, rewind, retraction, or an
/// event that invalidates an omitted prefix discards the candidate and
/// rebuilds from journal authority.
async fn advance_cached_prompt_suffix(
    store: &dyn StoreHandle,
    session_id: &SessionId,
    timeline: &PromptTimelineKey,
    cached: &mut CachedPromptSession,
) -> Result<Option<u64>, HaiderError> {
    let Some(mut expected) = cached.revision.clone() else {
        return Ok(None);
    };
    let Some(expected_mutation_generation) = cached.mutation_generation else {
        return Ok(None);
    };
    if expected.head_seq != cached.head_seq {
        return Ok(None);
    }

    let omitted_prefix = cached.has_omitted_journal_prefix();
    let mut cursor = cached.head_seq;
    let mut first_page = true;
    let mut invalidates_omitted_prefix = false;
    loop {
        let page = store
            .read_reducer_page_with_boundary_for(
                haider_platform::phase_trace::StoreReadCaller::PromptHistory,
                session_id,
                crate::ReducerPageCursor::fenced(cursor, expected.head_seq),
                HISTORY_PAGE,
                PROMPT_SUFFIX_PAGE_BYTES,
                PROMPT_PROJECTION_PAYLOAD_KINDS,
            )
            .await?;
        let confirms_expected = page.confirms_fence(
            expected.head_seq,
            &expected.head_event_id,
            expected_mutation_generation,
        );
        let Some(observed_mutation_generation) = page.observed_mutation_generation else {
            return Ok(None);
        };
        let Some(observed) = page.observed_head.map(PromptJournalRevision::from) else {
            return Ok(None);
        };
        let valid_boundary = observed_mutation_generation == expected_mutation_generation
            && (observed == expected
                || (observed.head_seq > expected.head_seq && confirms_expected));
        let impossible_exact_page =
            first_page && observed == expected && !page.envelopes.is_empty();
        if !valid_boundary || impossible_exact_page {
            *cached = replay_cached_session(store, session_id, observed.head_seq).await?;
            return Ok(Some(observed.head_seq));
        }

        for envelope in &page.envelopes {
            if haider_protocol::retraction::PromptRetractedV1::from_payload_value(&envelope.payload)
                .is_some_and(|fact| fact.prompt_seq <= cached.head_seq)
            {
                *cached = replay_cached_session(store, session_id, observed.head_seq).await?;
                return Ok(Some(observed.head_seq));
            }
        }
        if page.envelopes.is_empty() {
            cached.flush_boundary_rows();
            if omitted_prefix && invalidates_omitted_prefix {
                *cached = replay_cached_session(store, session_id, observed.head_seq).await?;
            } else {
                cached.head_seq = observed.head_seq;
                cached.revision = Some(observed.clone());
                cached.mutation_generation = Some(observed_mutation_generation);
            }
            return Ok(Some(observed.head_seq));
        }

        let next_cursor = page
            .envelopes
            .last()
            .map_or(cursor, |envelope| envelope.seq);
        if next_cursor <= cursor || next_cursor > observed.head_seq {
            return Err(corrupt("prompt suffix projection did not advance"));
        }
        for envelope in page.envelopes {
            let changed_timeline = PromptTimelineKey {
                branch_id: envelope.branch_id.clone(),
                agent_id: envelope.agent_id.clone(),
            };
            let affects_checkpoint_timeline = changed_timeline == *timeline;
            if cached.push_envelope(envelope) {
                cached.append_prefixes.retain(|scope, _| {
                    scope.branch_id != changed_timeline.branch_id
                        || scope.agent_id != changed_timeline.agent_id
                });
                cached.projections.retain(|key, _| {
                    key.branch_id != changed_timeline.branch_id
                        || key.agent_id != changed_timeline.agent_id
                });
                invalidates_omitted_prefix |= affects_checkpoint_timeline;
            }
        }
        cursor = next_cursor;
        if cursor == observed.head_seq {
            cached.flush_boundary_rows();
            if omitted_prefix && invalidates_omitted_prefix {
                *cached = replay_cached_session(store, session_id, observed.head_seq).await?;
            } else {
                cached.head_seq = observed.head_seq;
                cached.revision = Some(observed.clone());
                cached.mutation_generation = Some(observed_mutation_generation);
            }
            return Ok(Some(observed.head_seq));
        }
        expected = observed;
        first_page = false;
    }
}

async fn replay_cached_session(
    store: &dyn StoreHandle,
    session_id: &SessionId,
    mut head_seq: u64,
) -> Result<CachedPromptSession, HaiderError> {
    loop {
        let initial = prompt_authority_probe(store, session_id, head_seq).await?;
        let Some(initial_generation) = initial.observed_mutation_generation else {
            return replay_cached_session_without_authority(store, session_id, head_seq).await;
        };
        head_seq = initial
            .observed_head
            .as_ref()
            .map_or(head_seq, |(seq, _)| *seq);
        let mut cached =
            replay_cached_session_without_authority(store, session_id, head_seq).await?;
        let final_boundary = prompt_authority_probe(store, session_id, head_seq).await?;
        let confirms_revision = match cached.revision.as_ref() {
            Some(revision) => final_boundary.confirms_fence(
                revision.head_seq,
                &revision.head_event_id,
                initial_generation,
            ),
            None => head_seq == 0 && final_boundary.observed_head.is_none(),
        };
        if final_boundary.observed_mutation_generation == Some(initial_generation)
            && confirms_revision
        {
            cached.mutation_generation = Some(initial_generation);
            return Ok(cached);
        }
        head_seq = final_boundary
            .observed_head
            .as_ref()
            .map_or(head_seq, |(seq, _)| *seq);
    }
}

async fn replay_cached_session_without_authority(
    store: &dyn StoreHandle,
    session_id: &SessionId,
    head_seq: u64,
) -> Result<CachedPromptSession, HaiderError> {
    haider_platform::phase_trace::measure_active(
        haider_platform::phase_trace::Phase::PromptHistoryReplay,
        async {
    let mut cached = CachedPromptSession::default();
    let mut cursor = 0;
    while cursor < head_seq {
        let page = store
            .read_for(
                haider_platform::phase_trace::StoreReadCaller::PromptHistory,
                session_id,
                cursor,
                crate::sealed_read_limit(cursor, head_seq, HISTORY_PAGE),
            )
            .await?;
        let before = cached.envelopes.len();
        for envelope in page {
            if envelope.seq > head_seq {
                break;
            }
            cursor = envelope.seq;
            cached.push_envelope(envelope);
        }
        if cached.envelopes.len() == before {
            return Err(corrupt(format!(
                "prompt cache could not read durable head {head_seq} after sequence {cursor}"
            )));
        }
    }
    cached.flush_boundary_rows();
    cached.head_seq = head_seq;
    Ok(cached)
        },
    ).await
}

async fn prompt_authority_probe(
    store: &dyn StoreHandle,
    session_id: &SessionId,
    head_seq: u64,
) -> Result<crate::ReducerPage, HaiderError> {
    store
        .read_reducer_page_with_boundary_for(
            haider_platform::phase_trace::StoreReadCaller::PromptHistory,
            session_id,
            if head_seq == 0 {
                crate::ReducerPageCursor::after(0)
            } else {
                crate::ReducerPageCursor::fenced(head_seq, head_seq)
            },
            1,
            1,
            PROMPT_PROJECTION_PAYLOAD_KINDS,
        )
        .await
}

/// Rebinds independently decoded reply facts to one arena while any replay
/// loop advances across store pages. Callers retain the resulting ranges;
/// these maps only carry append authority and the short completed-to-node
/// handoff.
fn canonicalize_reply_envelope(
    envelope: &mut RawEnvelope,
    active_reply_arenas: &mut HashMap<ReplyActiveKey, (u8, ReplyArenaWriter)>,
    completed_reply_arenas: &mut HashMap<ReplyCompletedKey, (u64, ReplyText)>,
) {
    fn lane(item: &TurnItem) -> Option<(u8, &ReplyText)> {
        match item {
            TurnItem::AgentMessage { text } | TurnItem::IncompleteAgentMessage { text, .. } => {
                Some((0, text))
            }
            TurnItem::Reasoning { summary } => Some((1, summary)),
            _ => None,
        }
    }

    fn content_key(scope: &ReplyScope, lane: u8, text: &ReplyText) -> Option<ReplyCompletedKey> {
        Some((scope.clone(), lane, text.len(), text.arena_digest()?))
    }

    fn writer_for(lane: u8) -> ReplyArenaWriter {
        if lane == 0 {
            ReplyArenaWriter::new().with_standard_provider_json_views()
        } else {
            ReplyArenaWriter::new()
        }
    }

    let scope = (
        envelope.run_id.clone(),
        envelope.branch_id.clone(),
        envelope.agent_id.clone(),
    );
    let Ok(event) = envelope.payload.decode_event() else {
        return;
    };
    let replacement = match event {
        EventPayload::Item(ItemEvent::Started { item_id, item }) => {
            let Some((item_lane, text)) = lane(&item) else {
                return;
            };
            let mut writer = writer_for(item_lane);
            let range = writer.append_shared(text);
            active_reply_arenas.insert((scope, item_id), (item_lane, writer));
            Some(range)
        }
        EventPayload::Item(ItemEvent::Delta { item_id, delta }) => {
            let (inferred_lane, text) = match &delta {
                ItemDelta::Text { text } => (0, text),
                ItemDelta::Reasoning { text } => (1, text),
                _ => return,
            };
            let (_, writer) = active_reply_arenas
                .entry((scope, item_id))
                .or_insert_with(|| (inferred_lane, writer_for(inferred_lane)));
            Some(writer.append_shared(text))
        }
        EventPayload::Item(ItemEvent::Completed { item_id, item }) => {
            let Some((item_lane, stored)) = lane(&item) else {
                return;
            };
            let canonical = active_reply_arenas
                .remove(&(scope.clone(), item_id))
                .map(|(_, writer)| writer.seal())
                .filter(|candidate| candidate == stored)
                .unwrap_or_else(|| stored.clone());
            if item_lane == 0
                && let Some(key) = content_key(&scope, item_lane, &canonical)
            {
                completed_reply_arenas.insert(key, (envelope.seq, canonical.clone()));
            }
            Some(canonical)
        }
        EventPayload::NodeCommitted(node) => {
            let NodeKind::AssistantCommit { text, .. } = node.kind else {
                return;
            };
            content_key(&scope, 0, &text)
                .and_then(|key| completed_reply_arenas.remove(&key))
                .map(|(_, canonical)| canonical)
                .filter(|canonical| canonical == &text)
        }
        _ => None,
    };
    if let Some(text) = replacement {
        let _ = envelope.payload.replace_reply_text(text);
    }
    let oldest_handoff = envelope.seq.saturating_sub(64);
    completed_reply_arenas.retain(|_, (completed_seq, _)| *completed_seq >= oldest_handoff);
}

/// Omitted metadata cannot become provider output when the current run
/// becomes history. Command origins and context savings are different: the
/// render prepass consumes them even when their own row is omitted.
fn omitted_prompt_metadata(envelope: &RawEnvelope) -> bool {
    if envelope.render.prompt != PromptRender::Omit
        || envelope
            .payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("item")
        || !matches!(
            envelope
                .payload
                .get("event")
                .and_then(serde_json::Value::as_str),
            Some("started" | "completed")
        )
    {
        return false;
    }
    let Some(item) = envelope.payload.get("item") else {
        return false;
    };
    if item.get("item").and_then(serde_json::Value::as_str) != Some("extension") {
        return false;
    }
    item.get("kind")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| {
            !matches!(
                kind,
                haider_protocol::item::USER_COMMAND_ORIGIN_EXTENSION_KIND
                    | haider_protocol::context::CONTEXT_SAVINGS_EXTENSION_KIND
                    | haider_protocol::context::CONTEXT_SAVINGS_OUTPUT_EXTENSION_KIND
            )
        })
}

impl CachedPromptSession {
    fn has_omitted_journal_prefix(&self) -> bool {
        self.checkpoint_base.is_some() || self.journal_prefix_compacted
    }

    fn retained_envelope_allocation_bytes(&self) -> usize {
        if self.bodies_evicted {
            return 0;
        }
        // `envelope_weight_bytes` charges each initialized vector slot. Add
        // the live Vec's spare slots so eviction decisions reflect its actual
        // retained allocation rather than only its logical length.
        let envelope_capacity_slack = self
            .envelopes
            .capacity()
            .saturating_sub(self.envelopes.len())
            .saturating_mul(std::mem::size_of::<RawEnvelope>());
        self.retained_envelope_bytes
            .saturating_add(envelope_capacity_slack)
    }

    // Preserve prefix-first charging when an exact projection aliases it.
    fn projection_charges(&self) -> impl Iterator<Item = (usize, usize)> {
        self.append_prefixes
            .values()
            .map(|p| (&p.projection, p.body_bytes))
            .chain(
                self.projections
                    .values()
                    .map(|p| (&p.projection, p.body_bytes)),
            )
            .filter_map(|(projection, bytes)| {
                projection
                    .as_ref()
                    .map(|p| (Arc::as_ptr(p) as usize, bytes))
            })
            .take_while(|_| !self.bodies_evicted)
    }

    fn projection_charge(charges: impl IntoIterator<Item = (usize, usize)>) -> usize {
        let mut seen = HashSet::new();
        charges
            .into_iter()
            .filter_map(|(id, bytes)| seen.insert(id).then_some(bytes))
            .fold(0, usize::saturating_add)
    }

    fn retained_projection_bytes(&self) -> usize {
        Self::projection_charge(self.projection_charges())
    }

    fn retained_heap_bytes(&self) -> usize {
        self.retained_envelope_allocation_bytes()
            .saturating_add(self.retained_projection_bytes())
    }

    fn evict_bodies(&mut self) {
        self.retained_envelope_bytes = 0;
        self.bodies_evicted = true;
        // `clear` would drop the values but retain the body-owning allocation.
        self.envelopes = Vec::new();
        // These cursor-key maps are derived from the journal too. Replacing
        // them releases both values and hash-table capacity; keeping empty
        // projection shells made long-lived idle sessions retain one key per
        // compiled timeline for no semantic benefit.
        self.append_prefixes = HashMap::new();
        self.projections = HashMap::new();
        self.render_facts = JournalFactsIndex::default();
        self.tree_index = TreeProjection::default();
        self.lineage_scopes.clear();
        self.checkpoint_base = None;
        self.journal_prefix_compacted = false;
        self.checkpoint_node_collision = false;
        self.boundary_projector = TranscriptProjector::default();
        self.boundaries.clear();
        self.active_reply_arenas.clear();
        self.completed_reply_arenas.clear();
    }

    fn compact_to_append_prefixes(&mut self) {
        self.append_prefixes
            .retain(|_, prefix| prefix.projection.is_some());
        let Some(retain_after) = self
            .append_prefixes
            .values()
            .map(|prefix| prefix.head_seq)
            .min()
        else {
            self.evict_bodies();
            return;
        };
        self.journal_prefix_compacted = true;

        // Most exact projections name the completed run and cannot answer the
        // next run. Manual retry is the exception: a fresh run deliberately
        // recompiles the original failed run's immutable prompt source. Keep
        // only exact entries for a retained append-prefix source; both maps
        // share the same Arc, so this retains keys rather than a second body.
        let retained_source_runs = self
            .append_prefixes
            .values()
            .map(|prefix| prefix.current_run.clone())
            .collect::<HashSet<_>>();
        self.projections.retain(|key, projection| {
            retained_source_runs.contains(&key.current_run) && projection.projection.is_some()
        });
        self.envelopes = std::mem::take(&mut self.envelopes)
            .into_iter()
            .filter(|envelope| {
                if envelope.seq > retain_after {
                    return true;
                }
                // The compiled prompt prefix replaces provider-visible journal
                // bodies, but a newer tree node can still name an older parent.
                // Retain only that lightweight node ancestry spine so branch,
                // fork, retry, and compaction lineage remains independently
                // checkable without retaining tool/event bodies.
                matches!(
                    envelope.payload.decode_event(),
                    Ok(EventPayload::NodeCommitted(_))
                )
            })
            .collect();
        self.envelopes.shrink_to_fit();
        self.retained_envelope_bytes = self
            .envelopes
            .iter()
            .map(envelope_weight_bytes)
            .fold(0_usize, usize::saturating_add);
        self.render_facts = JournalFactsIndex::build(&self.envelopes);
        self.tree_index = TreeProjection::build(&self.envelopes);
        self.checkpoint_node_collision = false;

        let mut boundary_projector = TranscriptProjector::default();
        let mut boundary_rows = Vec::new();
        for envelope in &self.envelopes {
            boundary_rows.extend(boundary_projector.push(envelope));
        }
        boundary_rows.extend(boundary_projector.flush_unresolved_tools());
        self.boundary_projector = boundary_projector;
        self.boundaries.clear();
        self.note_boundary_rows(boundary_rows);
        self.active_reply_arenas.clear();
        self.completed_reply_arenas.clear();
        self.bodies_evicted = false;
    }

    fn note_compaction(&mut self, envelope: &RawEnvelope) {
        self.compaction_epochs.insert(
            PromptTimelineKey {
                branch_id: envelope.branch_id.clone(),
                agent_id: envelope.agent_id.clone(),
            },
            envelope.seq,
        );
    }

    fn compaction_epoch(&self, timeline: &PromptTimelineKey) -> u64 {
        self.compaction_epochs.get(timeline).copied().unwrap_or(0)
    }

    /// Advances every session-wide index from one decoded journal envelope.
    /// Returns whether the envelope starts a new compaction epoch.
    fn push_envelope(&mut self, mut envelope: RawEnvelope) -> bool {
        self.canonicalize_reply_envelope(&mut envelope);
        let revision = PromptJournalRevision {
            head_seq: envelope.seq,
            head_event_id: envelope.event_id.clone(),
        };
        self.retained_envelope_bytes = self
            .retained_envelope_bytes
            .saturating_add(envelope_weight_bytes(&envelope));
        let envelope_index = self.envelopes.len();
        let payload = envelope.payload.decode_event().ok();
        let checkpoint_node_collision = self
            .checkpoint_base
            .as_ref()
            .zip(payload.as_ref())
            .is_some_and(|(base, payload)| {
                let EventPayload::NodeCommitted(node) = payload else {
                    return false;
                };
                envelope.agent_id == base.timeline.agent_id
                    && self
                        .lineage_scopes
                        .get(&base.timeline.branch_id)
                        .is_some_and(|lineage| {
                            lineage.admits(envelope.branch_id.as_ref(), envelope.seq)
                        })
                    && base
                        .prefix_node_ids
                        .binary_search_by(|candidate| candidate.as_str().cmp(node.node.as_str()))
                        .is_ok()
            });
        self.checkpoint_node_collision |= checkpoint_node_collision;
        let is_compaction = matches!(
            payload.as_ref(),
            Some(EventPayload::NodeCommitted(TreeNode {
                kind: NodeKind::Compaction { .. },
                ..
            }))
        );
        if is_compaction {
            self.note_compaction(&envelope);
        }
        let is_retraction =
            haider_protocol::retraction::PromptRetractedV1::from_payload_value(&envelope.payload)
                .is_some();
        if is_retraction {
            self.append_prefixes.clear();
            self.projections.clear();
        }
        let is_context_savings = payload.as_ref().is_some_and(|payload| {
            let EventPayload::Item(ItemEvent::Completed { item, .. }) = payload else {
                return false;
            };
            matches!(item, TurnItem::Extension { kind, .. } if kind == CONTEXT_SAVINGS_EXTENSION_KIND)
        });
        if is_context_savings {
            let timeline = PromptTimelineKey {
                branch_id: envelope.branch_id.clone(),
                agent_id: envelope.agent_id.clone(),
            };
            self.append_prefixes.retain(|scope, _| {
                scope.branch_id != timeline.branch_id || scope.agent_id != timeline.agent_id
            });
            self.projections.retain(|key, _| {
                key.branch_id != timeline.branch_id || key.agent_id != timeline.agent_id
            });
        }
        self.render_facts.push_decoded(&envelope, payload.as_ref());
        self.tree_index
            .push(envelope_index, &envelope, payload.as_ref());
        let rows = self.boundary_projector.push(&envelope);
        self.envelopes.push(envelope);
        self.revision = Some(revision);
        self.note_boundary_rows(rows);
        is_compaction || is_context_savings || is_retraction
    }

    /// Keeps reply ranges canonical while prompt history crosses its 256-event
    /// read boundary. Store pages are independently decoded; this small fold
    /// carries only the active append authority and the short completed-to-node
    /// handoff, so the cached journal never retains one string per delta.
    fn canonicalize_reply_envelope(&mut self, envelope: &mut RawEnvelope) {
        canonicalize_reply_envelope(
            envelope,
            &mut self.active_reply_arenas,
            &mut self.completed_reply_arenas,
        );
    }

    fn indexed_ancestry_for_run(
        &self,
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
    ) -> Result<Option<Vec<TreeEntry>>, HaiderError> {
        self.tree_index
            .ancestry_for_run(&self.envelopes, lineage, agent_id, current_run)
    }

    fn indexed_extension_for_run(
        &self,
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
        stop_node: &NodeId,
    ) -> Result<Option<Vec<TreeEntry>>, HaiderError> {
        self.tree_index.descendant_extension_for_run(
            &self.envelopes,
            lineage,
            agent_id,
            current_run,
            stop_node,
        )
    }

    /// A projection captured after current-run items have already committed
    /// cannot become the next run's prefix: those items are deliberately
    /// hidden while their run is current, but must appear once it is prior
    /// history. Keep an earlier safe prefix when one exists, or skip seeding
    /// so the next run performs the indexed full fold.
    fn can_seed_append_prefix(
        &self,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
        current_run: &RunId,
        head_seq: u64,
    ) -> bool {
        // Tree-backed histories can jump directly to this run's first node,
        // keeping the one-time safety check proportional to the live run
        // rather than to all retained ancestry. Legacy node-less journals use
        // zero because they have no equivalent durable boundary.
        let run_key = (agent_id.cloned(), current_run.clone());
        let start_after = self.tree_index.by_run.get(&run_key).and_then(|indices| {
            indices.iter().find_map(|index| {
                let indexed = self.tree_index.ordered.get(*index)?;
                let envelope = self.envelopes.get(indexed.envelope_index)?;
                (envelope.branch_id.as_ref() == branch_id).then_some(indexed.fragment_after)
            })
        });
        let start = start_after.map_or(0, |seq| {
            self.envelopes
                .partition_point(|envelope| envelope.seq <= seq)
        });
        let end = self
            .envelopes
            .partition_point(|envelope| envelope.seq <= head_seq);
        !self.envelopes[start..end].iter().any(|envelope| {
            envelope.seq <= head_seq
                && envelope.run_id.as_ref() == Some(current_run)
                && scoped(envelope, branch_id, agent_id)
                && !omitted_prompt_metadata(envelope)
                && envelope.payload.decode_event().is_ok_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::Item(_) | EventPayload::ToolResult { .. }
                    )
                })
        })
    }

    fn flush_boundary_rows(&mut self) {
        let rows = self.boundary_projector.flush_unresolved_tools();
        self.note_boundary_rows(rows);
    }

    fn note_boundary_rows(
        &mut self,
        rows: impl IntoIterator<Item = haider_protocol::pipe::SidecarRow>,
    ) {
        for row in rows {
            if !row.is_compaction_boundary() {
                continue;
            }
            let Some(boundary) = self
                .envelopes
                .iter()
                .rev()
                .find(|envelope| envelope.seq == row.seq())
            else {
                continue;
            };
            let Some(run_id) = boundary.run_id.clone() else {
                continue;
            };
            let timeline = PromptTimelineKey {
                branch_id: boundary.branch_id.clone(),
                agent_id: boundary.agent_id.clone(),
            };
            let candidate = PromptBoundary {
                through_seq: boundary.seq,
                event_id: boundary.event_id.clone(),
                run_id,
            };
            if self
                .boundaries
                .get(&timeline)
                .is_none_or(|current| current.through_seq < candidate.through_seq)
            {
                self.boundaries.insert(timeline, candidate);
            }
        }
    }
}

struct LoadedPromptCheckpoint {
    compaction_epoch: u64,
    boundary_event_id: EventId,
    prefix_node_ids: Vec<NodeId>,
    prefix_run_ids: Vec<RunId>,
    prefix: CachedCompiledPrefix,
}

fn prompt_timeline_key(timeline: &PromptTimelineKey) -> String {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "branch_id": timeline.branch_id,
        "agent_id": timeline.agent_id,
    }))
    .unwrap_or_default();
    format!("v1:{}", blake3::hash(&bytes).to_hex())
}

fn prompt_checkpoint_reducer_version() -> String {
    PROMPT_CHECKPOINT_REDUCER_VERSION.to_owned()
}

async fn load_prompt_checkpoint(
    store: &dyn StoreHandle,
    session_id: &SessionId,
    timeline: &PromptTimelineKey,
    head_seq: u64,
    current_run: &RunId,
) -> Option<LoadedPromptCheckpoint> {
    let timeline_key = prompt_timeline_key(timeline);
    let stored = match store
        .projection_checkpoint(session_id, PROMPT_CHECKPOINT_PROJECTION, &timeline_key)
        .await
    {
        Ok(stored) => stored?,
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                ?error,
                "prompt projection checkpoint read failed; replaying journal"
            );
            return None;
        }
    };
    let mut decoded = match serde_json::from_slice::<DurablePromptCheckpoint>(&stored.payload) {
        Ok(decoded) => decoded,
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                ?error,
                "prompt projection checkpoint payload is corrupt; replaying journal"
            );
            return None;
        }
    };
    if decoded.shape_version != PROMPT_CHECKPOINT_SHAPE_VERSION
        || decoded.reducer_version != prompt_checkpoint_reducer_version()
        || decoded.through_seq == 0
        || decoded.through_seq > head_seq
        || decoded.through_seq != stored.through_seq
        || decoded.boundary_event_id != stored.boundary_event_id
        || decoded.boundary_run_id == *current_run
        || decoded.branch_id != timeline.branch_id
        || decoded.agent_id != timeline.agent_id
        || decoded.compaction_epoch == 0
        || decoded.compaction_epoch > decoded.through_seq
        || decoded.stable_history_end != decoded.messages.len()
        || decoded.current_user_start != decoded.messages.len()
        || decoded
            .latest_compaction_summary_end
            .is_none_or(|boundary| boundary == 0 || boundary > decoded.messages.len())
    {
        return None;
    }
    let boundary = match store
        .read_for(
            haider_platform::phase_trace::StoreReadCaller::PromptHistory,
            session_id,
            decoded.through_seq.saturating_sub(1),
            1,
        )
        .await
    {
        Ok(events) => events.into_iter().next()?,
        Err(error) => {
            tracing::debug!(
                session_id = %session_id,
                ?error,
                "prompt checkpoint boundary could not be read; replaying journal"
            );
            return None;
        }
    };
    if boundary.seq != decoded.through_seq
        || boundary.event_id != decoded.boundary_event_id
        || boundary.run_id.as_ref() != Some(&decoded.boundary_run_id)
        || boundary.branch_id != decoded.branch_id
        || boundary.agent_id != decoded.agent_id
    {
        return None;
    }
    let Ok(EventPayload::RunState(boundary_state)) = boundary.payload.decode_event() else {
        return None;
    };
    if !boundary_state.is_terminal() {
        return None;
    }
    // Recover only the compacted prefix's tree head. It is usually the
    // compaction node itself, but scanning through the terminal boundary also
    // covers a valid committed node between compaction and terminal state.
    let mut anchor_cursor = decoded.compaction_epoch.saturating_sub(1);
    let mut checkpoint_head_node = None;
    let mut saw_compaction = false;
    while anchor_cursor < decoded.through_seq {
        let page = match store
            .read_for(
                haider_platform::phase_trace::StoreReadCaller::PromptHistory,
                session_id,
                anchor_cursor,
                crate::sealed_read_limit(anchor_cursor, decoded.through_seq, HISTORY_PAGE),
            )
            .await
        {
            Ok(page) => page,
            Err(error) => {
                tracing::debug!(
                    session_id = %session_id,
                    ?error,
                    "prompt checkpoint tree anchor could not be read; replaying journal"
                );
                return None;
            }
        };
        let before = anchor_cursor;
        for envelope in page {
            if envelope.seq > decoded.through_seq {
                break;
            }
            anchor_cursor = envelope.seq;
            if envelope.branch_id != decoded.branch_id || envelope.agent_id != decoded.agent_id {
                continue;
            }
            let Ok(EventPayload::NodeCommitted(node)) = envelope.payload.decode_event() else {
                continue;
            };
            if envelope.seq == decoded.compaction_epoch {
                if !matches!(node.kind, NodeKind::Compaction { .. }) {
                    return None;
                }
                saw_compaction = true;
            }
            checkpoint_head_node = Some(node.node);
        }
        if anchor_cursor == before {
            return None;
        }
    }
    if !saw_compaction {
        return None;
    }
    let checkpoint_head_node = checkpoint_head_node?;
    let mut prefix_node_ids = std::mem::take(&mut decoded.prefix_node_ids);
    prefix_node_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    if prefix_node_ids.windows(2).any(|pair| pair[0] == pair[1])
        || prefix_node_ids
            .binary_search_by(|candidate| candidate.as_str().cmp(checkpoint_head_node.as_str()))
            .is_err()
    {
        // Older checkpoints did not persist the membership proof required to
        // distinguish a suffix node from a duplicate of compacted ancestry.
        return None;
    }
    let mut prefix_run_ids = std::mem::take(&mut decoded.prefix_run_ids);
    prefix_run_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    if prefix_run_ids.windows(2).any(|pair| pair[0] == pair[1])
        || prefix_run_ids
            .binary_search_by(|candidate| candidate.as_str().cmp(decoded.boundary_run_id.as_str()))
            .is_err()
        || prefix_run_ids
            .binary_search_by(|candidate| candidate.as_str().cmp(current_run.as_str()))
            .is_ok()
    {
        return None;
    }
    let messages = match decoded
        .messages
        .into_iter()
        .map(serde_json::from_value::<Message>)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                ?error,
                "prompt projection checkpoint messages are corrupt; replaying journal"
            );
            return None;
        }
    };
    Some(LoadedPromptCheckpoint {
        compaction_epoch: decoded.compaction_epoch,
        boundary_event_id: decoded.boundary_event_id,
        prefix_node_ids,
        prefix_run_ids,
        prefix: CachedCompiledPrefix {
            head_seq: decoded.through_seq,
            current_run: decoded.boundary_run_id,
            current_run_terminal: true,
            body_bytes: serialized_body_bytes(&messages),
            projection: Some(Arc::new(CompiledPromptProjection {
                messages,
                stable_history_end: decoded.stable_history_end,
                current_user_start: decoded.current_user_start,
                latest_compaction_summary_end: decoded.latest_compaction_summary_end,
            })),
            cursor: PromptProjectionCursor::Tree {
                head_node: checkpoint_head_node,
            },
        },
    })
}

async fn build_prompt_checkpoint(
    store: &dyn StoreHandle,
    artifacts: &dyn ArtifactReader,
    session_id: &SessionId,
    timeline: &PromptTimelineKey,
    boundary: &PromptBoundary,
    envelopes: &[RawEnvelope],
) -> Result<SessionProjectionCheckpoint, HaiderError> {
    let prefix = envelopes
        .iter()
        .take_while(|envelope| envelope.seq <= boundary.through_seq)
        .cloned()
        .collect::<Vec<_>>();
    let boundary_envelope = prefix
        .last()
        .ok_or_else(|| corrupt("prompt checkpoint boundary is absent from the replayed prefix"))?;
    if boundary_envelope.seq != boundary.through_seq
        || boundary_envelope.event_id != boundary.event_id
        || boundary_envelope.run_id.as_ref() != Some(&boundary.run_id)
        || boundary_envelope.branch_id != timeline.branch_id
        || boundary_envelope.agent_id != timeline.agent_id
    {
        return Err(corrupt(
            "prompt checkpoint boundary identity disagrees with the journal",
        ));
    }
    let EventPayload::RunState(boundary_state) = boundary_envelope
        .payload
        .decode_event()
        .map_err(|error| corrupt(format!("prompt checkpoint boundary is malformed: {error}")))?
    else {
        return Err(corrupt(
            "prompt checkpoint boundary is not a run-state event",
        ));
    };
    if !boundary_state.is_terminal() {
        return Err(corrupt(
            "prompt checkpoint boundary run-state is not terminal",
        ));
    }
    let compaction_epoch = prefix
        .iter()
        .filter(|envelope| {
            envelope.branch_id == timeline.branch_id && envelope.agent_id == timeline.agent_id
        })
        .filter_map(|envelope| {
            envelope
                .payload
                .decode_event()
                .is_ok_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::NodeCommitted(TreeNode {
                            kind: NodeKind::Compaction { .. },
                            ..
                        })
                    )
                })
                .then_some(envelope.seq)
        })
        .max()
        .ok_or_else(|| corrupt("compaction boundary has no preceding compaction node"))?;
    let lineage = ResolvedLineage::load(store, session_id, timeline.branch_id.as_ref()).await?;
    let mut seen_node_ids = HashSet::new();
    let mut prefix_node_ids = Vec::new();
    let mut seen_run_ids = HashSet::new();
    let mut prefix_run_ids = Vec::new();
    for envelope in &prefix {
        if envelope.agent_id != timeline.agent_id
            || !lineage.admits(envelope.branch_id.as_ref(), envelope.seq)
        {
            continue;
        }
        if let Some(run_id) = &envelope.run_id
            && seen_run_ids.insert(run_id.clone())
        {
            prefix_run_ids.push(run_id.clone());
        }
        let Ok(EventPayload::NodeCommitted(node)) = envelope.payload.decode_event() else {
            continue;
        };
        if !seen_node_ids.insert(node.node.clone()) {
            return Err(corrupt(format!(
                "history tree contains duplicate node {}",
                node.node
            )));
        }
        prefix_node_ids.push(node.node);
    }
    let projection = compile_idle_projection_at_prefix(
        store,
        artifacts,
        session_id,
        timeline.branch_id.as_ref(),
        timeline.agent_id.as_ref(),
        &prefix,
    )
    .await?;
    if projection.latest_compaction_summary_end.is_none() {
        return Err(corrupt(
            "compaction boundary produced no active summary in the prompt projection",
        ));
    }
    let messages = projection
        .messages
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| corrupt(format!("prompt checkpoint message encode failed: {error}")))?;
    let payload = serde_json::to_vec(&DurablePromptCheckpoint {
        shape_version: PROMPT_CHECKPOINT_SHAPE_VERSION,
        reducer_version: prompt_checkpoint_reducer_version(),
        through_seq: boundary.through_seq,
        boundary_event_id: boundary.event_id.clone(),
        boundary_run_id: boundary.run_id.clone(),
        branch_id: timeline.branch_id.clone(),
        agent_id: timeline.agent_id.clone(),
        compaction_epoch,
        prefix_node_ids,
        prefix_run_ids,
        messages,
        stable_history_end: projection.stable_history_end,
        current_user_start: projection.current_user_start,
        latest_compaction_summary_end: projection.latest_compaction_summary_end,
    })
    .map_err(|error| corrupt(format!("prompt checkpoint encode failed: {error}")))?;
    Ok(SessionProjectionCheckpoint {
        session_id: session_id.clone(),
        projection: PROMPT_CHECKPOINT_PROJECTION.to_owned(),
        timeline_key: prompt_timeline_key(timeline),
        through_seq: boundary.through_seq,
        boundary_event_id: boundary.event_id.clone(),
        payload,
    })
}

/// Extends a completed request projection along the selected journal or tree
/// path. The old request (including its user message) is now immutable history;
/// rendering the extension produces the preceding assistant/tool results
/// followed by the new current user. A compaction epoch change never reaches
/// this function and recompiles through the full oracle instead.
fn extend_compiled_projection(
    prefix: &CachedCompiledPrefix,
    cached: &CachedPromptSession,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
) -> Result<Option<(CompiledPromptProjection, PromptProjectionCursor)>, HaiderError> {
    let Some(prefix_projection) = prefix.projection.as_ref() else {
        return Ok(None);
    };
    let suffix_start = cached
        .envelopes
        .partition_point(|envelope| envelope.seq <= prefix.head_seq);
    let suffix = &cached.envelopes[suffix_start..];
    let (rendered, cursor) = match &prefix.cursor {
        PromptProjectionCursor::Journal => {
            // Surface the same scoped prepass corruption as a full render
            // even when the suffix has no newly visible messages.
            let _ = cached.render_facts.facts(branch_id, agent_id)?;
            if suffix_revises_prior_facts(
                &cached.envelopes[..suffix_start],
                suffix,
                branch_id,
                agent_id,
                &prefix.current_run,
                cached
                    .checkpoint_base
                    .as_ref()
                    .map(|base| base.prefix_run_ids.as_slice()),
                true,
                prefix.current_run_terminal,
            )? {
                return Ok(None);
            }
            let timeline = PromptTimelineKey {
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
            };
            if cached.tree_index.has_timeline(&timeline) {
                return Ok(None);
            }
            let rendered = render_journal_with_indexed_facts(
                suffix,
                &cached.render_facts,
                branch_id,
                agent_id,
                Some(current_run),
                true,
            )?;
            (rendered, PromptProjectionCursor::Journal)
        }
        PromptProjectionCursor::Tree { head_node } => {
            let branch_key = branch_id.cloned();
            let Some(index) = cached.lineage_scopes.get(&branch_key).cloned() else {
                return Ok(None);
            };
            if lineage_suffix_revises_prior_facts(
                cached,
                &index,
                &cached.envelopes[..suffix_start],
                suffix,
                agent_id,
                &prefix.current_run,
                true,
                prefix.current_run_terminal,
            )? {
                return Ok(None);
            }
            let lineage = ResolvedLineage { index, head: None };
            let Some(extension) =
                cached.indexed_extension_for_run(&lineage, agent_id, current_run, head_node)?
            else {
                return Ok(None);
            };
            if extension
                .iter()
                .any(|entry| matches!(entry.node.kind, NodeKind::Compaction { .. }))
            {
                return Ok(None);
            }
            let rendered = render_tree_extension(
                &extension,
                &cached.envelopes,
                &cached.render_facts,
                agent_id,
                current_run,
            )?;
            let head_node = extension
                .last()
                .map(|entry| entry.node.node.clone())
                .unwrap_or_else(|| head_node.clone());
            (rendered, PromptProjectionCursor::Tree { head_node })
        }
    };
    let mut messages = prefix_projection.messages.clone();
    let offset = messages.len();
    let current_user_start = rendered
        .current_user_start
        .map(|index| offset.saturating_add(index))
        .ok_or_else(|| {
            corrupt(format!(
                "accepted run {current_run} has no append-only committed user message"
            ))
        })?;
    messages.extend(rendered.messages);
    Ok(Some((
        CompiledPromptProjection {
            stable_history_end: current_user_start,
            current_user_start,
            latest_compaction_summary_end: prefix_projection.latest_compaction_summary_end,
            messages,
        },
        cursor,
    )))
}

fn extend_exact_projection(
    prefix_head_seq: u64,
    prefix: &CachedExactProjection,
    cached: &CachedPromptSession,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
) -> Result<Option<(CompiledPromptProjection, PromptProjectionCursor)>, HaiderError> {
    let Some(prefix_projection) = prefix.projection.as_ref() else {
        return Ok(None);
    };
    let suffix_start = cached
        .envelopes
        .partition_point(|envelope| envelope.seq <= prefix_head_seq);
    let suffix = &cached.envelopes[suffix_start..];
    match &prefix.cursor {
        PromptProjectionCursor::Journal => {
            // Surface the same scoped prepass corruption as a full render
            // even when the appended suffix has no visible messages.
            let _ = cached.render_facts.facts(branch_id, agent_id)?;
            if suffix_revises_prior_facts(
                &cached.envelopes[..suffix_start],
                suffix,
                branch_id,
                agent_id,
                current_run,
                cached
                    .checkpoint_base
                    .as_ref()
                    .map(|base| base.prefix_run_ids.as_slice()),
                false,
                false,
            )? {
                return Ok(None);
            }
            let timeline = PromptTimelineKey {
                branch_id: branch_id.cloned(),
                agent_id: agent_id.cloned(),
            };
            if cached.tree_index.has_timeline(&timeline) {
                return Ok(None);
            }
            let rendered = render_journal_with_indexed_facts(
                suffix,
                &cached.render_facts,
                branch_id,
                agent_id,
                Some(current_run),
                false,
            )?;
            let mut messages = prefix_projection.messages.clone();
            messages.extend(rendered.messages);
            Ok(Some((
                CompiledPromptProjection {
                    messages,
                    stable_history_end: prefix_projection.stable_history_end,
                    current_user_start: prefix_projection.current_user_start,
                    latest_compaction_summary_end: prefix_projection.latest_compaction_summary_end,
                },
                PromptProjectionCursor::Journal,
            )))
        }
        PromptProjectionCursor::Tree { head_node } => {
            let branch_key = branch_id.cloned();
            let Some(index) = cached.lineage_scopes.get(&branch_key).cloned() else {
                return Ok(None);
            };
            if lineage_suffix_revises_prior_facts(
                cached,
                &index,
                &cached.envelopes[..suffix_start],
                suffix,
                agent_id,
                current_run,
                false,
                false,
            )? {
                return Ok(None);
            }
            let lineage = ResolvedLineage { index, head: None };
            let Some(extension) =
                cached.indexed_extension_for_run(&lineage, agent_id, current_run, head_node)?
            else {
                return Ok(None);
            };
            if extension
                .iter()
                .any(|entry| matches!(entry.node.kind, NodeKind::Compaction { .. }))
            {
                return Ok(None);
            }
            let projection = extend_tree_projection(
                prefix_projection,
                &extension,
                &cached.envelopes,
                &cached.render_facts,
                agent_id,
                current_run,
            )?;
            let head_node = extension
                .last()
                .map(|entry| entry.node.node.clone())
                .unwrap_or_else(|| head_node.clone());
            Ok(Some((
                projection,
                PromptProjectionCursor::Tree { head_node },
            )))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lineage_suffix_revises_prior_facts(
    cached: &CachedPromptSession,
    lineage: &LineageIndex,
    prior: &[RawEnvelope],
    suffix: &[RawEnvelope],
    agent_id: Option<&AgentId>,
    prefix_run: &RunId,
    prefix_becomes_prior: bool,
    prefix_was_terminal: bool,
) -> Result<bool, HaiderError> {
    let checkpoint_prefix_runs = cached
        .checkpoint_base
        .as_ref()
        .map(|base| base.prefix_run_ids.as_slice());
    let checkpoint_owns_prefix_run = checkpoint_prefix_runs.is_some_and(|runs| {
        runs.binary_search_by(|candidate| candidate.as_str().cmp(prefix_run.as_str()))
            .is_ok()
    });
    let mut prefix_owner_scopes = HashSet::<Option<BranchId>>::new();
    if prefix_becomes_prior {
        if let Some(indices) = cached
            .tree_index
            .by_run
            .get(&(agent_id.cloned(), prefix_run.clone()))
        {
            for index in indices {
                let Some(indexed) = cached.tree_index.ordered.get(*index) else {
                    return Err(corrupt("prompt tree run index is out of bounds"));
                };
                let Some(envelope) = cached.envelopes.get(indexed.envelope_index) else {
                    return Err(corrupt("prompt tree envelope index is out of bounds"));
                };
                // After terminal-idle compaction, the prefix run's user node
                // is represented by `prefix_projection` while its assistant
                // node and terminal fact deliberately remain in `suffix`.
                // Either side can prove the immutable owner scope; the
                // terminal check below still rejects an incomplete prefix.
                if lineage.admits(envelope.branch_id.as_ref(), envelope.seq) {
                    prefix_owner_scopes.insert(envelope.branch_id.clone());
                }
            }
        }
        if checkpoint_owns_prefix_run && let Some(base) = &cached.checkpoint_base {
            prefix_owner_scopes.insert(base.timeline.branch_id.clone());
        }
        if prefix_owner_scopes.is_empty() {
            // A tree prefix should identify its run-owning node. If truncated
            // state cannot prove that owner, let the complete fold decide.
            return Ok(true);
        }
    }
    let mut affected_scopes = suffix
        .iter()
        .filter(|envelope| {
            envelope.agent_id.as_ref() == agent_id
                && envelope
                    .branch_id
                    .as_ref()
                    .is_none_or(|branch| lineage.branches.contains_key(branch))
        })
        .map(|envelope| envelope.branch_id.clone())
        .collect::<HashSet<_>>();
    affected_scopes.extend(prefix_owner_scopes.iter().cloned());
    let check_scope = |branch_id: Option<&BranchId>| -> Result<bool, HaiderError> {
        // Only suffix owners and the prior run's indexed node owners can
        // change an already-compiled projection. This keeps same-run warm
        // steers proportional to the appended suffix instead of rescanning
        // every branch and the complete journal.
        let check = || -> Result<bool, HaiderError> {
            let facts = cached.render_facts.facts(branch_id, agent_id)?;
            let owns_prefix_run = prefix_owner_scopes.contains(&branch_id.cloned());
            let prefix_scope_was_terminal = facts
                .and_then(|facts| facts.terminal.get(prefix_run))
                .is_some_and(RunState::is_terminal)
                || (owns_prefix_run && checkpoint_owns_prefix_run && prefix_was_terminal);
            suffix_revises_prior_facts(
                prior,
                suffix,
                branch_id,
                agent_id,
                prefix_run,
                checkpoint_prefix_runs,
                prefix_becomes_prior && owns_prefix_run,
                prefix_scope_was_terminal,
            )
        };
        match check() {
            result @ Ok(_) => result,
            // This prepass includes scopes that selected ancestry may not
            // render (including an irrelevant requested leaf). Rebuild
            // through the oracle so it alone decides whether an error is live.
            Err(_) => Ok(true),
        }
    };
    let mut affected_scopes = affected_scopes.into_iter().collect::<Vec<_>>();
    affected_scopes.sort_by(|left, right| match (left, right) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(left), Some(right)) => left.as_str().cmp(right.as_str()),
    });
    for branch in &affected_scopes {
        if check_scope(branch.as_ref())? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn suffix_revises_prior_facts(
    prior: &[RawEnvelope],
    suffix: &[RawEnvelope],
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    prefix_run: &RunId,
    checkpoint_prefix_runs: Option<&[RunId]>,
    require_prefix_terminal: bool,
    prefix_was_terminal: bool,
) -> Result<bool, HaiderError> {
    // Durable checkpoints intentionally retain the compiled projection rather
    // than all pre-boundary render facts. Any later envelope for a run that is
    // represented by that projection can depend on those omitted facts (for
    // example, a completed assistant item after the run became terminal).
    // Let the complete fold adjudicate every such continuation.
    if checkpoint_prefix_runs.is_some_and(|runs| {
        suffix.iter().any(|envelope| {
            scoped(envelope, branch_id, agent_id)
                && envelope.run_id.as_ref().is_some_and(|run_id| {
                    runs.binary_search_by(|candidate| candidate.as_str().cmp(run_id.as_str()))
                        .is_ok()
                })
        })
    }) {
        return Ok(true);
    }
    let mut terminal_other_runs = HashSet::new();
    let mut prefix_final_state = None;
    let mut suffix_partial_menus = HashMap::<MenuId, ItemId>::new();
    let mut suffix_completed_items = HashSet::new();
    for envelope in suffix {
        if !scoped(envelope, branch_id, agent_id) {
            continue;
        }
        let Ok(payload) = envelope.payload.decode_event() else {
            continue;
        };
        match payload {
            EventPayload::RunState(state) => {
                if let Some(run_id) = &envelope.run_id {
                    if run_id == prefix_run {
                        prefix_final_state = Some(state);
                    } else {
                        terminal_other_runs.insert(run_id.clone());
                    }
                }
            }
            EventPayload::MenuOpened(menu) => {
                if let MenuKind::ErrorRecovery {
                    card: ErrorRecoveryCardKind::PartialStream,
                    source_item: Some(source_item),
                    ..
                } = menu.kind
                {
                    suffix_partial_menus.insert(menu.id, source_item);
                }
            }
            EventPayload::Item(ItemEvent::Completed { item_id, .. }) => {
                suffix_completed_items.insert(item_id);
            }
            _ => {}
        }
    }
    if require_prefix_terminal
        && prefix_final_state
            .as_ref()
            .map_or(!prefix_was_terminal, |state| !state.is_terminal())
    {
        return Ok(true);
    }
    // A non-current run whose complete history begins in the suffix is local
    // to that suffix (the normal checkpoint-resume case). If any of its facts
    // precede the seam, the terminal transition retroactively changes prefix
    // visibility and requires the indexed full fold.
    if !terminal_other_runs.is_empty()
        && (prior.iter().any(|envelope| {
            scoped(envelope, branch_id, agent_id)
                && envelope
                    .run_id
                    .as_ref()
                    .is_some_and(|run_id| terminal_other_runs.contains(run_id))
        }) || checkpoint_prefix_runs.is_some_and(|runs| {
            terminal_other_runs.iter().any(|run_id| {
                runs.binary_search_by(|candidate| candidate.as_str().cmp(run_id.as_str()))
                    .is_ok()
            })
        }))
    {
        return Ok(true);
    }
    for envelope in suffix {
        if !scoped(envelope, branch_id, agent_id) {
            continue;
        }
        let Ok(payload) = envelope.payload.decode_event() else {
            continue;
        };
        match payload {
            EventPayload::MenuAnswered(answer) => {
                let Some(source_item) = suffix_partial_menus.get(&answer.menu) else {
                    return Ok(true);
                };
                if checkpoint_prefix_runs.is_some()
                    || !suffix_completed_items.contains(source_item)
                    || contains_scoped_item(prior, branch_id, agent_id, source_item)
                {
                    return Ok(true);
                }
            }
            EventPayload::Item(ItemEvent::Completed { item, .. }) => {
                if matches!(&item, TurnItem::Extension { kind, .. } if kind == AUTOMATIC_CONTINUATION_KIND)
                {
                    return Ok(true);
                }
                if let Some(origin) =
                    UserCommandOriginV1::try_from_extension_item(&item).map_err(|error| {
                        corrupt(format!("malformed user-command origin marker: {error}"))
                    })?
                    && (checkpoint_prefix_runs.is_some()
                        || !suffix_completed_items.contains(&origin.command_item_id)
                        || contains_scoped_item(
                            prior,
                            branch_id,
                            agent_id,
                            &origin.command_item_id,
                        ))
                {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

fn contains_scoped_item(
    envelopes: &[RawEnvelope],
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    item_id: &ItemId,
) -> bool {
    envelopes.iter().any(|envelope| {
        if !scoped(envelope, branch_id, agent_id) {
            return false;
        }
        envelope.payload.decode_event().is_ok_and(|payload| {
            matches!(
                payload,
                EventPayload::Item(ItemEvent::Delta { item_id: candidate, .. })
                    | EventPayload::Item(ItemEvent::Completed { item_id: candidate, .. })
                    if &candidate == item_id
            )
        })
    })
}

fn extend_tree_projection(
    prefix: &CompiledPromptProjection,
    extension: &[TreeEntry],
    envelopes: &[RawEnvelope],
    indexed_facts: &JournalFactsIndex,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
) -> Result<CompiledPromptProjection, HaiderError> {
    let rendered =
        render_tree_extension(extension, envelopes, indexed_facts, agent_id, current_run)?;
    let mut messages = prefix.messages.clone();
    messages.extend(rendered.messages);
    Ok(CompiledPromptProjection {
        messages,
        stable_history_end: prefix.stable_history_end,
        current_user_start: prefix.current_user_start,
        latest_compaction_summary_end: prefix.latest_compaction_summary_end,
    })
}

fn render_tree_extension(
    extension: &[TreeEntry],
    envelopes: &[RawEnvelope],
    indexed_facts: &JournalFactsIndex,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
) -> Result<RenderedJournal, HaiderError> {
    let mut messages = Vec::new();
    let mut current_user_seen = false;
    let mut current_user_start = None;
    let mut verbatim = Vec::new();
    let mut owner = None::<Option<BranchId>>;
    for entry in extension {
        if owner.as_ref() != Some(&entry.owner_branch) {
            if let Some(previous_owner) = owner.take() {
                flush_verbatim(
                    &mut verbatim,
                    indexed_facts,
                    previous_owner.as_ref(),
                    agent_id,
                    Some(current_run),
                    &mut current_user_seen,
                    &mut current_user_start,
                    &mut messages,
                )?;
            }
            owner = Some(entry.owner_branch.clone());
        }
        let start = envelopes.partition_point(|envelope| envelope.seq <= entry.fragment_after);
        let end = envelopes.partition_point(|envelope| envelope.seq <= entry.seq);
        verbatim.extend(
            envelopes[start..end]
                .iter()
                .filter(|envelope| {
                    envelope.branch_id.as_ref() == entry.owner_branch.as_ref()
                        && envelope.agent_id.as_ref() == agent_id
                })
                .cloned(),
        );
    }
    if let Some(owner) = owner {
        flush_verbatim(
            &mut verbatim,
            indexed_facts,
            owner.as_ref(),
            agent_id,
            Some(current_run),
            &mut current_user_seen,
            &mut current_user_start,
            &mut messages,
        )?;
    }
    Ok(RenderedJournal {
        messages,
        current_user_seen,
        current_user_start,
    })
}

async fn compile_idle_projection_at_prefix(
    store: &dyn StoreHandle,
    artifacts: &dyn ArtifactReader,
    session_id: &SessionId,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    envelopes: &[RawEnvelope],
) -> Result<CompiledPromptProjection, HaiderError> {
    let mut lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
    if branch_id.is_some() {
        lineage.head = envelopes.iter().rev().find_map(|envelope| {
            if envelope.branch_id.as_ref() != branch_id || envelope.agent_id.as_ref() != agent_id {
                return None;
            }
            let EventPayload::NodeCommitted(node) = envelope.payload.decode_event().ok()? else {
                return None;
            };
            Some((node.node, envelope.seq))
        });
    }
    let tree = TreeProjection::build(envelopes);
    let ancestry = tree
        .latest_ancestry(envelopes, &lineage, agent_id, lineage.head.as_ref())?
        .ok_or_else(|| corrupt("compaction boundary has no durable history ancestry"))?;
    let tree_head_seq = ancestry.last().map_or(0, |entry| entry.seq);
    let mut projection =
        compile_ancestry(envelopes, &ancestry, None, Some(artifacts), agent_id, None).await?;
    let tail = envelopes
        .iter()
        .filter(|envelope| envelope.seq > tree_head_seq && scoped(envelope, branch_id, agent_id))
        .cloned()
        .collect::<Vec<_>>();
    let rendered = render_journal(&tail, envelopes, branch_id, agent_id, None, false)?;
    projection.messages.extend(rendered.messages);
    projection.stable_history_end = projection.messages.len();
    projection.current_user_start = projection.messages.len();
    Ok(projection)
}

async fn compile_projection_from_envelopes(
    store: &dyn StoreHandle,
    artifacts: Option<&dyn ArtifactReader>,
    session_id: &SessionId,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
    envelopes: &[RawEnvelope],
) -> Result<CompiledPromptProjection, HaiderError> {
    if legacy_journal_only(envelopes, branch_id, agent_id) {
        return render_journal(
            envelopes,
            envelopes,
            branch_id,
            agent_id,
            Some(current_run),
            true,
        )
        .map(CompiledPromptProjection::from_rendered);
    }
    let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
    let tree = TreeProjection::build(envelopes);
    let Some(ancestry) = tree.ancestry_for_run(envelopes, &lineage, agent_id, current_run)? else {
        return render_journal(
            envelopes,
            envelopes,
            branch_id,
            agent_id,
            Some(current_run),
            true,
        )
        .map(CompiledPromptProjection::from_rendered);
    };
    compile_ancestry(
        envelopes,
        &ancestry,
        None,
        artifacts,
        agent_id,
        Some(current_run),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn compile_projection_from_cache(
    cached: &mut CachedPromptSession,
    store: &dyn StoreHandle,
    artifacts: Option<&dyn ArtifactReader>,
    session_id: &SessionId,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: &RunId,
) -> Result<(CompiledPromptProjection, PromptProjectionCursor), HaiderError> {
    if legacy_journal_only(&cached.envelopes, branch_id, agent_id) {
        let projection = render_journal_with_indexed_facts(
            &cached.envelopes,
            &cached.render_facts,
            branch_id,
            agent_id,
            Some(current_run),
            true,
        )
        .map(CompiledPromptProjection::from_rendered)?;
        return Ok((projection, PromptProjectionCursor::Journal));
    }
    let lineage = ResolvedLineage::load(store, session_id, branch_id).await?;
    cached
        .lineage_scopes
        .insert(branch_id.cloned(), lineage.index.clone());
    let Some(ancestry) = cached.indexed_ancestry_for_run(&lineage, agent_id, current_run)? else {
        let projection = render_journal_with_indexed_facts(
            &cached.envelopes,
            &cached.render_facts,
            branch_id,
            agent_id,
            Some(current_run),
            true,
        )
        .map(CompiledPromptProjection::from_rendered)?;
        return Ok((projection, PromptProjectionCursor::Journal));
    };
    let head_node = ancestry
        .last()
        .map(|entry| entry.node.node.clone())
        .ok_or_else(|| corrupt("indexed prompt ancestry is unexpectedly empty"))?;
    let projection = compile_ancestry(
        &cached.envelopes,
        &ancestry,
        Some(&cached.render_facts),
        artifacts,
        agent_id,
        Some(current_run),
    )
    .await?;
    Ok((projection, PromptProjectionCursor::Tree { head_node }))
}

#[derive(Clone)]
struct LineageIndex {
    main_through_seq: u64,
    branches: HashMap<BranchId, u64>,
}

struct ResolvedLineage {
    index: LineageIndex,
    head: Option<(NodeId, u64)>,
}

impl LineageIndex {
    fn admits(&self, branch_id: Option<&BranchId>, seq: u64) -> bool {
        branch_id.map_or(seq <= self.main_through_seq, |branch| {
            self.branches
                .get(branch)
                .is_some_and(|through_seq| seq <= *through_seq)
        })
    }
}

impl ResolvedLineage {
    async fn load(
        store: &dyn StoreHandle,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
    ) -> Result<Self, HaiderError> {
        let descriptors = store.branch_lineage(session_id, branch_id).await?;
        let Some(requested) = branch_id else {
            if !descriptors.is_empty() {
                return Err(corrupt(
                    "implicit main branch returned concrete lineage rows",
                ));
            }
            return Ok(Self {
                index: LineageIndex {
                    main_through_seq: u64::MAX,
                    branches: HashMap::new(),
                },
                head: None,
            });
        };
        let leaf = descriptors.last().ok_or_else(|| {
            HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("branch {requested} does not exist"),
                false,
            )
        })?;
        if leaf.branch_id != *requested {
            return Err(corrupt(format!(
                "branch lineage leaf {} does not match requested {requested}",
                leaf.branch_id
            )));
        }
        validate_descriptor_chain(&descriptors)?;
        let mut branches = HashMap::with_capacity(descriptors.len());
        let mut ceiling = u64::MAX;
        for descriptor in descriptors.iter().rev() {
            branches.insert(descriptor.branch_id.clone(), ceiling);
            ceiling = ceiling.min(descriptor.fork_seq);
        }
        Ok(Self {
            index: LineageIndex {
                main_through_seq: ceiling,
                branches,
            },
            head: Some((leaf.head_node_id.clone(), leaf.head_seq)),
        })
    }

    fn admits(&self, branch_id: Option<&BranchId>, seq: u64) -> bool {
        self.index.admits(branch_id, seq)
    }
}

fn validate_descriptor_chain(descriptors: &[BranchDescriptor]) -> Result<(), HaiderError> {
    let mut expected_source: Option<&BranchId> = None;
    let mut seen = HashSet::new();
    for descriptor in descriptors {
        if descriptor.source_branch_id.as_ref() != expected_source
            || descriptor.fork_seq == 0
            || descriptor.created_seq == 0
            || descriptor.head_seq == 0
            || descriptor.fork_node_id.as_str().is_empty()
            || descriptor.head_node_id.as_str().is_empty()
            || !seen.insert(descriptor.branch_id.clone())
        {
            return Err(corrupt("branch registry contains an invalid lineage chain"));
        }
        expected_source = Some(&descriptor.branch_id);
    }
    Ok(())
}

#[derive(Clone)]
struct TreeEntry {
    node: TreeNode,
    seq: u64,
    fragment_after: u64,
    run_id: Option<RunId>,
    owner_branch: Option<BranchId>,
}

#[derive(Default)]
struct TreeProjection {
    // One session-wide node index. Lineage and agent scope are applied while
    // resolving candidates, so touched branches never duplicate their common
    // ancestry and each appended node is indexed exactly once.
    ordered: Vec<IndexedTreeEntry>,
    by_id: HashMap<(Option<AgentId>, NodeId), NodeIndices>,
    by_run: HashMap<(Option<AgentId>, RunId), Vec<usize>>,
    duplicate_ids: HashSet<(Option<AgentId>, NodeId)>,
    latest_by_timeline: HashMap<PromptTimelineKey, usize>,
    previous_node_seq: HashMap<PromptTimelineKey, u64>,
}

struct IndexedTreeEntry {
    envelope_index: usize,
    parent: Option<NodeId>,
    fragment_after: u64,
}

enum NodeIndices {
    One(usize),
    Many(Vec<usize>),
}

impl NodeIndices {
    fn push(&mut self, index: usize) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, index]),
            Self::Many(indices) => indices.push(index),
        }
    }

    fn find(&self, mut predicate: impl FnMut(usize) -> bool) -> Option<usize> {
        match self {
            Self::One(index) => predicate(*index).then_some(*index),
            Self::Many(indices) => indices.iter().copied().find(|index| predicate(*index)),
        }
    }

    fn matching_count(&self, mut predicate: impl FnMut(usize) -> bool) -> usize {
        match self {
            Self::One(index) => {
                if predicate(*index) {
                    1
                } else {
                    0
                }
            }
            Self::Many(indices) => indices
                .iter()
                .copied()
                .filter(|index| predicate(*index))
                .take(2)
                .count(),
        }
    }
}

impl TreeProjection {
    fn build(envelopes: &[RawEnvelope]) -> Self {
        let mut tree = Self::default();
        for (envelope_index, envelope) in envelopes.iter().enumerate() {
            let payload = envelope.payload.decode_event().ok();
            tree.push(envelope_index, envelope, payload.as_ref());
        }
        tree
    }

    fn push(
        &mut self,
        envelope_index: usize,
        envelope: &RawEnvelope,
        payload: Option<&EventPayload>,
    ) {
        let Some(EventPayload::NodeCommitted(node)) = payload else {
            return;
        };
        let index = self.ordered.len();
        let timeline = PromptTimelineKey {
            branch_id: envelope.branch_id.clone(),
            agent_id: envelope.agent_id.clone(),
        };
        let fragment_after = self.previous_node_seq.get(&timeline).copied().unwrap_or(0);
        self.ordered.push(IndexedTreeEntry {
            envelope_index,
            parent: node.parent.clone(),
            fragment_after,
        });
        let node_key = (envelope.agent_id.clone(), node.node.clone());
        if let Some(candidates) = self.by_id.get_mut(&node_key) {
            candidates.push(index);
            self.duplicate_ids.insert(node_key);
        } else {
            self.by_id.insert(node_key, NodeIndices::One(index));
        }
        if let Some(run_id) = &envelope.run_id {
            self.by_run
                .entry((envelope.agent_id.clone(), run_id.clone()))
                .or_default()
                .push(index);
        }
        self.latest_by_timeline.insert(timeline.clone(), index);
        self.previous_node_seq.insert(timeline, envelope.seq);
    }

    fn has_timeline(&self, timeline: &PromptTimelineKey) -> bool {
        self.latest_by_timeline.contains_key(timeline)
    }

    fn ancestry_for_run(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        run_id: &RunId,
    ) -> Result<Option<Vec<TreeEntry>>, HaiderError> {
        self.validate_duplicates(envelopes, lineage, agent_id)?;
        let key = (agent_id.cloned(), run_id.clone());
        let Some(index) = self.by_run.get(&key).and_then(|candidates| {
            candidates
                .iter()
                .rev()
                .copied()
                .find(|index| self.admitted(envelopes, *index, lineage, agent_id))
        }) else {
            return Ok(None);
        };
        self.ancestry_from(envelopes, lineage, agent_id, index)
            .map(Some)
    }

    /// Resolves only the selected descendants after `stop_node`. Unlike a cold
    /// ancestry compile, warm extension cost is proportional to the appended
    /// path and a checkpoint anchor need not remain resident in the journal.
    fn descendant_extension_for_run(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        run_id: &RunId,
        stop_node: &NodeId,
    ) -> Result<Option<Vec<TreeEntry>>, HaiderError> {
        self.validate_duplicates(envelopes, lineage, agent_id)?;
        let key = (agent_id.cloned(), run_id.clone());
        let Some(mut index) = self.by_run.get(&key).and_then(|candidates| {
            candidates
                .iter()
                .rev()
                .copied()
                .find(|index| self.admitted(envelopes, *index, lineage, agent_id))
        }) else {
            return Ok(None);
        };
        let mut reverse = Vec::new();
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(index) {
                let envelope = self.envelope(envelopes, index)?;
                return Err(corrupt(format!(
                    "history tree contains a cycle at node {}",
                    decode_tree_node(envelope)?.node
                )));
            }
            let indexed = &self.ordered[index];
            let envelope = self.envelope(envelopes, index)?;
            let node = decode_tree_node(envelope)?;
            if node.node == *stop_node {
                reverse.reverse();
                return Ok(Some(reverse));
            }
            let parent = indexed.parent.clone();
            reverse.push(TreeEntry {
                node,
                seq: envelope.seq,
                fragment_after: indexed.fragment_after,
                run_id: envelope.run_id.clone(),
                owner_branch: envelope.branch_id.clone(),
            });
            let Some(parent) = parent else {
                return Ok(None);
            };
            if parent == *stop_node {
                reverse.reverse();
                return Ok(Some(reverse));
            }
            let Some(parent_index) = self.find_node(envelopes, lineage, agent_id, &parent) else {
                // A checkpoint deliberately omits pre-boundary nodes, so a
                // selected rewind can leave the resident index without being
                // corrupt. The caller's full/replay fallback adjudicates the
                // complete tree and still surfaces a genuinely absent parent.
                return Ok(None);
            };
            index = parent_index;
        }
    }

    fn latest_ancestry(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        head: Option<&(NodeId, u64)>,
    ) -> Result<Option<Vec<TreeEntry>>, HaiderError> {
        self.validate_duplicates(envelopes, lineage, agent_id)?;
        let index = if let Some((head_node, head_seq)) = head {
            let index = self
                .find_node(envelopes, lineage, agent_id, head_node)
                .ok_or_else(|| {
                    corrupt(format!("branch head references missing node {head_node}"))
                })?;
            let envelope = self.envelope(envelopes, index)?;
            if envelope.seq != *head_seq {
                return Err(corrupt(format!(
                    "branch head node {head_node} disagrees with sequence {head_seq}"
                )));
            }
            index
        } else {
            let timeline = PromptTimelineKey {
                branch_id: None,
                agent_id: agent_id.cloned(),
            };
            let Some(index) = self.latest_by_timeline.get(&timeline).copied() else {
                return Ok(None);
            };
            index
        };
        self.ancestry_from(envelopes, lineage, agent_id, index)
            .map(Some)
    }

    fn ancestry_from(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        mut index: usize,
    ) -> Result<Vec<TreeEntry>, HaiderError> {
        let mut reverse = Vec::new();
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(index) {
                let envelope = self.envelope(envelopes, index)?;
                return Err(corrupt(format!(
                    "history tree contains a cycle at node {}",
                    decode_tree_node(envelope)?.node
                )));
            }
            let indexed = &self.ordered[index];
            let envelope = self.envelope(envelopes, index)?;
            let node = decode_tree_node(envelope)?;
            reverse.push(TreeEntry {
                node,
                seq: envelope.seq,
                fragment_after: indexed.fragment_after,
                run_id: envelope.run_id.clone(),
                owner_branch: envelope.branch_id.clone(),
            });
            let Some(parent) = &indexed.parent else {
                break;
            };
            index = self
                .find_node(envelopes, lineage, agent_id, parent)
                .ok_or_else(|| {
                    corrupt(format!("history tree references missing parent {parent}"))
                })?;
        }
        reverse.reverse();
        Ok(reverse)
    }

    fn validate_duplicates(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
    ) -> Result<(), HaiderError> {
        for (candidate_agent, node_id) in &self.duplicate_ids {
            if candidate_agent.as_ref() != agent_id {
                continue;
            }
            let admitted = self
                .by_id
                .get(&(candidate_agent.clone(), node_id.clone()))
                .map_or(0, |indices| {
                    indices
                        .matching_count(|index| self.admitted(envelopes, index, lineage, agent_id))
                });
            if admitted > 1 {
                return Err(corrupt(format!(
                    "history tree contains duplicate node {node_id}"
                )));
            }
        }
        Ok(())
    }

    fn find_node(
        &self,
        envelopes: &[RawEnvelope],
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
        node_id: &NodeId,
    ) -> Option<usize> {
        self.by_id
            .get(&(agent_id.cloned(), node_id.clone()))
            .and_then(|indices| {
                indices.find(|index| self.admitted(envelopes, index, lineage, agent_id))
            })
    }

    fn admitted(
        &self,
        envelopes: &[RawEnvelope],
        index: usize,
        lineage: &ResolvedLineage,
        agent_id: Option<&AgentId>,
    ) -> bool {
        self.envelope(envelopes, index).is_ok_and(|envelope| {
            envelope.agent_id.as_ref() == agent_id
                && lineage.admits(envelope.branch_id.as_ref(), envelope.seq)
        })
    }

    fn envelope<'a>(
        &self,
        envelopes: &'a [RawEnvelope],
        index: usize,
    ) -> Result<&'a RawEnvelope, HaiderError> {
        envelopes
            .get(self.ordered[index].envelope_index)
            .ok_or_else(|| corrupt("history tree index points outside the journal"))
    }
}

fn decode_tree_node(envelope: &RawEnvelope) -> Result<TreeNode, HaiderError> {
    let EventPayload::NodeCommitted(node) = envelope
        .payload
        .decode_event()
        .map_err(|error| corrupt(format!("indexed history node is malformed: {error}")))?
    else {
        return Err(corrupt("history tree index points to a non-node event"));
    };
    Ok(node)
}

struct SummaryInsertion {
    node: NodeId,
    summary_artifact: ArtifactRef,
}

struct ProjectionPlan {
    covered: HashSet<usize>,
    summary_at: HashMap<usize, SummaryInsertion>,
}

impl ProjectionPlan {
    fn build(ancestry: &[TreeEntry]) -> Result<Self, HaiderError> {
        let positions = ancestry
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.node.node.clone(), index))
            .collect::<HashMap<_, _>>();
        let mut ranges = Vec::<(usize, usize, usize, SummaryInsertion)>::new();
        for (compaction_index, entry) in ancestry.iter().enumerate() {
            let NodeKind::Compaction {
                covers_from,
                covers_to,
                summary_artifact,
                ..
            } = &entry.node.kind
            else {
                continue;
            };
            let from = *positions.get(covers_from).ok_or_else(|| {
                corrupt(format!(
                    "compaction node {} covers missing node {covers_from}",
                    entry.node.node
                ))
            })?;
            let to = *positions.get(covers_to).ok_or_else(|| {
                corrupt(format!(
                    "compaction node {} covers missing node {covers_to}",
                    entry.node.node
                ))
            })?;
            if from > to || to >= compaction_index {
                return Err(corrupt(format!(
                    "compaction node {} has an invalid inclusive coverage range",
                    entry.node.node
                )));
            }
            ranges.push((
                from,
                to,
                compaction_index,
                SummaryInsertion {
                    node: entry.node.node.clone(),
                    summary_artifact: summary_artifact.clone(),
                },
            ));
        }

        for left in 0..ranges.len() {
            for right in (left + 1)..ranges.len() {
                let (a_from, a_to, _, _) = &ranges[left];
                let (b_from, b_to, _, _) = &ranges[right];
                let overlaps = a_from <= b_to && b_from <= a_to;
                let nested =
                    (a_from <= b_from && b_to <= a_to) || (b_from <= a_from && a_to <= b_to);
                if overlaps && !nested {
                    return Err(corrupt("history tree contains crossing compaction ranges"));
                }
            }
        }

        let active = ranges
            .iter()
            .enumerate()
            .filter_map(|(candidate, range)| {
                let covered_by_later = ranges.iter().enumerate().any(|(other, later)| {
                    other != candidate
                        && later.2 > range.2
                        && later.0 <= range.2
                        && range.2 <= later.1
                });
                (!covered_by_later).then_some(range)
            })
            .collect::<Vec<_>>();
        let mut covered = HashSet::new();
        let mut summary_at = HashMap::new();
        for (from, to, _, insertion) in active {
            covered.extend(*from..=*to);
            if summary_at
                .insert(
                    *from,
                    SummaryInsertion {
                        node: insertion.node.clone(),
                        summary_artifact: insertion.summary_artifact.clone(),
                    },
                )
                .is_some()
            {
                return Err(corrupt(
                    "history tree contains ambiguous compaction insertions",
                ));
            }
        }
        Ok(Self {
            covered,
            summary_at,
        })
    }
}

struct RenderedJournal {
    messages: Vec<Message>,
    current_user_seen: bool,
    current_user_start: Option<usize>,
}

/// Bounded, deterministic accumulator shared by live direct-shell completion
/// and journal replay. It retains only the provider-visible head/tail while
/// counting the complete observed UTF-8-lossy projection incrementally.
#[derive(Default)]
pub struct UserCommandOutput {
    head: Vec<UserCommandOutputChunk>,
    head_bytes: usize,
    tail: VecDeque<UserCommandOutputChunk>,
    tail_bytes: usize,
    total_bytes: u64,
    source_newlines: usize,
    source_ends_with_newline: bool,
    full_labels_bytes: u64,
    full_label_projection_content_bytes: u64,
    full_last_stream: Option<OutputStream>,
    full_text: Utf8LossyLengthCounter,
}

struct UserCommandOutputChunk {
    stream: OutputStream,
    source_byte: usize,
    bytes: Vec<u8>,
    source_line: usize,
}

pub struct UserCommandOutputProjection {
    pub output_preview: String,
    pub source: haider_tools::OutputSource,
    pub output_truncated: bool,
    pub output_lossy_utf8: bool,
    pub output_bytes: u64,
    pub savings: Option<OutputSavings>,
}

#[derive(Default)]
struct Utf8LossyLengthCounter {
    pending: Vec<u8>,
    utf8_bytes: u64,
    projection_content_bytes: u64,
    lossy: bool,
}

fn provider_text_content_bytes(text: &str) -> u64 {
    u64::try_from(haider_tools::provider_request_text_projection_bytes(text).saturating_sub(2))
        .unwrap_or(u64::MAX)
}

impl Utf8LossyLengthCounter {
    fn push(&mut self, bytes: &[u8]) {
        let mut combined = Vec::with_capacity(self.pending.len().saturating_add(bytes.len()));
        combined.append(&mut self.pending);
        combined.extend_from_slice(bytes);
        let mut unread = combined.as_slice();
        while !unread.is_empty() {
            match std::str::from_utf8(unread) {
                Ok(text) => {
                    self.utf8_bytes = self
                        .utf8_bytes
                        .saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
                    self.projection_content_bytes = self
                        .projection_content_bytes
                        .saturating_add(provider_text_content_bytes(text));
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    self.utf8_bytes = self
                        .utf8_bytes
                        .saturating_add(u64::try_from(valid).unwrap_or(u64::MAX));
                    self.projection_content_bytes =
                        self.projection_content_bytes
                            .saturating_add(provider_text_content_bytes(&String::from_utf8_lossy(
                                &unread[..valid],
                            )));
                    unread = &unread[valid..];
                    if let Some(invalid) = error.error_len() {
                        // U+FFFD occupies three UTF-8 bytes, matching
                        // `String::from_utf8_lossy` used for the real preview.
                        self.utf8_bytes = self.utf8_bytes.saturating_add(3);
                        self.projection_content_bytes = self
                            .projection_content_bytes
                            .saturating_add(provider_text_content_bytes("�"));
                        self.lossy = true;
                        unread = &unread[invalid..];
                    } else {
                        self.pending.extend_from_slice(unread);
                        break;
                    }
                }
            }
        }
    }

    fn finish_segment(&mut self) {
        if !self.pending.is_empty() {
            self.pending.clear();
            self.utf8_bytes = self.utf8_bytes.saturating_add(3);
            self.projection_content_bytes = self
                .projection_content_bytes
                .saturating_add(provider_text_content_bytes("�"));
            self.lossy = true;
        }
    }
}

impl UserCommandOutput {
    const HEAD_BYTES: usize = USER_COMMAND_OUTPUT_PREVIEW_BYTES / 4;
    const TAIL_BYTES: usize = USER_COMMAND_OUTPUT_PREVIEW_BYTES - Self::HEAD_BYTES;

    pub fn push(&mut self, stream: OutputStream, bytes: &[u8]) {
        if self.full_last_stream != Some(stream) {
            self.full_text.finish_segment();
            let label = match (self.full_last_stream.is_none(), stream) {
                (true, OutputStream::Stdout) => "[stdout]\n",
                (true, OutputStream::Stderr) => "[stderr]\n",
                (false, OutputStream::Stdout) => "\n[stdout]\n",
                (false, OutputStream::Stderr) => "\n[stderr]\n",
            };
            self.full_labels_bytes = self
                .full_labels_bytes
                .saturating_add(u64::try_from(label.len()).unwrap_or(u64::MAX));
            self.full_label_projection_content_bytes = self
                .full_label_projection_content_bytes
                .saturating_add(provider_text_content_bytes(label));
            self.full_last_stream = Some(stream);
        }
        self.full_text.push(bytes);
        let source_byte = usize::try_from(self.total_bytes).unwrap_or(usize::MAX);
        let source_line = self.source_newlines;
        self.source_newlines += bytes.iter().filter(|&&byte| byte == b'\n').count();
        if !bytes.is_empty() {
            self.source_ends_with_newline = bytes.ends_with(b"\n");
        }
        self.total_bytes = self
            .total_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        let head_remaining = Self::HEAD_BYTES.saturating_sub(self.head_bytes);
        let head_len = bytes.len().min(head_remaining);
        if head_len > 0 {
            Self::push_chunk(
                &mut self.head,
                stream,
                &bytes[..head_len],
                source_line,
                source_byte,
            );
            self.head_bytes = self.head_bytes.saturating_add(head_len);
        }
        let tail = &bytes[head_len..];
        if tail.is_empty() {
            return;
        }
        let tail = if tail.len() > Self::TAIL_BYTES {
            &tail[tail.len() - Self::TAIL_BYTES..]
        } else {
            tail
        };
        self.tail.push_back(UserCommandOutputChunk {
            stream,
            source_byte: source_byte.saturating_add(bytes.len() - tail.len()),
            bytes: tail.to_vec(),
            source_line: source_line
                + bytes[..bytes.len() - tail.len()]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count(),
        });
        self.tail_bytes = self.tail_bytes.saturating_add(tail.len());
        while self.tail_bytes > Self::TAIL_BYTES {
            let excess = self.tail_bytes.saturating_sub(Self::TAIL_BYTES);
            let Some(front) = self.tail.front_mut() else {
                self.tail_bytes = 0;
                break;
            };
            if front.bytes.len() <= excess {
                self.tail_bytes = self.tail_bytes.saturating_sub(front.bytes.len());
                self.tail.pop_front();
            } else {
                front.source_line += front.bytes[..excess]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count();
                front.source_byte = front.source_byte.saturating_add(excess);
                front.bytes.drain(..excess);
                self.tail_bytes = self.tail_bytes.saturating_sub(excess);
            }
        }
    }

    fn push_chunk(
        chunks: &mut Vec<UserCommandOutputChunk>,
        stream: OutputStream,
        bytes: &[u8],
        source_line: usize,
        source_byte: usize,
    ) {
        if let Some(last) = chunks.last_mut()
            && last.stream == stream
            && last.source_byte.saturating_add(last.bytes.len()) == source_byte
        {
            last.bytes.extend_from_slice(bytes);
        } else {
            chunks.push(UserCommandOutputChunk {
                stream,
                bytes: bytes.to_vec(),
                source_line,
                source_byte,
            });
        }
    }

    pub fn finish(
        self,
        failed: bool,
        source_omitted_bytes_at_least: u64,
        source_complete: bool,
    ) -> UserCommandOutputProjection {
        self.finish_for_command("", failed, source_omitted_bytes_at_least, source_complete)
    }

    pub fn finish_for_command(
        mut self,
        command: &str,
        failed: bool,
        source_omitted_bytes_at_least: u64,
        source_complete: bool,
    ) -> UserCommandOutputProjection {
        self.full_text.finish_segment();
        let full_preview_bytes = self
            .full_labels_bytes
            .saturating_add(self.full_text.utf8_bytes);
        let full_output_lossy_utf8 = self.full_text.lossy;
        let mut preview = String::new();
        let retained_bytes = self.head_bytes.saturating_add(self.tail_bytes);
        let mut truncated = self.total_bytes > retained_bytes as u64;
        let mut lossy_utf8 = false;
        let mut source = haider_tools::OutputSource {
            repetitions: Vec::new(),
            bytes: usize::try_from(
                self.total_bytes
                    .saturating_add(source_omitted_bytes_at_least),
            )
            .unwrap_or(usize::MAX),
            lines: self.source_newlines
                + usize::from(self.total_bytes > 0 && !self.source_ends_with_newline),
            spans: Vec::new(),
            exact: source_complete,
        };
        let mut tail = Vec::new();
        for chunk in self.tail {
            Self::push_chunk(
                &mut tail,
                chunk.stream,
                &chunk.bytes,
                chunk.source_line,
                chunk.source_byte,
            );
        }
        for (index, chunk) in self.head.into_iter().chain(tail).enumerate() {
            let label = match (index, chunk.stream) {
                (0, OutputStream::Stdout) => "[stdout]\n",
                (0, OutputStream::Stderr) => "[stderr]\n",
                (_, OutputStream::Stdout) => "\n[stdout]\n",
                (_, OutputStream::Stderr) => "\n[stderr]\n",
            };
            preview.push_str(label);
            let (decoded, selected) = haider_tools::OutputSource::from_bytes(&chunk.bytes);
            lossy_utf8 |= std::str::from_utf8(&chunk.bytes).is_err();
            let offset = preview.len();
            for mut span in selected.spans {
                span.range = span.range.start + offset..span.range.end + offset;
                span.line += chunk.source_line;
                span.origin =
                    span.origin.start + chunk.source_byte..span.origin.end + chunk.source_byte;
                source.spans.push(span);
            }
            preview.push_str(&decoded);
        }
        source.exact &= source_omitted_bytes_at_least == 0;
        // E4 content law: the journal remains the raw command transcript.
        // Deterministic output adapters apply only while constructing the
        // provider-facing record from those raw bytes.
        let reduced = haider_tools::reduce_command_output(
            "shell_exec",
            command,
            &preview,
            failed,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        truncated |= reduced.text != preview && !reduced.text.ends_with(&preview);
        lossy_utf8 |= full_output_lossy_utf8;
        let retained_elided_bytes = self
            .total_bytes
            .saturating_sub(u64::try_from(retained_bytes).unwrap_or(u64::MAX));
        let omitted_bytes_exact = source.exact
            && reduced
                .savings
                .as_ref()
                .is_none_or(|savings| savings.omitted_bytes_exact);
        let mut final_source = source.project(&reduced.source);
        let decoding_omissions = source.bytes > source.retained_counts().0;
        let final_cap = (decoding_omissions
            || retained_elided_bytes > 0
            || source_omitted_bytes_at_least > 0
            || haider_tools::provider_request_text_projection_bytes(&preview)
                > USER_COMMAND_OUTPUT_PREVIEW_BYTES)
            .then(|| {
                let cap = source.cap(
                    &preview,
                    USER_COMMAND_OUTPUT_PREVIEW_BYTES,
                    "user_command_output_model_boundary",
                    retained_elided_bytes > 0,
                );
                final_source = source.after_cap(preview.len(), &cap);
                cap
            })
            .or_else(|| {
                reduced.savings.as_ref().map(|savings| {
                    // The reducer saw stream labels as presentation input. Re-map
                    // its selected source to the stream bytes before declaring the
                    // final count, so an omitted label is never a source omission.
                    let head = savings.retained_head_bytes.unwrap_or(0) as usize;
                    let tail = savings.retained_tail_bytes.unwrap_or(0) as usize;
                    let selected = format!(
                        "{}{}{}",
                        &reduced.text[..head],
                        if tail > 0 {
                            "\n[... output omitted; page with task_output ...]\n"
                        } else {
                            ""
                        },
                        &reduced.text[reduced.text.len() - tail..]
                    );
                    let separator_len = if tail > 0 {
                        "\n[... output omitted; page with task_output ...]\n".len()
                    } else {
                        0
                    };
                    let origins = reduced.source.select_ranges(&[
                        (0..head, 0),
                        (
                            reduced.text.len() - tail..reduced.text.len(),
                            head + separator_len,
                        ),
                    ]);
                    let mapped = source.project(&origins);
                    let (origins, text) = if mapped.exact {
                        (&mapped, selected.as_str())
                    } else {
                        (&source, preview.as_str())
                    };
                    let cap = origins.cap(
                        text,
                        USER_COMMAND_OUTPUT_PREVIEW_BYTES,
                        "user_command_output_model_boundary",
                        false,
                    );
                    final_source = origins.after_cap(text.len(), &cap);
                    cap
                })
            });
        let model_preview = if let Some(cap) = final_cap.as_ref() {
            truncated = true;
            cap.text.clone()
        } else {
            reduced.text
        };
        let changed = truncated
            || u64::try_from(model_preview.len()).unwrap_or(u64::MAX) != full_preview_bytes;
        let savings = changed.then(|| {
            let input_bytes = 2_u64
                .saturating_add(self.full_label_projection_content_bytes)
                .saturating_add(self.full_text.projection_content_bytes)
                .saturating_add(source_omitted_bytes_at_least);
            let mut savings = OutputSavings::from_provider_request_bytes(
                "user_command_output_model_boundary",
                usize::try_from(input_bytes).unwrap_or(usize::MAX),
                haider_tools::provider_request_text_projection_bytes(&model_preview),
                final_cap.as_ref().map_or_else(
                    || {
                        usize::try_from(
                            full_preview_bytes
                                .saturating_add(source_omitted_bytes_at_least)
                                .saturating_sub(
                                    u64::try_from(model_preview.len()).unwrap_or(u64::MAX),
                                ),
                        )
                        .unwrap_or(usize::MAX)
                    },
                    |cap| cap.savings.omitted_bytes as usize,
                ),
                omitted_bytes_exact,
            );
            savings.retained_head_bytes = final_cap.as_ref().map_or(
                Some(u64::try_from(self.head_bytes).unwrap_or(u64::MAX)),
                |cap| cap.savings.retained_head_bytes,
            );
            savings.retained_tail_bytes = final_cap.as_ref().map_or(
                Some(u64::try_from(self.tail_bytes).unwrap_or(u64::MAX)),
                |cap| cap.savings.retained_tail_bytes,
            );
            savings.source_omitted_bytes_at_least =
                (source_omitted_bytes_at_least > 0).then_some(source_omitted_bytes_at_least);
            savings
        });
        UserCommandOutputProjection {
            output_preview: model_preview,
            source: final_source,
            output_truncated: truncated,
            output_lossy_utf8: lossy_utf8,
            output_bytes: self.total_bytes,
            savings,
        }
    }
}

async fn compile_ancestry(
    envelopes: &[RawEnvelope],
    ancestry: &[TreeEntry],
    indexed_facts: Option<&JournalFactsIndex>,
    artifacts: Option<&dyn ArtifactReader>,
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
) -> Result<CompiledPromptProjection, HaiderError> {
    let plan = ProjectionPlan::build(ancestry)?;
    // Rendering may flush once per owning branch and compaction boundary.
    // Fold the journal-wide terminal/menu/origin facts once so those flushes
    // do not each rescan the complete envelope vector.
    let owned_facts = indexed_facts
        .is_none()
        .then(|| JournalFactsIndex::build(envelopes));
    let Some(indexed_facts) = indexed_facts.or(owned_facts.as_ref()) else {
        return Err(corrupt("prompt journal fact index was not installed"));
    };
    // Index once by the already-fixed agent and owning branch. An ancestry
    // node can then select its `(fragment_after, seq]` slice with two binary
    // searches instead of rescanning the complete journal for every node.
    let mut fragments = HashMap::<Option<BranchId>, Vec<&RawEnvelope>>::new();
    for envelope in envelopes {
        if envelope.agent_id.as_ref() == agent_id {
            fragments
                .entry(envelope.branch_id.clone())
                .or_default()
                .push(envelope);
        }
    }
    let mut messages = Vec::new();
    let mut current_user_seen = false;
    let mut current_user_start = None;
    let mut latest_compaction_summary_end = None;
    let mut verbatim = Vec::new();
    let mut verbatim_owner = None::<Option<BranchId>>;

    for (index, entry) in ancestry.iter().enumerate() {
        if let Some(compaction) = plan.summary_at.get(&index) {
            if let Some(owner) = verbatim_owner.take() {
                flush_verbatim(
                    &mut verbatim,
                    indexed_facts,
                    owner.as_ref(),
                    agent_id,
                    current_run,
                    &mut current_user_seen,
                    &mut current_user_start,
                    &mut messages,
                )?;
            }
            let reader = artifacts.ok_or_else(|| {
                corrupt(format!(
                    "compaction node {} requires artifact {} but no artifact reader was supplied",
                    compaction.node, compaction.summary_artifact
                ))
            })?;
            let bytes = reader
                .read_artifact(&compaction.summary_artifact)
                .await
                .map_err(|error| {
                    corrupt(format!(
                        "compaction node {} summary {} is unavailable: {}",
                        compaction.node, compaction.summary_artifact, error.message
                    ))
                })?;
            let summary = String::from_utf8(bytes).map_err(|error| {
                corrupt(format!(
                    "compaction node {} summary {} is not UTF-8: {error}",
                    compaction.node, compaction.summary_artifact
                ))
            })?;
            messages.push(Message::user_text(summary));
            latest_compaction_summary_end = Some(messages.len());
        }

        if plan.covered.contains(&index) || matches!(entry.node.kind, NodeKind::Compaction { .. }) {
            continue;
        }
        if verbatim_owner.as_ref() != Some(&entry.owner_branch) {
            if let Some(owner) = verbatim_owner.take() {
                flush_verbatim(
                    &mut verbatim,
                    indexed_facts,
                    owner.as_ref(),
                    agent_id,
                    current_run,
                    &mut current_user_seen,
                    &mut current_user_start,
                    &mut messages,
                )?;
            }
            verbatim_owner = Some(entry.owner_branch.clone());
        }
        if let Some(scoped) = fragments.get(&entry.owner_branch) {
            let start = scoped.partition_point(|envelope| envelope.seq <= entry.fragment_after);
            let end = scoped.partition_point(|envelope| envelope.seq <= entry.seq);
            verbatim.extend(
                scoped[start..end]
                    .iter()
                    .map(|envelope| (*envelope).clone()),
            );
        }
    }
    if let Some(owner) = verbatim_owner {
        flush_verbatim(
            &mut verbatim,
            indexed_facts,
            owner.as_ref(),
            agent_id,
            current_run,
            &mut current_user_seen,
            &mut current_user_start,
            &mut messages,
        )?;
    }
    if let Some(current_run) = current_run
        && !current_user_seen
    {
        return Err(corrupt(format!(
            "accepted run {current_run} has no tree-selected committed user message"
        )));
    }
    let current_user_start = current_user_start.unwrap_or(messages.len());
    let mut projection = CompiledPromptProjection {
        stable_history_end: current_user_start,
        current_user_start,
        latest_compaction_summary_end,
        messages,
    };
    apply_structural_trim_events(envelopes, ancestry, agent_id, current_run, &mut projection)?;
    Ok(projection)
}

fn apply_structural_trim_events(
    envelopes: &[RawEnvelope],
    ancestry: &[TreeEntry],
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
    projection: &mut CompiledPromptProjection,
) -> Result<(), HaiderError> {
    let mut fragments = HashMap::<Option<BranchId>, Vec<&RawEnvelope>>::new();
    for envelope in envelopes {
        if envelope.agent_id.as_ref() == agent_id {
            fragments
                .entry(envelope.branch_id.clone())
                .or_default()
                .push(envelope);
        }
    }
    let mut selections = Vec::<(u64, String)>::new();
    let mut seen_savings_events = HashSet::new();
    for entry in ancestry {
        let Some(scoped) = fragments.get(&entry.owner_branch) else {
            continue;
        };
        let start = scoped.partition_point(|envelope| envelope.seq <= entry.fragment_after);
        let end = scoped.partition_point(|envelope| envelope.seq <= entry.seq);
        for envelope in &scoped[start..end] {
            if !seen_savings_events.insert(envelope.seq) {
                continue;
            }
            let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
                envelope.payload.decode_event()
            else {
                continue;
            };
            if let Some(event) = ContextSavingsEvent::try_from_extension_item(&item)
                .map_err(|error| corrupt(format!("context-savings event is malformed: {error}")))?
                && let Some((_, removed_tool_call_ids)) = event.conversation()
            {
                selections.extend(
                    removed_tool_call_ids
                        .iter()
                        .cloned()
                        .map(|call_id| (envelope.seq, call_id)),
                );
            }
        }
    }
    // A structural trim commits before the provider request that will create
    // the next assistant tree node. If the daemon restarts in that interval,
    // the event is newer than the ancestry head but remains authoritative for
    // this accepted run's provider view.
    if let Some(current_run) = current_run {
        for envelope in envelopes.iter().filter(|envelope| {
            envelope.agent_id.as_ref() == agent_id && envelope.run_id.as_ref() == Some(current_run)
        }) {
            if !seen_savings_events.insert(envelope.seq) {
                continue;
            }
            let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
                envelope.payload.decode_event()
            else {
                continue;
            };
            if let Some(event) = ContextSavingsEvent::try_from_extension_item(&item)
                .map_err(|error| corrupt(format!("context-savings event is malformed: {error}")))?
                && let Some((_, removed_tool_call_ids)) = event.conversation()
            {
                selections.extend(
                    removed_tool_call_ids
                        .iter()
                        .cloned()
                        .map(|call_id| (envelope.seq, call_id)),
                );
            }
        }
    }
    selections.sort_by_key(|(seq, _)| *seq);
    for (_, call_id) in selections {
        remove_oldest_complete_tool_pair(projection, &call_id);
    }
    Ok(())
}

fn remove_oldest_complete_tool_pair(
    projection: &mut CompiledPromptProjection,
    removed_call_id: &str,
) {
    let mut pending_call = None;
    let mut pair = None;
    'messages: for (message_index, message) in projection.messages.iter().enumerate() {
        for (block_index, block) in message.blocks.iter().enumerate() {
            let coordinate = (message_index, block_index);
            match block {
                Block::ToolCall { call_id, .. } if call_id == removed_call_id => {
                    if pending_call.is_some() {
                        // Live trimming never records an ambiguous pair, so
                        // restart replay stays conservative instead of
                        // guessing between two unmatched calls.
                        return;
                    }
                    pending_call = Some(coordinate);
                }
                Block::ToolResult {
                    call_id, images, ..
                } if call_id == removed_call_id => {
                    let Some(call) = pending_call else {
                        continue;
                    };
                    if call.0 >= coordinate.0 || !images.is_empty() {
                        return;
                    }
                    pair = Some((call, coordinate));
                    break 'messages;
                }
                _ => {}
            }
        }
    }
    let Some((call, result)) = pair else {
        return;
    };
    let stable_history_end = projection.stable_history_end;
    let current_user_start = projection.current_user_start;
    let latest_summary_end = projection.latest_compaction_summary_end;
    let mut removed_before_stable = 0_usize;
    let mut removed_before_current = 0_usize;
    let mut removed_before_summary = 0_usize;
    let mut message_index = 0_usize;
    projection.messages.retain_mut(|message| {
        let original_index = message_index;
        message_index = message_index.saturating_add(1);
        let mut block_index = 0_usize;
        message.blocks.retain(|_| {
            let coordinate = (original_index, block_index);
            block_index = block_index.saturating_add(1);
            coordinate != call && coordinate != result
        });
        let retain = !message.blocks.is_empty();
        if !retain {
            removed_before_stable += usize::from(original_index < stable_history_end);
            removed_before_current += usize::from(original_index < current_user_start);
            removed_before_summary +=
                usize::from(latest_summary_end.is_some_and(|end| original_index < end));
        }
        retain
    });
    projection.stable_history_end = stable_history_end.saturating_sub(removed_before_stable);
    projection.current_user_start = current_user_start.saturating_sub(removed_before_current);
    projection.latest_compaction_summary_end =
        latest_summary_end.map(|end| end.saturating_sub(removed_before_summary));
}

#[allow(clippy::too_many_arguments)]
fn flush_verbatim(
    verbatim: &mut Vec<RawEnvelope>,
    indexed_facts: &JournalFactsIndex,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
    current_user_seen: &mut bool,
    current_user_start: &mut Option<usize>,
    messages: &mut Vec<Message>,
) -> Result<(), HaiderError> {
    if verbatim.is_empty() {
        return Ok(());
    }
    let rendered = render_journal_with_indexed_facts(
        verbatim,
        indexed_facts,
        branch_id,
        agent_id,
        current_run,
        false,
    )?;
    if current_user_start.is_none()
        && let Some(relative) = rendered.current_user_start
    {
        *current_user_start = Some(messages.len().saturating_add(relative));
    }
    *current_user_seen |= rendered.current_user_seen;
    messages.extend(rendered.messages);
    verbatim.clear();
    Ok(())
}

#[derive(Default)]
struct JournalFactsIndex {
    timelines: HashMap<PromptTimelineKey, JournalFactsState>,
}

#[derive(Default)]
struct JournalFactsState {
    facts: JournalFacts,
    error: Option<HaiderError>,
}

#[derive(Default)]
struct JournalFacts {
    terminal: HashMap<RunId, RunState>,
    automatic_continuation_through: HashMap<RunId, u64>,
    partial_menus: HashMap<MenuId, (haider_protocol::ids::ItemId, String, u32)>,
    continued_partial_items: HashSet<haider_protocol::ids::ItemId>,
    user_command_origins: HashMap<haider_protocol::ids::ItemId, UserCommandOriginV1>,
    user_command_savings: HashMap<haider_protocol::ids::ItemId, OutputSavings>,
    process_captures: HashMap<(RunId, String), haider_protocol::ids::EffectId>,
    retracted_prompts: HashSet<u64>,
}

impl JournalFactsIndex {
    fn entry_count(&self) -> usize {
        self.timelines
            .values()
            .map(|state| {
                state
                    .facts
                    .terminal
                    .len()
                    .saturating_add(state.facts.automatic_continuation_through.len())
                    .saturating_add(state.facts.partial_menus.len())
                    .saturating_add(state.facts.continued_partial_items.len())
                    .saturating_add(state.facts.user_command_origins.len())
                    .saturating_add(state.facts.user_command_savings.len())
                    .saturating_add(state.facts.process_captures.len())
                    .saturating_add(state.facts.retracted_prompts.len())
            })
            .fold(0_usize, usize::saturating_add)
    }

    fn build(envelopes: &[RawEnvelope]) -> Self {
        let mut index = Self::default();
        for envelope in envelopes {
            index.push(envelope);
        }
        index
    }

    fn push(&mut self, envelope: &RawEnvelope) {
        let payload = envelope.payload.decode_event().ok();
        self.push_decoded(envelope, payload.as_ref());
    }

    fn push_decoded(&mut self, envelope: &RawEnvelope, payload: Option<&EventPayload>) {
        let timeline = PromptTimelineKey {
            branch_id: envelope.branch_id.clone(),
            agent_id: envelope.agent_id.clone(),
        };
        let state = self.timelines.entry(timeline).or_default();
        if state.error.is_none()
            && let Err(error) = state.facts.push(envelope, payload)
        {
            state.error = Some(error);
        }
    }

    fn facts(
        &self,
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<Option<&JournalFacts>, HaiderError> {
        let timeline = PromptTimelineKey {
            branch_id: branch_id.cloned(),
            agent_id: agent_id.cloned(),
        };
        let Some(state) = self.timelines.get(&timeline) else {
            return Ok(None);
        };
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        Ok(Some(&state.facts))
    }
}

impl JournalFacts {
    fn build(
        envelopes: &[RawEnvelope],
        branch_id: Option<&BranchId>,
        agent_id: Option<&AgentId>,
    ) -> Result<Self, HaiderError> {
        let mut facts = Self::default();
        for envelope in envelopes {
            if scoped(envelope, branch_id, agent_id) {
                let payload = envelope.payload.decode_event().ok();
                facts.push(envelope, payload.as_ref())?;
            }
        }
        Ok(facts)
    }

    fn push(
        &mut self,
        envelope: &RawEnvelope,
        payload: Option<&EventPayload>,
    ) -> Result<(), HaiderError> {
        if let Some(fact) =
            haider_protocol::retraction::PromptRetractedV1::from_payload_value(&envelope.payload)
        {
            self.retracted_prompts.insert(fact.prompt_seq);
            return Ok(());
        }
        let Some(run_id) = envelope.run_id.clone() else {
            return Ok(());
        };
        let Some(payload) = payload else {
            return Ok(());
        };
        match payload {
            EventPayload::RunState(state) => {
                self.terminal.insert(run_id, state.clone());
            }
            EventPayload::MenuOpened(menu) => {
                if let MenuKind::ErrorRecovery {
                    card: ErrorRecoveryCardKind::PartialStream,
                    option_actions,
                    source_item: Some(item_id),
                    ..
                } = &menu.kind
                    && let Some(action_index) = option_actions
                        .iter()
                        .position(|action| *action == ErrorAction::ContinuePartial)
                    && let Some(option) = menu.options.get(action_index)
                {
                    self.partial_menus.insert(
                        menu.id.clone(),
                        (
                            item_id.clone(),
                            option.key.clone(),
                            u32::try_from(action_index).unwrap_or(u32::MAX),
                        ),
                    );
                }
            }
            EventPayload::MenuAnswered(answer) => {
                if let Some((item_id, continue_key, continue_index)) =
                    self.partial_menus.get(&answer.menu)
                    && answer
                        .option_key
                        .as_deref()
                        .map_or(answer.option_index == *continue_index, |key| {
                            key == continue_key
                        })
                {
                    self.continued_partial_items.insert(item_id.clone());
                }
            }
            EventPayload::ProcessSignalRecorded(signal) if signal.artifact.is_some() => {
                self.process_captures.insert(
                    (signal.run_id.clone(), signal.call_id.clone()),
                    signal.effect_id.clone(),
                );
            }
            EventPayload::Item(ItemEvent::Completed { item, .. }) => {
                if let TurnItem::Extension { kind, data } = item
                    && kind == AUTOMATIC_CONTINUATION_KIND
                {
                    let items: Vec<ItemId> = serde_json::from_value(
                        data.get("incomplete_items").cloned().unwrap_or_default(),
                    )
                    .map_err(|error| {
                        corrupt(format!("malformed automatic continuation: {error}"))
                    })?;
                    self.continued_partial_items.extend(items);
                    self.automatic_continuation_through
                        .insert(run_id.clone(), envelope.seq);
                }
                if let Some(event) =
                    ContextSavingsEvent::try_from_extension_item(item).map_err(|error| {
                        corrupt(format!("context-savings event is malformed: {error}"))
                    })?
                    && let Some(savings) = event.tool_output()
                    && savings.scope == "user_command_output_model_boundary"
                    && let Some(source_item_id) = savings.source_item_id.as_deref()
                {
                    let source_item_id = ItemId::new(source_item_id);
                    if self
                        .user_command_savings
                        .insert(source_item_id, savings.clone())
                        .is_some()
                    {
                        return Err(corrupt("duplicate user-command context-savings event"));
                    }
                }
                let origin =
                    UserCommandOriginV1::try_from_extension_item(item).map_err(|error| {
                        corrupt(format!("malformed user-command origin marker: {error}"))
                    })?;
                if let Some(origin) = origin
                    && self
                        .user_command_origins
                        .insert(origin.command_item_id.clone(), origin)
                        .is_some()
                {
                    return Err(corrupt("duplicate user-command origin marker"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn render_journal(
    selected: &[RawEnvelope],
    all_envelopes: &[RawEnvelope],
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
    require_current_user: bool,
) -> Result<RenderedJournal, HaiderError> {
    let facts = JournalFacts::build(all_envelopes, branch_id, agent_id)?;
    render_journal_with_facts(
        selected,
        &facts,
        branch_id,
        agent_id,
        current_run,
        require_current_user,
    )
}

fn render_journal_with_indexed_facts(
    selected: &[RawEnvelope],
    indexed_facts: &JournalFactsIndex,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
    require_current_user: bool,
) -> Result<RenderedJournal, HaiderError> {
    let empty = JournalFacts::default();
    let facts = indexed_facts.facts(branch_id, agent_id)?.unwrap_or(&empty);
    render_journal_with_facts(
        selected,
        facts,
        branch_id,
        agent_id,
        current_run,
        require_current_user,
    )
}

#[derive(Clone, PartialEq, Eq)]
enum ContinuedProviderRound {
    Request(u64),
    Journal(u64),
}

#[derive(Clone)]
struct ContinuedMessageGroup {
    round: (RunId, ContinuedProviderRound),
    order: u64,
}

/// Recover the live assistant-message boundary from item lifetimes. A terminal
/// receipt can precede deferred tool completion, so completion order alone is
/// insufficient. Read only payload skeletons: native reply arenas stay shared.
fn continued_provider_rounds(
    selected: &[RawEnvelope],
    facts: &JournalFacts,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
) -> HashMap<u64, ContinuedMessageGroup> {
    if facts.automatic_continuation_through.is_empty() {
        return HashMap::new();
    }
    let mut rounds = HashMap::<RunId, u64>::new();
    let mut origins = HashMap::<(RunId, String), ContinuedProviderRound>::new();
    let mut result = HashMap::new();
    let mut tool_order = HashMap::new();
    let mut call_items = HashMap::new();
    for envelope in selected {
        if !scoped(envelope, branch_id, agent_id) {
            continue;
        }
        let Some(run_id) = &envelope.run_id else {
            continue;
        };
        if !facts.automatic_continuation_through.contains_key(run_id) {
            continue;
        }
        let payload = &envelope.payload;
        if let Some(item) = payload.get("item")
            && item.get("item").and_then(serde_json::Value::as_str) == Some("tool_call")
            && let Some(call_id) = item.get("call_id").and_then(serde_json::Value::as_str)
            && let Some(item_id) = payload.get("item_id").and_then(serde_json::Value::as_str)
        {
            call_items.insert((run_id.clone(), call_id.to_owned()), item_id.to_owned());
        }
        if payload.get("event").and_then(serde_json::Value::as_str) == Some("completed")
            && payload
                .get("item")
                .and_then(|item| item.get("kind"))
                .and_then(serde_json::Value::as_str)
                == Some(crate::actor::ROUTE_REPLAY_EVENT_EXTENSION_KIND)
            && let Some(event) = payload
                .get("item")
                .and_then(|item| item.get("data"))
                .and_then(|data| data.get("stream_event"))
            && event.get("event").and_then(serde_json::Value::as_str) == Some("tool_call_end")
            && let Some(call_id) = event.get("call_id").and_then(serde_json::Value::as_str)
            && let Some(item_id) = call_items.get(&(run_id.clone(), call_id.to_owned()))
        {
            // A buffered script is finalized only when Finish dispatches it.
            // The stream receipt retains its earlier assistant-block order.
            tool_order.insert((run_id.clone(), item_id.clone()), envelope.seq);
        }
        if payload.get("event").and_then(serde_json::Value::as_str) == Some("completed")
            && payload
                .get("item")
                .and_then(|item| item.get("kind"))
                .and_then(serde_json::Value::as_str)
                == Some(haider_protocol::item::TOOL_ARGUMENTS_FINALIZED_EXTENSION_KIND)
            && let Some(item_id) = payload
                .get("item")
                .and_then(|item| item.get("data"))
                .and_then(|data| data.get("tool_item_id"))
                .and_then(serde_json::Value::as_str)
        {
            tool_order
                .entry((run_id.clone(), item_id.to_owned()))
                .or_insert(envelope.seq);
        }
    }
    for envelope in selected {
        let Some(run_id) = &envelope.run_id else {
            continue;
        };
        if !scoped(envelope, branch_id, agent_id)
            || !facts.automatic_continuation_through.contains_key(run_id)
        {
            continue;
        }
        let round = rounds.entry(run_id.clone()).or_default();
        let payload = &envelope.payload;
        if let Some(item_id) = payload.get("item_id").and_then(serde_json::Value::as_str) {
            let request = payload
                .get("provider_request")
                .and_then(|value| {
                    serde_json::from_value::<haider_protocol::cache::ProviderRequestAttemptV1>(
                        value.clone(),
                    )
                    .ok()
                })
                .filter(|request| request.run_id == *run_id);
            let origin = origins
                .entry((run_id.clone(), item_id.to_owned()))
                .or_insert_with(|| {
                    request.map_or(ContinuedProviderRound::Journal(*round), |request| {
                        ContinuedProviderRound::Request(request.request_ordinal)
                    })
                });
            result.insert(
                envelope.seq,
                ContinuedMessageGroup {
                    round: (run_id.clone(), origin.clone()),
                    order: tool_order
                        .get(&(run_id.clone(), item_id.to_owned()))
                        .copied()
                        .unwrap_or(envelope.seq),
                },
            );
        }
        if payload.get("event").and_then(serde_json::Value::as_str) == Some("completed")
            && payload
                .get("item")
                .and_then(|item| item.get("kind"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| {
                    kind == "provider_round_terminal_v1" || kind == AUTOMATIC_CONTINUATION_KIND
                })
        {
            *round = round.saturating_add(1);
        }
    }
    result
}

/// Join the assistant blocks from one provider response before its tool
/// receipts, just as the live actor does. User inputs and continuation notes
/// always end a group. Keep the current-user cache boundary in the new indices.
fn restore_continued_message_groups(
    messages: Vec<Message>,
    rounds: Vec<Option<ContinuedMessageGroup>>,
    current_user_start: &mut Option<usize>,
) -> Vec<Message> {
    fn flush(
        grouped: &mut Vec<Message>,
        chunks: &mut Vec<(u64, Vec<Block>)>,
        receipts: &mut Vec<Message>,
    ) {
        if !chunks.is_empty() {
            chunks.sort_by_key(|(order, _)| *order);
            let blocks = std::mem::take(chunks)
                .into_iter()
                .flat_map(|(_, blocks)| blocks)
                .collect();
            grouped.push(Message::assistant(blocks));
        }
        grouped.append(receipts);
    }
    let mut grouped = Vec::with_capacity(messages.len());
    let original_user_start = current_user_start.take();
    let mut active = None;
    let mut chunks = Vec::new();
    let mut receipts = Vec::new();
    for (index, (message, group)) in messages.into_iter().zip(rounds).enumerate() {
        let round = group.as_ref().map(|group| group.round.clone());
        if round.is_none() || round != active {
            flush(&mut grouped, &mut chunks, &mut receipts);
            active = round;
        }
        if original_user_start == Some(index) {
            *current_user_start = Some(grouped.len());
        }
        match (group, message.role) {
            (Some(group), MessageRole::Assistant) => chunks.push((group.order, message.blocks)),
            (Some(_), MessageRole::Tool) => receipts.push(message),
            _ => grouped.push(message),
        }
    }
    flush(&mut grouped, &mut chunks, &mut receipts);
    grouped
}

fn render_journal_with_facts(
    selected: &[RawEnvelope],
    facts: &JournalFacts,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
    current_run: Option<&RunId>,
    require_current_user: bool,
) -> Result<RenderedJournal, HaiderError> {
    let _phase =
        haider_platform::phase_trace::scope(haider_platform::phase_trace::Phase::ProjectionDigest);
    let mut messages = Vec::new();
    let mut message_rounds = Vec::new();
    let provider_rounds = continued_provider_rounds(selected, facts, branch_id, agent_id);
    let mut pending_tool_results = HashMap::<String, BoundedResult>::new();
    let mut user_command_outputs =
        HashMap::<haider_protocol::ids::ItemId, UserCommandOutput>::new();
    let mut current_user_seen = false;
    let mut current_user_start = None;
    for envelope in selected {
        if facts.retracted_prompts.contains(&envelope.seq) {
            continue;
        }
        if !scoped(envelope, branch_id, agent_id) {
            continue;
        }
        // W-A background task facts render as bounded user-role notices
        // BEFORE the run-terminal gate: a task outlives its spawning run by
        // design, so its completion must reach the next prompt even when
        // that run was cancelled. `render.prompt` stays the one off switch —
        // a steer-delivered completion journals with `Omit` because the
        // durable steer user message already carries the prompt copy.
        if envelope.render.prompt != PromptRender::Omit
            && let Some(event) = TaskEventPayload::from_payload_value(&envelope.payload)
        {
            messages.push(Message::user_text(task_event_notice(&event)));
            message_rounds.push(None);
            continue;
        }
        let Some(run_id) = envelope.run_id.clone() else {
            continue;
        };
        let is_current = current_run.is_some_and(|current| run_id == *current);
        let continued_content = facts
            .automatic_continuation_through
            .get(&run_id)
            .is_some_and(|through| envelope.seq <= *through);
        let prior_state = facts.terminal.get(&run_id);
        // Invariant since the terminal-history flip (f53cb2c): every run that
        // was previously visible only through the narrow terminal
        // user-command lane (`!is_current && prior_state is terminal`) is now
        // ordinarily visible — `ordinary_visible` is a strict superset of the
        // retired `terminal_user_command_visible`, so it alone gates below.
        let ordinary_visible = is_current || prior_state.is_some_and(RunState::is_terminal);
        if !ordinary_visible {
            continue;
        }
        if envelope.render.prompt != PromptRender::Omit
            && (!is_current || continued_content)
            && let Some((provider, data)) = envelope.payload.provider_opaque_data()
        {
            messages.push(Message::assistant(vec![Block::ProviderOpaque {
                provider,
                data,
            }]));
            message_rounds.push(provider_rounds.get(&envelope.seq).cloned());
            continue;
        }
        let Ok(payload) = envelope.payload.decode_event() else {
            continue;
        };
        // Direct-shell chunks are raw durable/UI facts with prompt=omit. The
        // completed command item below is the sole prompt record, and adapts
        // this accumulated raw transcript exactly once for the model.
        if let EventPayload::Item(ItemEvent::Delta {
            item_id,
            delta: ItemDelta::CommandOutput { stream, chunk_b64 },
        }) = &payload
            && facts.user_command_origins.contains_key(item_id)
        {
            let bytes = BASE64.decode(chunk_b64).map_err(|error| {
                corrupt(format!(
                    "user command output for item {item_id} is not valid base64: {error}"
                ))
            })?;
            user_command_outputs
                .entry(item_id.clone())
                .or_default()
                .push(*stream, &bytes);
            continue;
        }
        if envelope.render.prompt == PromptRender::Omit {
            continue;
        }
        let message_start = messages.len();
        match payload {
            EventPayload::UserMessage {
                text, attachments, ..
            } => {
                let mut blocks = vec![Block::Text { text: text.into() }];
                blocks.extend(attachments.into_iter().map(Block::Attachment));
                messages.push(Message {
                    input_origin: None,
                    role: MessageRole::User,
                    blocks,
                });
                if is_current {
                    current_user_seen = true;
                    current_user_start.get_or_insert(messages.len().saturating_sub(1));
                }
            }
            EventPayload::PeerMessage(message) => {
                messages.push(Message::peer_input(&message));
                if is_current {
                    current_user_seen = true;
                    current_user_start.get_or_insert(messages.len().saturating_sub(1));
                }
            }
            EventPayload::Item(ItemEvent::Completed { item_id, item }) if !is_current || continued_content => match item
            {
                TurnItem::AgentMessage { text } => {
                    messages.push(Message::assistant(vec![Block::Text { text }]));
                }
                TurnItem::IncompleteAgentMessage { text, .. }
                    if facts.continued_partial_items.contains(&item_id) =>
                {
                    messages.push(Message::assistant(vec![Block::Text { text }]));
                }
                TurnItem::CommandExecution {
                    call_id,
                    command,
                    status,
                    exit_code,
                } if facts
                    .user_command_origins
                    .get(&item_id)
                    .is_some_and(|origin| origin.call_id == call_id) =>
                {
                    let output = user_command_outputs.remove(&item_id).unwrap_or_default();
                    let failed = status != haider_protocol::item::ToolStatus::Completed;
                    let recorded_savings = facts.user_command_savings.get(&item_id);
                    let source_omitted_bytes_at_least = recorded_savings
                        .and_then(|savings| savings.source_omitted_bytes_at_least)
                        .unwrap_or(0);
                    let source_complete =
                        recorded_savings.is_none_or(|savings| savings.omitted_bytes_exact);
                    let mut output =
                        output.finish_for_command(&command, failed, source_omitted_bytes_at_least, source_complete);
                    // A successfully completed capture that is displayed in
                    // full earns no paging pointer. Cancelled commands retain
                    // one even when their observed prefix fits inline: their
                    // interrupted output remains explicitly pageable. Every
                    // pointer uses the deterministic conversation-local
                    // `cap:<call_id>` alias — the volatile effect handle must
                    // not enter provider content (row 63).
                    if facts
                        .process_captures
                        .contains_key(&(run_id.clone(), call_id.clone()))
                        && (status == haider_protocol::item::ToolStatus::Cancelled
                            || output.output_truncated
                            || source_omitted_bytes_at_least > 0)
                    {
                        output.output_preview.push('\n');
                        output.output_preview.push_str(&haider_tools::capture_paging_hint(
                            &call_id,
                            output.output_bytes,
                            source_omitted_bytes_at_least,
                        ));
                    }
                    messages.push(Message::user_command(UserCommandRecord {
                        call_id,
                        command: haider_tools::redact_output_text(&command),
                        status,
                        exit_code,
                        output_preview: output.output_preview,
                        output_bytes: output.output_bytes,
                        output_truncated: output.output_truncated,
                        output_lossy_utf8: output.output_lossy_utf8,
                    }));
                }
                TurnItem::ToolCall {
                    call_id,
                    name,
                    args,
                    status:
                        haider_protocol::item::ToolStatus::Completed
                        | haider_protocol::item::ToolStatus::Rejected
                        | haider_protocol::item::ToolStatus::Conflict
                        | haider_protocol::item::ToolStatus::Failed
                        | haider_protocol::item::ToolStatus::Unknown,
                    ..
                } => {
                    // A malformed call retains its raw bytes in the journal,
                    // but providers require tool-call arguments to be objects.
                    // Match the live repair continuation's empty placeholder.
                    let args = if !args.is_object() || pending_tool_results
                        .get(&call_id)
                        .is_some_and(crate::actor::repairable_tool_call_result)
                    {
                        serde_json::json!({})
                    } else {
                        args
                    };
                    let model_result = pending_tool_results.remove(&call_id).map(|result| {
                        let (preview, truncated) =
                            model_tool_result_preview_for_call(&name, &result, &call_id);
                        (result, preview, truncated)
                    });
                    messages.push(Message::assistant(vec![Block::ToolCall {
                        call_id: call_id.clone(),
                        name,
                        args,
                    }]));
                    if let Some((result, preview, truncated)) = model_result {
                        messages.push(if facts.automatic_continuation_through.contains_key(&run_id) {
                            Message::tool_result_with_receipt(call_id, preview, truncated, result.images, result.status)
                        } else {
                            Message::tool_result_with_images(call_id, preview, truncated, result.images)
                        });
                    }
                }
                TurnItem::Extension { ref kind, .. } if kind == AUTOMATIC_CONTINUATION_KIND => {
                    messages.push(Message::user_text(AUTOMATIC_CONTINUATION_NOTE));
                }
                TurnItem::Extension { ref kind, .. }
                    if kind == haider_protocol::request_budget::PROVIDER_REQUEST_BUDGET_EXTENSION_KIND =>
                {
                    if let Some(status) = haider_protocol::request_budget::RequestBudgetStatusV1::from_extension_item(&item) {
                        messages.push(Message::user_text(status.model_note()));
                    }
                }
                // Owner decision 2026-09-25: a main-thread stop leaves its
                // subagents running. The still-running marker and a detached
                // child's later-delivered result are bounded user-role notes
                // (a steered delivery journals the fact with prompt=omit).
                TurnItem::Extension { ref kind, .. }
                    if kind == haider_protocol::subagent_stop::SUBAGENTS_STILL_RUNNING_EXTENSION_KIND =>
                {
                    if let Some(marker) = haider_protocol::subagent_stop::SubagentsStillRunningV1::from_extension_item(&item) {
                        messages.push(Message::user_text(marker.model_note()));
                    }
                }
                TurnItem::Extension { ref kind, .. }
                    if kind == haider_protocol::subagent_stop::DETACHED_CHILD_RESULT_EXTENSION_KIND =>
                {
                    if let Some(result) = haider_protocol::subagent_stop::DetachedChildResultV1::from_extension_item(&item) {
                        messages.push(Message::user_text(result.model_note()));
                    }
                }
                TurnItem::Extension { ref kind, .. }
                    if kind == haider_protocol::loop_guard::LOOP_SUSPECTED_EXTENSION_KIND =>
                {
                    if let Some(note) =
                        haider_protocol::loop_guard::LoopSuspectedV1::from_extension_item(&item)
                    {
                        messages.push(Message::user_text(note.model_note()));
                    }
                }
                TurnItem::Extension { kind, data } if kind == PROVIDER_OPAQUE_EXTENSION_KIND => {
                    if let Some(block) = provider_opaque_extension(data) {
                        messages.push(Message::assistant(vec![block]));
                    }
                }
                _ => {}
            },
            EventPayload::ToolResult { call_id, result } if !is_current || continued_content => {
                pending_tool_results.insert(call_id, result);
            }
            _ => {}
        }
        message_rounds.extend(messages[message_start..].iter().map(|message| {
            (message.role != MessageRole::User)
                .then(|| provider_rounds.get(&envelope.seq).cloned())
                .flatten()
        }));
    }
    let messages =
        restore_continued_message_groups(messages, message_rounds, &mut current_user_start);
    if require_current_user && !current_user_seen {
        let current_run = current_run.map_or("<missing>", RunId::as_str);
        return Err(corrupt(format!(
            "accepted run {current_run} has no committed user message"
        )));
    }
    Ok(RenderedJournal {
        messages,
        current_user_seen,
        current_user_start,
    })
}

async fn read_all(
    store: &dyn StoreHandle,
    session_id: &SessionId,
) -> Result<Vec<RawEnvelope>, HaiderError> {
    let mut envelopes = Vec::new();
    let mut active_reply_arenas = HashMap::new();
    let mut completed_reply_arenas = HashMap::new();
    let mut cursor = 0;
    loop {
        let mut page = store
            .read_for(
                haider_platform::phase_trace::StoreReadCaller::PromptHistory,
                session_id,
                cursor,
                HISTORY_PAGE,
            )
            .await?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().map_or(cursor, |envelope| envelope.seq);
        for envelope in &mut page {
            canonicalize_reply_envelope(
                envelope,
                &mut active_reply_arenas,
                &mut completed_reply_arenas,
            );
        }
        envelopes.extend(page);
    }
    Ok(envelopes)
}

fn legacy_journal_only(
    envelopes: &[RawEnvelope],
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
) -> bool {
    let mut has_scoped_node = false;
    let mut has_registry_fact = branch_id.is_none();
    for envelope in envelopes {
        if BranchCreated::from_payload_value(&envelope.payload)
            .is_some_and(|created| Some(created.branch.branch_id) == branch_id.cloned())
        {
            has_registry_fact = true;
            continue;
        }
        let Ok(payload) = envelope.payload.decode_event() else {
            continue;
        };
        match payload {
            EventPayload::NodeCommitted(_)
                if envelope.branch_id.as_ref() == branch_id
                    && envelope.agent_id.as_ref() == agent_id =>
            {
                has_scoped_node = true;
            }
            _ => {}
        }
    }
    !has_scoped_node && !has_registry_fact
}

fn scoped(
    envelope: &RawEnvelope,
    branch_id: Option<&BranchId>,
    agent_id: Option<&AgentId>,
) -> bool {
    envelope.branch_id.as_ref() == branch_id && envelope.agent_id.as_ref() == agent_id
}

fn bounded_notice_header(text: &str, budget: usize) -> String {
    let cost = haider_tools::provider_request_text_projection_bytes;
    if cost(text) <= budget {
        return text.to_owned();
    }
    let render = |bytes: usize| {
        let mut head = bytes / 4;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = text.len().saturating_sub(bytes - head).max(head);
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        format!("{}…{}", &text[..head], &text[tail..])
    };
    let mut best = String::new();
    let mut low = 0;
    let mut high = text.len().min(budget);
    while low <= high {
        let middle = low + (high - low) / 2;
        let candidate = render(middle);
        if cost(&candidate) <= budget {
            best = candidate;
            low = middle + 1;
        } else if middle == 0 {
            break;
        } else {
            high = middle - 1;
        }
    }
    best
}

/// One bounded user-role prompt notice for a background task fact. Every
/// interpolated field is bounded at journal time. Clamp the complete notice,
/// including metadata and paging, so old or oversized facts obey 4 KiB too.
///
/// Public because the daemon's steer delivery reuses the SAME text: the
/// mid-turn injection and the next-turn prompt notice must never diverge.
pub fn task_event_notice(event: &TaskEventPayload) -> String {
    let completed = match event {
        TaskEventPayload::TaskStarted(started) => {
            let text = format!(
                "[background task started] {} ({}) — {}",
                started.name, started.task, started.command
            );
            return haider_tools::elide_text_head_tail(
                &text,
                TASK_TAIL_BYTES,
                "background_task_notice",
            )
            .map_or(text, |elided| elided.text);
        }
        TaskEventPayload::TaskCompleted(completed) => completed,
    };
    let cost = haider_tools::provider_request_text_projection_bytes;
    let has_digest = completed.output_digest.is_some();
    let body = completed
        .output_digest
        .as_deref()
        .unwrap_or(&completed.tail);
    let label = if body.trim().is_empty() {
        ""
    } else if has_digest {
        "\noutput digest:\n"
    } else {
        "\noutput tail:\n"
    };
    let source_complete = if has_digest {
        completed.output_digest_complete
    } else {
        !completed.truncated && completed.output_bytes == body.len() as u64
    };
    // New digests reserve a KiB for metadata. Generated metadata can shrink
    // independently; only a source omission earns the capture's paging hint.
    let will_clip = cost(body).saturating_add(cost(label) + 256) > TASK_TAIL_BYTES;
    let mut paging = if completed.artifact.is_some()
        && !completed.full_output_unavailable
        && (!source_complete || will_clip)
    {
        let captured = completed.output_bytes.min(TASK_OUTPUT_RETAIN_BYTES as u64);
        format!(
            "\n{}",
            haider_tools::task_paging_hint(
                completed.task.as_str(),
                captured,
                completed.output_bytes.saturating_sub(captured)
            )
        )
    } else {
        String::new()
    };
    if cost(&paging) > 512 {
        paging = "\n[Retained output: call list_tools({\"filter\":\"task_output\"}) first; page this task's capture with task_output.]".into();
    }
    let body_budget = TASK_TAIL_BYTES.saturating_sub(cost(&paging) + cost(label) + 256);
    let body = if cost(body) > body_budget || !has_digest && !source_complete && !body.is_empty() {
        // A full legacy inline body can also be selected from its source.
        // Older incomplete facts have no original line count; keep that
        // limitation explicit instead of asserting invented exactness.
        let mut source = haider_tools::OutputSource::complete(body);
        source.exact = source_complete && body.len() as u64 == completed.output_bytes;
        if !source.exact {
            source.bytes = source
                .bytes
                .max(usize::try_from(completed.output_bytes).unwrap_or(usize::MAX));
            source.lines = 0;
        }
        source
            .cap(
                body,
                body_budget,
                if has_digest {
                    "background_task_digest_byte_cap"
                } else {
                    "background_task_notice"
                },
                false,
            )
            .text
    } else {
        body.to_owned()
    };
    let disposition = match &completed.state {
        TaskTerminalState::Completed {
            exit_code: Some(code),
        } => format!("exited with code {code}"),
        TaskTerminalState::Completed { exit_code: None } => "exited (ended by signal)".into(),
        TaskTerminalState::Failed { reason } => format!("failed: {reason}"),
        TaskTerminalState::Killed => "was killed".into(),
    };
    let availability = if completed.full_output_unavailable {
        if has_digest {
            " (full output unavailable; bounded digest retained below)"
        } else {
            " (full output unavailable; bounded tail retained below)"
        }
    } else if !has_digest && completed.truncated {
        " (truncated; full retained output in the task artifact)"
    } else {
        ""
    };
    let header = format!(
        "[background task finished] {} ({}) {} after {}s — {} output bytes{}",
        completed.name,
        completed.task,
        disposition,
        completed.elapsed_ms / 1000,
        completed.output_bytes,
        availability
    );
    let header_budget = TASK_TAIL_BYTES.saturating_sub(cost(&body) + cost(&paging) + cost(label));
    let header = if cost(&header) <= header_budget {
        header
    } else {
        // Keep the outcome intact even when legacy names, IDs or reasons
        // contain enough escaped characters to consume the metadata budget.
        let status = if matches!(completed.state, TaskTerminalState::Failed { .. }) {
            "failed"
        } else {
            &disposition
        };
        let suffix = format!(
            " {status} after {}s — {} output bytes{availability}",
            completed.elapsed_ms / 1000,
            completed.output_bytes
        );
        let prefix = "[background task finished] ";
        let names = bounded_notice_header(
            &format!("{} ({})", completed.name, completed.task),
            header_budget.saturating_sub(cost(prefix) + cost(&suffix)),
        );
        format!("{prefix}{names}{suffix}")
    };
    format!("{header}{label}{body}{paging}")
}

fn provider_opaque_extension(data: serde_json::Value) -> Option<Block> {
    let object = data.as_object()?;
    let provider = object.get("provider")?.as_str()?.to_owned();
    let data = object.get("data")?.clone();
    Some(Block::ProviderOpaque {
        provider,
        data: data.into(),
    })
}

fn corrupt(message: impl Into<String>) -> HaiderError {
    HaiderError::new(ErrorCode::StoreCorrupt, message, false)
}

/// Conservative resident-body charge for a compiled provider projection.
/// This deliberately walks arena ranges and owned fields instead of invoking
/// generic serde, whose `ReplyText` compatibility serializer would allocate a
/// full String and then a second JSON buffer merely to count them.
fn serialized_body_bytes(messages: &[Message]) -> usize {
    fn json_bytes(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                std::mem::size_of::<serde_json::Value>()
            }
            serde_json::Value::String(text) => text.len(),
            serde_json::Value::Array(values) => values.iter().fold(
                values
                    .len()
                    .saturating_mul(std::mem::size_of::<serde_json::Value>()),
                |total, value| total.saturating_add(json_bytes(value)),
            ),
            serde_json::Value::Object(fields) => {
                fields
                    .iter()
                    .fold(fields.len().saturating_mul(128), |total, (key, value)| {
                        total
                            .saturating_add(key.len())
                            .saturating_add(json_bytes(value))
                    })
            }
        }
    }

    fn attachment_bytes(attachment: &AttachmentBlock) -> usize {
        match attachment {
            AttachmentBlock::Image { artifact, mime, .. } => {
                artifact.as_str().len().saturating_add(mime.len())
            }
            AttachmentBlock::PastedText { artifact, .. } => artifact.as_str().len(),
            AttachmentBlock::File { artifact, name, .. }
            | AttachmentBlock::Pdf { artifact, name, .. } => {
                artifact.as_str().len().saturating_add(name.len())
            }
            AttachmentBlock::Skill { name, version_hash } => {
                name.len().saturating_add(version_hash.len())
            }
        }
    }

    messages.iter().fold(
        messages
            .len()
            .saturating_mul(std::mem::size_of::<Message>()),
        |total, message| {
            message.blocks.iter().fold(
                total.saturating_add(
                    message
                        .blocks
                        .len()
                        .saturating_mul(std::mem::size_of::<Block>()),
                ),
                |total, block| {
                    total.saturating_add(match block {
                        Block::Text { text } => text.len(),
                        Block::Reasoning { summary } => summary.len(),
                        Block::ToolCall {
                            call_id,
                            name,
                            args,
                        } => call_id
                            .len()
                            .saturating_add(name.len())
                            .saturating_add(json_bytes(args)),
                        Block::ToolResult {
                            call_id,
                            preview,
                            images,
                            ..
                        } => images.iter().fold(
                            call_id.len().saturating_add(preview.len()),
                            |total, image| {
                                total
                                    .saturating_add(image.artifact.as_str().len())
                                    .saturating_add(image.media_type.len())
                            },
                        ),
                        Block::Attachment(attachment) => attachment_bytes(attachment),
                        Block::ProviderOpaque { provider, data } => provider
                            .len()
                            .saturating_add(json_bytes(data.template()))
                            .saturating_add(data.reply_text().map_or(0, ReplyText::len)),
                    })
                },
            )
        },
    )
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod cache_bound_tests {
    use super::*;

    fn resident(head_seq: u64) -> CachedPromptSession {
        CachedPromptSession {
            head_seq,
            ..CachedPromptSession::default()
        }
    }

    #[cfg(feature = "rss-census")]
    #[tokio::test]
    async fn rss_census_prompt_totals_and_details_precede_queued_removal() {
        let cache = PromptHistoryCache::default();
        let mut entry = resident(42);
        entry.retained_envelope_bytes = 123;
        entry.projections.reserve(2);
        let slots = entry.projections.capacity() * 4 * size_of::<usize>();
        cache.install(SessionId::new("one"), entry).await;
        let expected = cache.retention_stats().await;
        // Queue a removal immediately behind the reader on the FIFO mutex.
        let guard = cache.sessions.lock().await;
        let ((total, detail), (), ()) = tokio::join!(
            biased;
            cache.rss_census_retention(),
            async { cache.sessions.lock().await.clear() },
            async { drop(guard) }
        );
        assert_eq!(total, expected);
        assert_eq!(detail["sessions"], 1);
        assert_eq!(detail["per_session"][0]["head_seq"], 42);
        for row in [&detail, &detail["per_session"][0]] {
            assert_eq!(row["envelope_policy_charge_bytes"], 123);
            assert_eq!(row["projection_policy_charge_bytes"], 0);
            assert_eq!(row["index_slots_bytes_lower_bound"], slots);
            assert_eq!(
                row.get("retained_reply_text_bytes"),
                Some(&serde_json::Value::Null)
            );
        }
        assert_eq!(cache.retention_stats().await.sessions, 0);
    }

    #[tokio::test]
    async fn session_limit_evicts_the_least_recently_touched_entry() {
        let cache = PromptHistoryCache::default();
        #[cfg(feature = "rss-census")]
        let limit = cache.session_limit.0;
        #[cfg(not(feature = "rss-census"))]
        let limit = PROMPT_CACHE_SESSION_LIMIT;
        for index in 0..limit {
            cache
                .install(SessionId::new(format!("session-{index}")), resident(1))
                .await;
        }
        let touched = cache
            .sessions
            .lock()
            .await
            .remove(&SessionId::new("session-0"))
            .expect("oldest session remains resident before touch");
        cache.install(SessionId::new("session-0"), touched).await;
        cache
            .install(SessionId::new("session-new"), resident(1))
            .await;

        let sessions = cache.sessions.lock().await;
        assert!(sessions.contains_key(&SessionId::new("session-0")));
        assert!(!sessions.contains_key(&SessionId::new("session-1")));
        assert!(sessions.contains_key(&SessionId::new("session-new")));
    }

    #[tokio::test]
    async fn body_cap_retains_the_compiled_terminal_projection() {
        let cache = PromptHistoryCache::default();
        let timeline = PromptTimelineKey {
            branch_id: None,
            agent_id: None,
        };
        let mut cached = resident(42);
        cached.retained_envelope_bytes = PROMPT_CACHE_RETAINED_BYTES_LIMIT.saturating_add(1);
        cached.compaction_epochs.insert(timeline.clone(), 17);
        cached.saved_boundaries.insert(timeline.clone(), 31);
        let run_id = RunId::new("oversized-run");
        let projection = Arc::new(CompiledPromptProjection {
            messages: vec![Message::user_text("cached body")],
            stable_history_end: 0,
            current_user_start: 0,
            latest_compaction_summary_end: None,
        });
        let projection_key = PromptProjectionKey {
            head_seq: 42,
            compaction_epoch: 17,
            branch_id: None,
            agent_id: None,
            current_run: run_id.clone(),
        };
        cached.projections.insert(
            projection_key.clone(),
            CachedExactProjection {
                projection: Some(Arc::clone(&projection)),
                body_bytes: serialized_body_bytes(&projection.messages),
                cursor: PromptProjectionCursor::Journal,
            },
        );
        let projection_scope = PromptProjectionScope {
            compaction_epoch: 17,
            branch_id: None,
            agent_id: None,
        };
        cached.append_prefixes.insert(
            projection_scope.clone(),
            CachedCompiledPrefix {
                head_seq: 42,
                current_run: run_id,
                current_run_terminal: true,
                projection: Some(projection),
                body_bytes: 1,
                cursor: PromptProjectionCursor::Tree {
                    head_node: NodeId::new("cached-head"),
                },
            },
        );
        cache
            .install(SessionId::new("oversized-session"), cached)
            .await;

        let sessions = cache.sessions.lock().await;
        let cached = sessions
            .get(&SessionId::new("oversized-session"))
            .expect("terminal projection remains resident");
        assert!(!cached.bodies_evicted);
        assert!(cached.journal_prefix_compacted);
        assert!(cached.retained_heap_bytes() < PROMPT_CACHE_RETAINED_BYTES_LIMIT);
        assert_eq!(cached.head_seq, 42);
        assert_eq!(cached.compaction_epochs.get(&timeline), Some(&17));
        assert_eq!(cached.saved_boundaries.get(&timeline), Some(&31));
        assert_eq!(cached.projections.len(), 1);
        assert_eq!(cached.append_prefixes.len(), 1);
    }
}
