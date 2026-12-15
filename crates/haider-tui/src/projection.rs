//! Envelope → display projection: the render-independent core of the session
//! view. A [`SessionProjection`] consumes the session's `RawEnvelope` stream
//! in seq order and maintains everything a screen needs — badge state,
//! transcript entries, pinned todos, open menu, context tokens — so widgets
//! stay pure functions of this struct.
//!
//! Laws honored here:
//! - Item lifecycle (`started`/`delta`/`completed`): `Completed` carries the
//!   final item and REPLACES the block (deltas are advisory, replay-safe).
//! - Forward compatibility: opaque tagged payloads are skipped, never fatal.
//! - Honesty: seq gaps and orphan deltas are surfaced as counters, not hidden.
//!
//! Badge strings are sim goldens (`BADGE_LABEL` in the `/tui` sim). Protocol
//! states the sim predates (Queued, Verifying, Concluding, Cancelling) use
//! glyphs consistent with the sim's language. The sim's derived
//! `WAITING`-on-live-subagents state arrives with the subagent wave; here
//! `WAITING` renders only from `RunState::Waiting`.

use base64::Engine as _;
use haider_protocol::EventPayload;
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::error::{ErrorAction, ErrorPresentation};
use haider_protocol::history::{TodoItem, TodoState};
use haider_protocol::ids::{EffectId, ItemId, NodeId};
use haider_protocol::item::{ItemDelta, ItemEvent, TurnItem};
use haider_protocol::menu::Menu;
use haider_protocol::peer::{PeerDelivery, PeerKind};
use haider_protocol::provider::Usage;
use haider_protocol::state::{HarnessStatus, ReadinessCheck, RunState, VerifyStep, WaitReason};
use haider_protocol::workspace::{WorkspaceEventPayload, WorkspaceUnavailable};
use std::fmt::Write as _;

/// Command output kept per block for display — the FULL output lives in the
/// store; the transcript shows a bounded tail (bound at the edge, never let
/// display state grow with process output).
pub const OUTPUT_TAIL_MAX: usize = 8 * 1024;

const fn peer_kind_label(kind: PeerKind) -> &'static str {
    match kind {
        PeerKind::HaiderSession => "haider_session",
        PeerKind::External => "external",
    }
}

/// One rendered row of the transcript, in arrival order.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptEntry {
    /// A user message (`EventPayload::UserMessage`). `voice` marks a
    /// spoken submission (◉ sigil + ` · spoken` tag) — demo-local: the
    /// protocol has no voice surface yet, so the reducer pushes these.
    /// `from_main` marks a PARENT-AUTHORED row in a chip transcript
    /// (S3: → sigil + ` · from main` tag) — stream truth, never a guess:
    /// the daemon's child-prompt projection is the only writer of
    /// agent-scoped user rows, so every one of them crossed the
    /// parent→child boundary (spawn prompt, tool steer, chip-composer
    /// send alike).
    User {
        text: String,
        attachments: usize,
        voice: bool,
        from_main: bool,
    },
    /// A boundary-delivered message from another agent. This is its own
    /// taxonomy member: it must never inherit the user-row sigil, counting,
    /// history recall, or instruction semantics. Every peer row is untrusted
    /// by construction; callers cannot turn the marker off.
    Peer {
        msg_id: String,
        sender_address: String,
        sender: String,
        sender_kind: String,
        text: String,
        receipt: Option<PeerDelivery>,
    },
    /// A turn item and its streaming accumulation state.
    Item(ItemBlock),
    /// A display-only UI note (sim `NoteRow`): auto-title, interrupt, and
    /// mid-turn echoes. Workspace receipts remain structured until rendering.
    Note {
        text: String,
        /// Stable identity for a selection warning echoed by reply and journal.
        selection_notice_epoch: Option<u64>,
    },
    /// Keep workspace facts structured until the renderer has session homes.
    Workspace { event: WorkspaceEventPayload },
    /// A daemon-enforced provider capability refusal. This is deliberately
    /// neither a failed run nor a generic note: the model can adapt and the
    /// turn remains healthy.
    Refusal {
        provider: String,
        tool: String,
        reason: String,
    },
    /// A failed run's public reason. `text` is the plain/greppable
    /// authority; a typed presentation enables the structured card render.
    /// Client-observed and legacy wire failures carry `None`.
    Error {
        text: String,
        presentation: Option<ErrorPresentation>,
    },
    /// A shell builtin run against the demo VFS (sim ShellRow,
    /// tui.js:3910-3918) — deliberately envelope-free: the sim bypasses
    /// the model/harness ("local, instant, no model turn").
    Shell { cmd: String, out: String },
}

/// A turn item block plus the delta state that `TurnItem` itself cannot hold
/// (arg fragments while a tool call streams, bounded command output).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemBlock {
    pub item_id: ItemId,
    pub item: TurnItem,
    /// The hidden durable origin marker linked this command item to a direct
    /// user `!` submission. Model-origin command executions remain false.
    pub user_command: bool,
    /// True between `Started` and `Completed`.
    pub streaming: bool,
    /// Accumulated `ToolArgs` fragments (display-only; `Completed` carries
    /// the authoritative parsed args).
    pub args_fragments: String,
    /// Tail of decoded `CommandOutput` bytes, capped at [`OUTPUT_TAIL_MAX`].
    pub output_tail: Vec<u8>,
    /// True once the front of the output was dropped by the cap.
    pub output_truncated: bool,
    /// True if any output chunk failed base64 decoding (chunk skipped).
    pub output_decode_error: bool,
    /// Bounded terminal reason joined from the matching `ToolResult` fact.
    pub tool_reason: Option<String>,
    /// The matching `ToolResult` fact itself, kept WHOLE (973-tui-toolview):
    /// its preview is the output a non-streaming tool (`fs_read`,
    /// `fs_search`, …) produced, its reason is unshortened, and its typed
    /// data carries counts. The full-detail view reads it; nothing here is
    /// truncated beyond what the tool itself bounded.
    pub tool_result: Option<Box<haider_protocol::tool::BoundedResult>>,
    /// The block was produced during a voice turn — the agent header tags
    /// ` · ♪ speaking` (sim tui.js:3895-3897; demo-local voice surface).
    pub spoken: bool,
    /// Byte starts for logical lines in a large agent message. Built once
    /// while ingesting raw text so viewport layout can seek directly to a
    /// small line window without rescanning the whole message each frame.
    /// Empty for other item kinds and small messages.
    pub(crate) agent_line_starts: Vec<u32>,
}

impl ItemBlock {
    fn new(item_id: ItemId, item: TurnItem, streaming: bool) -> Self {
        let agent_line_starts = index_agent_lines(&item);
        Self {
            item_id,
            item,
            user_command: false,
            streaming,
            args_fragments: String::new(),
            output_tail: Vec::new(),
            output_truncated: false,
            output_decode_error: false,
            tool_reason: None,
            tool_result: None,
            spoken: false,
            agent_line_starts,
        }
    }

    fn new_spoken(item_id: ItemId, item: TurnItem, streaming: bool, spoken: bool) -> Self {
        let mut block = Self::new(item_id, item, streaming);
        block.spoken = spoken;
        block
    }

    /// The bounded output tail as text (command output is bytes by law;
    /// display is lossy UTF-8). Zero-copy when the tail is valid UTF-8
    /// (efficiency rider #6 — this runs per command block per dirty frame).
    #[must_use]
    pub fn output_text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.output_tail)
    }

    /// What a tool row shows as its output: the streamed tail when the tool
    /// streamed one, otherwise the joined result's payload (the preview
    /// without its truncation marker line). Command rows only ever stream.
    #[must_use]
    pub fn tool_output(&self) -> std::borrow::Cow<'_, str> {
        self.compact_output().text
    }

    /// What the FULL-DETAIL view shows as output (973-tui-toolview repair).
    ///
    /// The streamed tail is capped at [`OUTPUT_TAIL_MAX`]; the joined
    /// `ToolResult` is the tool's own authoritative payload. A complete
    /// (uncut) stream is shown as streamed. A stream the cap cut is replaced
    /// by the joined result whenever one exists, so the view shows the
    /// output from its FIRST byte instead of an 8 KiB tail. The returned
    /// [`OutputView`] says which source it is and what bounds it still
    /// carries, so the renderer never presents a bounded text as complete.
    #[must_use]
    pub fn detail_output(&self) -> OutputView<'_> {
        let result_payload = self
            .tool_result
            .as_ref()
            .map(|result| result.payload_text())
            .filter(|payload| !payload.is_empty());
        if let Some(payload) = result_payload
            && (self.output_tail.is_empty() || self.output_truncated)
        {
            let (text, limit_reached) = readable_payload(payload);
            return OutputView {
                text,
                tail_cut: false,
                stream_replaced: self.output_truncated,
                result_bound: self.result_bound(),
                limit_reached,
            };
        }
        OutputView {
            text: self.output_text(),
            tail_cut: self.output_truncated,
            stream_replaced: false,
            result_bound: None,
            limit_reached: false,
        }
    }

    /// What a COLLAPSED or inline-expanded row shows: the compact streamed
    /// tail while a tool streams, the joined result otherwise — with the
    /// same honesty facts as [`Self::detail_output`].
    #[must_use]
    pub fn compact_output(&self) -> OutputView<'_> {
        if self.output_tail.is_empty()
            && let Some(result) = &self.tool_result
        {
            let (text, limit_reached) = readable_payload(result.payload_text());
            return OutputView {
                text,
                tail_cut: false,
                stream_replaced: false,
                result_bound: self.result_bound(),
                limit_reached,
            };
        }
        OutputView {
            text: self.output_text(),
            tail_cut: self.output_truncated,
            stream_replaced: false,
            result_bound: None,
            limit_reached: false,
        }
    }

    /// The joined result's TYPED truncation, when it declared one. Carries
    /// byte counts and whether a continuation exists — never the digest or
    /// the artifact id (provenance the transcript has no reason to print).
    #[must_use]
    pub fn result_bound(&self) -> Option<ResultBound> {
        let result = self.tool_result.as_ref()?;
        let declared = result.truncation.as_ref().filter(|t| t.truncated);
        if !result.truncated && declared.is_none() {
            return None;
        }
        Some(ResultBound {
            shown_bytes: declared.map(|t| t.payload_bytes),
            original_bytes: declared.map(|t| t.original_bytes),
            pageable: result.cursor.is_some(),
            stored: result.artifact.is_some(),
        })
    }

    /// The spans the edit tool measured while applying this call
    /// (973-tui-toolview repair 4) — the ONLY source an edit's diff rows are
    /// numbered from. Empty for other tools and for journals written before
    /// the tools recorded them.
    #[must_use]
    pub fn edit_spans(&self) -> &[haider_protocol::tool::EditSpanV1] {
        self.tool_result
            .as_ref()
            .and_then(|result| {
                result
                    .effects
                    .iter()
                    .find(|effect| !effect.edit_spans.is_empty())
            })
            .map_or(&[], |effect| effect.edit_spans.as_slice())
    }

    /// The typed search match count, when the joined result carries one.
    #[must_use]
    pub fn search_matches(&self) -> Option<usize> {
        match self.tool_result.as_ref()?.data.as_ref()? {
            haider_protocol::tool::ToolResultData::FsSearch { matches, .. } => Some(matches.len()),
            _ => None,
        }
    }
}

/// A tool row's output as one surface shows it, with its honesty facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputView<'a> {
    pub text: std::borrow::Cow<'a, str>,
    /// The text is the streamed tail and the cap cut its front.
    pub tail_cut: bool,
    /// The streamed output was capped, so the view shows the joined result
    /// in its place.
    pub stream_replaced: bool,
    /// The shown text is a result the tool itself declared bounded.
    pub result_bound: Option<ResultBound>,
    /// The tool's own envelope says it stopped at its output limit.
    pub limit_reached: bool,
}

/// Payloads larger than this are shown raw rather than parsed.
const READABLE_PAYLOAD_MAX: usize = 4 * 1024 * 1024;

/// Keys of the daemon's EXECUTION envelope (`process_exec`, `ssh_shell`,
/// `test_run`, `!` commands): the output it carries plus provenance.
const EXECUTION_ENVELOPE_KEYS: &[&str] = &[
    "status",
    "effect_id",
    "exit_code",
    "signal",
    "output_bytes",
    "command_arg_digest",
    "transcript_digest",
    "workspace_revision",
    "subject_digest",
    "process_signal",
    "output",
    "output_adapter",
    "test_summary",
    "artifact",
    "capture",
    "limit_reached",
    "limits",
    "escalation_note",
    "context_savings_detail",
];

/// Keys of the daemon's WORKSPACE-MUTATION envelope (`fs_write`, `fs_edit`,
/// `fs_path` and their aliases): the tool's sentence plus provenance.
const MUTATION_ENVELOPE_KEYS: &[&str] = &[
    "result",
    "mutation_digest",
    "workspace_revision",
    "subject_digest",
    "workspace_mutation",
];

/// A tool result's human-readable text (973-tui-toolview).
///
/// The daemon wraps execution and workspace-mutation results in JSON
/// ENVELOPES (`{"output": "…", "command_arg_digest": …}` /
/// `{"result": "edited …", "mutation_digest": …}`). A payload is unwrapped
/// by its SHAPE — every key belongs to one envelope's schema and that
/// envelope's identifying keys are present — never by the tool's name, so
/// `fs_path` and `test_run` render their text too, while a file or API
/// response that merely has an `output` key is content and is shown
/// exactly as sent. The second value is the envelope's `limit_reached`.
fn readable_payload(payload: &str) -> (std::borrow::Cow<'_, str>, bool) {
    let raw = (std::borrow::Cow::Borrowed(payload), false);
    if !payload.trim_start().starts_with('{') || payload.len() > READABLE_PAYLOAD_MAX {
        return raw;
    }
    let Ok(serde_json::Value::Object(envelope)) =
        serde_json::from_str::<serde_json::Value>(payload)
    else {
        return raw;
    };
    let shaped = |schema: &[&str], text_key: &str, identifying: &[&str]| {
        envelope.keys().all(|key| schema.contains(&key.as_str()))
            && identifying.iter().all(|key| envelope.contains_key(*key))
            && envelope
                .get(text_key)
                .is_some_and(serde_json::Value::is_string)
    };
    let text_key = if shaped(
        EXECUTION_ENVELOPE_KEYS,
        "output",
        &["effect_id", "command_arg_digest", "transcript_digest"],
    ) {
        "output"
    } else if shaped(
        MUTATION_ENVELOPE_KEYS,
        "result",
        &["mutation_digest", "workspace_mutation"],
    ) {
        "result"
    } else {
        return raw;
    };
    let limit_reached = envelope
        .get("limit_reached")
        .is_some_and(|value| !value.is_null() && value != &serde_json::Value::Bool(false));
    match envelope.get(text_key).and_then(serde_json::Value::as_str) {
        Some(text) => (std::borrow::Cow::Owned(text.to_owned()), limit_reached),
        None => raw,
    }
}

/// A tool result's declared bound, as the transcript may show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResultBound {
    pub shown_bytes: Option<u64>,
    pub original_bytes: Option<u64>,
    /// The result carries a continuation cursor for paging the rest.
    pub pageable: bool,
    /// The full result is stored as an artifact.
    pub stored: bool,
}

impl ResultBound {
    /// One line naming the bound: counts when declared, and how the rest
    /// can be reached.
    #[must_use]
    pub fn note(&self) -> String {
        let mut note = match (self.shown_bytes, self.original_bytes) {
            (Some(shown), Some(total)) => format!(
                "⋯ result is bounded — {} of {} shown",
                human_bytes(shown),
                human_bytes(total)
            ),
            _ => "⋯ result is bounded by the tool — not the complete output".to_owned(),
        };
        if self.pageable {
            note.push_str(" · the rest is pageable (continuation cursor)");
        }
        if self.stored {
            note.push_str(" · full content kept as an artifact");
        }
        note
    }
}

fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

const LARGE_AGENT_MESSAGE_BYTES: usize = 64 * 1024;

fn index_agent_lines(item: &TurnItem) -> Vec<u32> {
    match item {
        TurnItem::AgentMessage { text } => index_agent_reply(text),
        _ => Vec::new(),
    }
}

fn append_agent_line_starts(
    starts: &mut Vec<u32>,
    previous_len: usize,
    delta: &haider_protocol::reply::ReplyText,
) {
    let mut base = previous_len;
    delta.visit_strs(|segment| {
        starts.extend(
            segment
                .bytes()
                .enumerate()
                .filter(|(_, byte)| *byte == b'\n')
                .filter_map(|(index, _)| u32::try_from(base + index + 1).ok()),
        );
        base = base.saturating_add(segment.len());
    });
}

pub(crate) fn index_agent_reply(text: &haider_protocol::reply::ReplyText) -> Vec<u32> {
    if text.len() <= LARGE_AGENT_MESSAGE_BYTES || text.len() > u32::MAX as usize {
        return Vec::new();
    }
    let mut starts = vec![0];
    let mut base = 0_usize;
    text.visit_strs(|segment| {
        starts.extend(
            segment
                .bytes()
                .enumerate()
                .filter(|(_, byte)| *byte == b'\n')
                .filter_map(|(index, _)| u32::try_from(base + index + 1).ok()),
        );
        base = base.saturating_add(segment.len());
    });
    starts
}
/// A hidden direct-user-shell provenance marker. Unknown, malformed, and
/// non-item extensions are not display authority.
#[must_use]
pub(crate) fn user_command_origin(
    payload: &EventPayload,
) -> Option<haider_protocol::item::UserCommandOriginV1> {
    let EventPayload::Item(ItemEvent::Completed { item, .. }) = payload else {
        return None;
    };
    haider_protocol::item::UserCommandOriginV1::from_extension_item(item)
}

#[derive(Debug, Clone)]
struct EffectToolOwner {
    item_id: ItemId,
    call_id: String,
}

#[derive(Debug)]
struct PendingEffectFailure {
    owners: Vec<EffectToolOwner>,
    error: String,
}

/// What one raw envelope did to the reducer (W3c3, report R11 cut 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawOutcome {
    /// Reduced (or deliberately invisible); the cursor advanced to this seq.
    Applied,
    /// `seq <= last_applied` — an at-least-once redelivery. Nothing moved.
    Duplicate,
    /// `seq > last_applied + 1`. Reduction STOPPED: nothing was applied and
    /// the cursor did not move. The caller must request a reattach after
    /// `after_seq` before any later envelope may mutate state.
    Gap { after_seq: u64 },
    /// The frame named a different session than the one it was routed to —
    /// rejected without touching anything (report R11 cut 2: "validates
    /// frame session ID").
    WrongSession,
}

/// Who owns an open menu, recorded at `MenuOpened` and consulted when its
/// `MenuAnswered`/`MenuClosed` arrives (report R11 cut 2). Without the map
/// a subagent's answer would land on the session's blocking card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuScopeOwner {
    Session,
    Agent(haider_protocol::ids::AgentId),
}

/// What [`SessionProjection::admit`] decided about one raw envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// In order and `render.ui` — the cursor advanced; apply the payload.
    Apply,
    /// In order but `render.ui == false` — the cursor advanced; the payload
    /// must NOT paint (§6.1).
    Skip,
    /// At-least-once redelivery; the cursor did not move.
    Duplicate,
    /// A hole in the stream; the cursor did not move and nothing may be
    /// applied until the caller reattaches after `after_seq`.
    Gap { after_seq: u64 },
}

/// The live todo plan pinned above the composer; unpins into the transcript
/// when every item completes (sim behavior).
#[derive(Debug, Clone, PartialEq)]
pub struct TodoPanel {
    pub item_id: ItemId,
    pub items: Vec<TodoItem>,
    pub pinned: bool,
}

impl TodoPanel {
    #[must_use]
    pub fn done_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.state == TodoState::Completed)
            .count()
    }

    /// The item currently marked processing, if any (collapsed-header line).
    #[must_use]
    pub fn current(&self) -> Option<&TodoItem> {
        self.items
            .iter()
            .find(|item| item.state == TodoState::Processing)
    }
}

fn item_reply_text(item: &TurnItem) -> Option<&haider_protocol::reply::ReplyText> {
    match item {
        TurnItem::AgentMessage { text } | TurnItem::IncompleteAgentMessage { text, .. } => {
            Some(text)
        }
        TurnItem::Reasoning { summary } => Some(summary),
        _ => None,
    }
}

fn item_reply_text_mut(item: &mut TurnItem) -> Option<&mut haider_protocol::reply::ReplyText> {
    match item {
        TurnItem::AgentMessage { text } | TurnItem::IncompleteAgentMessage { text, .. } => {
            Some(text)
        }
        TurnItem::Reasoning { summary } => Some(summary),
        _ => None,
    }
}

fn is_foldable_tool_item(item: &TurnItem) -> bool {
    matches!(
        item,
        TurnItem::ToolCall { .. } | TurnItem::CommandExecution { .. }
    )
}

#[derive(Debug)]
struct PendingMenu {
    menu: Menu,
    instance: u64,
}

/// Session display state, reduced from the envelope stream.
#[derive(Debug, Default)]
pub struct SessionProjection {
    /// The selected turn's explicit request policy, learned from its durable
    /// progress/checkpoint item. Cleared on the next turn opening.
    request_budget: Option<haider_protocol::request_budget::RequestBudgetV1>,
    /// Monotonic view-cache invalidation token. The durable/display reducer
    /// remains the authority; render caches only use this to avoid comparing
    /// an unchanged transcript on every animation frame.
    render_revision: u64,
    /// Bumped only when an existing transcript entry changes in place.
    /// Appends deliberately leave this alone, allowing the viewport cache to
    /// preserve measured prefix corrections without mistaking an edit+append
    /// batch for a pure append.
    entry_mutation_revision: u64,
    last_seq: Option<u64>,
    harness: Option<HarnessStatus>,
    run: Option<RunState>,
    /// F2e: whether THIS turn's failure already produced a visible error
    /// line (`RunFailed` or a client-observed rejection). An `Errored`
    /// state with no reported reason synthesizes one — a turn must never
    /// end in a silent ✗.
    run_failure_reported: bool,
    workspace_unavailable: Option<WorkspaceUnavailable>,
    interrupted: bool,
    entries: Vec<TranscriptEntry>,
    /// Ingest-time fast path for render's fold scan. Long transcripts that
    /// contain no tool rows can skip disclosure analysis entirely.
    has_tool_entries: bool,
    /// Entry ordinals for user prompts. This is raw-transcript metadata,
    /// maintained at ingest beside `entries`, so sticky-origin lookup never
    /// scans an arbitrarily large transcript on the frame path.
    user_entries: Vec<usize>,
    /// Live `computer` items that can move the owner's screen. The sacred
    /// control banner reads this ingest-time index in O(1); it must never
    /// scan transcript history on the frame path.
    screen_control_items: std::collections::HashSet<ItemId>,
    /// Session-scoped computer-use presence for the header chip: raised by
    /// the first `computer`/`mobile` screen action of the current run,
    /// refreshed by every later one, and retired at run end or after
    /// `CU_PRESENCE_IDLE_SECS` without one (mirroring the daemon's overlay).
    cu_presence: Option<CuPresenceActivity>,
    /// Unique append authorities for live assistant/reasoning rows. Completed
    /// transcript items retain only their shared reply range.
    reply_writers: std::collections::HashMap<ItemId, haider_protocol::reply::ReplyArenaWriter>,
    /// Item ids whose lifecycle has closed — a re-delivered `Completed` (or a
    /// stale `Started`) for one of these is idempotently ignored (replace
    /// semantics: one item, one block, ever).
    finished_items: std::collections::HashSet<ItemId>,
    /// Results may precede or follow their completed item during attach.
    pending_tool_results: std::collections::HashMap<String, haider_protocol::tool::BoundedResult>,
    /// Effect intents are emitted while their owning tool row is live. A
    /// provider may stream more than one call at once, so retain every live
    /// candidate until a call-id/item-id join and matching error disambiguate
    /// the owner.
    effect_tool_owners: std::collections::HashMap<EffectId, Vec<EffectToolOwner>>,
    /// A failed effect precedes the actor's matching `ToolResult`; defer its
    /// fallback row until the call-id join proves whether the inline row owns
    /// the same failure.
    pending_effect_failures: Vec<PendingEffectFailure>,
    /// Unresolved decisions in arrival order. A blocking question owns input
    /// ahead of a deferred approval, while the newest decision of equal
    /// priority is shown until it is resolved.
    menus: Vec<PendingMenu>,
    /// Answered locally and hidden at once, retained only until the daemon
    /// acknowledges so permission outcome notes still use the original row.
    retired_menus: std::collections::HashMap<haider_protocol::ids::MenuId, Menu>,
    pending_menus: std::collections::HashSet<haider_protocol::ids::MenuId>,
    menu_instance: u64,
    permission_instance: u64,
    /// Menu-id → opening scope (report R11 cut 2). Stream-scoped: hydration
    /// starts it empty, and a menu with no recorded opening falls back to
    /// the pre-W3c3 broadcast.
    menu_owner: std::collections::HashMap<haider_protocol::ids::MenuId, MenuScopeOwner>,
    /// The active computer OS-permission grant card (additive
    /// `permission_grant_needed` event). It enriches the paired blocking
    /// `computer-os-permission` menu with the Open Settings / Restart actions
    /// and the native-prompt explanation; cleared by `permission_grant_resolved`.
    permission_card: Option<haider_protocol::permission::PermissionGrantNeeded>,
    todos: Option<TodoPanel>,
    usage: Option<Usage>,
    /// W-G: assistant OUTPUT text characters streamed this turn — the honest
    /// fallback source for the throughput row when the provider reports no
    /// incremental usage. A cheap monotonic counter (bumped on each text
    /// delta), reset at each new turn's start; approximate tokens are derived
    /// as `chars / 4`.
    streamed_output_chars: u64,
    /// escretract (v0.0.970): has THIS run's first semantic response boundary
    /// been observed? The daemon commits `response_started` as a
    /// `render.ui == false` fact and arbitrates retraction against it in the
    /// session writer, so this is the same authority the daemon uses — not a
    /// guess from rendered rows. It gates Esc's meaning (retract vs plain
    /// cancel); the typed `too_late` reply remains the correctness backstop
    /// for the genuine race, because this flag can only be as fresh as the
    /// last envelope this client received.
    response_started: bool,
    /// tpsfix (v0.0.970): a monotone TURN counter, bumped on every genuine turn
    /// opening (idle/none → non-terminal). It is the identity the throughput
    /// estimator resets on, and the gate that stops a usage frame committed by
    /// an EARLIER turn from being read as this turn's total — the root cause of
    /// the `0 tps` → `5000 tps` flap, because `Usage::output` is cumulative
    /// within a run and the projection keeps the last frame after the run ends.
    turn_epoch: u64,
    /// The turn epoch at which the retained `usage` frame was committed.
    usage_turn: Option<u64>,
    /// Latest durable context-occupancy snapshot (W7b), consumed from the
    /// journal's `context_footprint_v1` extension items — never a
    /// transcript row (one arrives per provider round).
    latest_footprint: Option<haider_protocol::context::ContextFootprint>,
    /// Current selection's resolved denominator supplied by the owning
    /// session before an event is reduced. `None` yields a count-free note.
    compaction_note_window: Option<u64>,
    /// B2b-m3: the durable node → display-entry association, in commit
    /// order — `(entry index, node id)`. Recorded when a `NodeCommitted`
    /// applies (see [`Self::record_node_anchor`]); the `/tree` rows and the
    /// render-resolved jump both look identities up here, never through
    /// text matching. Stream-scoped like the cursor: `hydrate` starts it
    /// empty (the demo store persists no nodes).
    node_entries: Vec<(usize, NodeId)>,
    /// A voice turn is live: blocks started now render ` · ♪ speaking`
    /// (demo-local — set by the driver's Voice beats, never an envelope).
    voice_live: bool,
    /// Per-projection counter minting unique ids for SEEDED rows, so two
    /// sample sessions replayed in a row never collide on a closed item id.
    seed_seq: u64,
    /// M2b: the highest graph attempt-epoch seen so far. A new epoch — the
    /// declared START node reopening graph-wide at a higher attempt — is the
    /// retry-note trigger, generalized from the M1 `node == BUILD` name check.
    /// Reset to 0 on every `GraphPinned` (a fresh instance, incl. a switch).
    graph_epoch: u32,
    // Honesty counters — surfaced, never fatal.
    gap_seen: bool,
    orphan_deltas: u64,
    unknown_payloads: u64,
    duplicate_items: u64,
}

#[derive(Debug, Clone, Copy)]
struct CuPresenceActivity {
    surface: CuPresenceSurface,
    received_at: std::time::Instant,
    event_age: std::time::Duration,
    event_at_ms: Option<u64>,
}

impl CuPresenceActivity {
    fn age_at(self, now: std::time::Instant) -> std::time::Duration {
        self.event_age
            .saturating_add(now.saturating_duration_since(self.received_at))
    }

    fn is_at_least_as_recent_as(self, previous: Self) -> bool {
        match (self.event_at_ms, previous.event_at_ms) {
            (Some(current), Some(previous)) => current >= previous,
            _ => self.event_age <= previous.age_at(self.received_at),
        }
    }
}

// Compatibility name for existing TUI consumers; the type is shared.
pub use haider_protocol::presence::PresenceSurface as CuPresenceSurface;

/// The presence surface a tool call operates, if any. Every `computer`
/// action counts (the daemon overlay appears for observation too); SMS reads
/// and app listing do not operate the phone's screen.
fn cu_presence_surface(item: &TurnItem) -> Option<CuPresenceSurface> {
    let TurnItem::ToolCall { name, args, .. } = item else {
        return None;
    };
    match name.as_str() {
        "computer" => Some(CuPresenceSurface::Screen),
        "mobile" => (!matches!(
            args.get("action").and_then(|value| value.as_str()),
            Some("sms_read") | Some("list_apps") | None
        ))
        .then_some(CuPresenceSurface::Phone),
        _ => None,
    }
}

fn is_screen_control_item(item: &TurnItem) -> bool {
    let TurnItem::ToolCall {
        name, status, args, ..
    } = item
    else {
        return false;
    };
    name == "computer"
        && matches!(
            status,
            haider_protocol::item::ToolStatus::InProgress
                | haider_protocol::item::ToolStatus::Pending
        )
        // Observation (screenshot / cursor_position) is not control.
        && !matches!(
            args.get("action").and_then(|value| value.as_str()),
            Some("screenshot") | Some("cursor_position") | None
        )
}

impl SessionProjection {
    pub(crate) fn limit_wait_reason(&self) -> Option<&WaitReason> {
        match self.run.as_ref()? {
            RunState::Waiting {
                reason: reason @ WaitReason::UsageLimit { .. },
            } => Some(reason),
            _ => None,
        }
    }
    /// The active or most recently completed turn's explicitly pinned cap.
    #[must_use]
    pub fn request_budget(&self) -> Option<haider_protocol::request_budget::RequestBudgetV1> {
        self.request_budget
    }

    /// Apply hidden provenance to an already-visible command block. The
    /// marker is committed after the started item, so no pending side table
    /// is needed; a missing target fails closed as model-origin display.
    #[must_use]
    pub fn mark_user_command(
        &mut self,
        origin: &haider_protocol::item::UserCommandOriginV1,
    ) -> bool {
        let Some(block) = self.entries.iter_mut().find_map(|entry| match entry {
            TranscriptEntry::Item(block) if block.item_id == origin.command_item_id => Some(block),
            _ => None,
        }) else {
            return false;
        };
        if !matches!(
            &block.item,
            TurnItem::CommandExecution { call_id, .. } if call_id == &origin.call_id
        ) {
            return false;
        }
        let changed = !block.user_command;
        block.user_command = true;
        if changed {
            self.render_revision = self.render_revision.wrapping_add(1);
            self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
        }
        true
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild a projection from persisted display state (the demo store's
    /// load — see `crate::demo_store`). Only what the sim persists comes
    /// back: transcript rows, the open menu, the todo panel, the usage
    /// meter and the idle(i) marker. Everything stream-scoped starts
    /// fresh — `run`/`harness` are `None` (every session loads IDLE, sim
    /// load §6), `voice_live` is off, and the idempotency bookkeeping
    /// (`finished_items`, seq accounting) is empty: no in-flight delivery
    /// survives a restart, and a NEW turn's ids must never be swallowed as
    /// duplicates of rows restored from disk.
    #[must_use]
    pub fn hydrate(
        entries: Vec<TranscriptEntry>,
        menu: Option<Menu>,
        todos: Option<TodoPanel>,
        usage: Option<Usage>,
        interrupted: bool,
    ) -> Self {
        let user_entries = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry, TranscriptEntry::User { .. }).then_some(index)
            })
            .collect();
        let screen_control_items = entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Item(block) if is_screen_control_item(&block.item) => {
                    Some(block.item_id.clone())
                }
                _ => None,
            })
            .collect();
        let has_tool_entries = entries.iter().any(|entry| {
            matches!(entry, TranscriptEntry::Item(block) if is_foldable_tool_item(&block.item))
        });
        Self {
            entries,
            user_entries,
            screen_control_items,
            has_tool_entries,
            pending_menus: menu.iter().map(|menu| menu.id.clone()).collect(),
            menus: menu
                .into_iter()
                .map(|menu| PendingMenu { menu, instance: 0 })
                .collect(),
            todos,
            usage,
            interrupted,
            ..Self::default()
        }
    }

    /// Consume one raw envelope in stream order — the SOLE cursor authority
    /// (W3c3, report R11 cut 2).
    ///
    /// STRICT gap law: `seq > last_applied + 1` applies NOTHING and leaves
    /// the cursor where it was, so the caller can reattach after the last
    /// FULLY APPLIED sequence before any later envelope mutates state. The
    /// pre-W3c3 reducer recorded the gap and kept going, which silently
    /// projected a hole in history; the store is the lag buffer (R9), so
    /// papering over a gap is never the client's job.
    ///
    /// Duplicate seqs are skipped (delivery is at-least-once). Unknown
    /// tagged payloads are ignored (forward-compat law). Envelopes
    /// marked `render.ui == false` advance the cursor but never mutate
    /// display state (§6.1: three surfaces, never conflated).
    pub fn apply_raw(&mut self, envelope: &RawEnvelope) -> RawOutcome {
        match self.admit(envelope) {
            Admission::Apply => {
                self.apply_payload_json_at(&envelope.payload, Some(envelope.committed_at_ms));
                RawOutcome::Applied
            }
            Admission::Skip => RawOutcome::Applied,
            Admission::Duplicate => RawOutcome::Duplicate,
            Admission::Gap { after_seq } => RawOutcome::Gap { after_seq },
        }
    }

    /// The cursor gate ALONE — the strict half of [`Self::apply_raw`],
    /// separated so a router can decide WHERE the payload lands (a session's
    /// own projection, or a subagent chip's transcript) while the cursor
    /// stays single-authority here. The cursor advances on `Apply`/`Skip`
    /// and never on `Duplicate`/`Gap`.
    pub fn admit(&mut self, envelope: &RawEnvelope) -> Admission {
        if let Some(last) = self.last_seq {
            if envelope.seq <= last {
                return Admission::Duplicate;
            }
            if envelope.seq != last + 1 {
                self.gap_seen = true;
                return Admission::Gap { after_seq: last };
            }
        }
        self.last_seq = Some(envelope.seq);
        if envelope.render.ui {
            Admission::Apply
        } else {
            Admission::Skip
        }
    }

    /// Decode one admitted payload into this projection; an undecodable kind
    /// is counted, never fatal (forward-compat law).
    pub fn apply_payload_json(&mut self, payload: &serde_json::Value) {
        self.apply_payload_json_at(payload, None);
    }

    fn apply_payload_json_at(&mut self, payload: &serde_json::Value, at_ms: Option<u64>) {
        if self.apply_prompt_retraction(payload) {
            return;
        }
        if let Some(payload) = WorkspaceEventPayload::from_payload_value(payload) {
            self.apply_workspace_event(&payload);
            return;
        }
        match serde_json::from_value::<EventPayload>(payload.clone()) {
            Ok(payload) => match at_ms {
                Some(at_ms) => self.apply_at(&payload, at_ms),
                None => self.apply(&payload),
            },
            Err(_)
                if payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|tag| tag.trim().is_empty()) =>
            {
                self.unknown_payloads += 1
            }
            Err(_) => {}
        }
    }

    /// Remove the exact committed prompt's display row. The node identity is
    /// durable; equal text in another turn must never hide the wrong prompt.
    pub fn apply_prompt_retraction(&mut self, payload: &serde_json::Value) -> bool {
        if payload.get("type").and_then(serde_json::Value::as_str) != Some("prompt_retracted") {
            return false;
        }
        let Some(node) = payload
            .get("prompt_node_id")
            .and_then(serde_json::Value::as_str)
        else {
            return false;
        };
        let Some(index) = self.entry_of_node(&NodeId::new(node)) else {
            return true;
        };
        if !matches!(self.entries.get(index), Some(TranscriptEntry::User { .. })) {
            return true;
        }
        self.entries.remove(index);
        self.user_entries.retain(|entry| *entry != index);
        for entry in &mut self.user_entries {
            if *entry > index {
                *entry -= 1;
            }
        }
        self.node_entries.retain(|(entry, _)| *entry != index);
        for (entry, _) in &mut self.node_entries {
            if *entry > index {
                *entry -= 1;
            }
        }
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
        true
    }

    /// Count malformed raw structure. Opaque tagged payloads, including
    /// additive families and new nested variants, never increment this.
    pub fn count_unknown_payload(&mut self) {
        self.unknown_payloads += 1;
    }

    pub fn apply_workspace_event(&mut self, payload: &WorkspaceEventPayload) {
        match payload {
            WorkspaceEventPayload::WorkspaceUnavailable(unavailable) => {
                self.workspace_unavailable = Some(unavailable.clone());
            }
            WorkspaceEventPayload::WorkspaceSelected(_) => {
                self.workspace_unavailable = None;
            }
        }
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Workspace {
            event: payload.clone(),
        });
    }

    #[must_use]
    pub fn workspace_unavailable(&self) -> Option<&WorkspaceUnavailable> {
        self.workspace_unavailable.as_ref()
    }

    /// Record which scope opened a menu (report R11 cut 2).
    pub fn note_menu_owner(&mut self, menu: haider_protocol::ids::MenuId, owner: MenuScopeOwner) {
        self.menu_owner.insert(menu, owner);
    }

    /// The recorded opening scope of a menu, if this stream carried it.
    #[must_use]
    pub fn menu_owner(&self, menu: &haider_protocol::ids::MenuId) -> Option<&MenuScopeOwner> {
        self.menu_owner.get(menu)
    }

    pub fn forget_menu_owner(&mut self, menu: &haider_protocol::ids::MenuId) {
        self.menu_owner.remove(menu);
    }

    /// The greatest FULLY APPLIED sequence — the only reattach cursor there
    /// is (R9's cursor law: server telemetry like `last_queued_seq` is never
    /// resume authority). `None` before the first envelope.
    #[must_use]
    pub const fn last_applied(&self) -> Option<u64> {
        self.last_seq
    }

    /// Seed the cursor at attach time so the FIRST delivered envelope is
    /// gap-checked too: a client that attached `after_seq = N` and receives
    /// `N + 3` has lost `N+1..=N+2` and must reattach, not paint.
    pub fn set_last_applied(&mut self, after_seq: u64) {
        self.last_seq = Some(after_seq);
    }

    /// Consume one typed payload (used by tests and the mock client).
    pub fn apply(&mut self, payload: &EventPayload) {
        self.apply_timed(
            payload,
            std::time::Instant::now(),
            std::time::Duration::ZERO,
            None,
        );
    }

    /// Apply a committed event using its age, including delayed delivery and replay.
    pub fn apply_at(&mut self, payload: &EventPayload, committed_at_ms: u64) {
        let now = std::time::Instant::now();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let event_at_ms = committed_at_ms.min(u64::try_from(wall.as_millis()).unwrap_or(u64::MAX));
        let age = wall.saturating_sub(std::time::Duration::from_millis(event_at_ms));
        // Keep age separately so monotonic-clock subtraction cannot turn
        // an old event into a fresh one near system startup. Clamp future
        // stamps to the current millisecond so they cannot outrank later
        // valid events. Equal stamps preserve admitted event order.
        self.apply_timed(payload, now, age, Some(event_at_ms));
    }

    fn apply_timed(
        &mut self,
        payload: &EventPayload,
        received_at: std::time::Instant,
        event_age: std::time::Duration,
        event_at_ms: Option<u64>,
    ) {
        self.render_revision = self.render_revision.wrapping_add(1);
        match payload {
            // 954 queue deltas: consumed by the composer's queue panel
            // (next workstream); until it lands the projection observes
            // and deliberately holds no state — an explicit arm so the
            // exhaustive match forces the panel author (me) to wire it.
            EventPayload::QueueChanged(_) => {}
            EventPayload::HarnessStatus(status) => self.harness = Some(status.clone()),
            EventPayload::SessionState(state) => {
                if let haider_protocol::state::SessionState::Idle { interrupted } = state {
                    self.interrupted = *interrupted;
                }
            }
            EventPayload::RunState(run) => {
                if run.is_terminal() {
                    self.cu_presence = None;
                    self.flush_pending_effect_failures();
                    self.effect_tool_owners.clear();
                    // The OS-permission grant card is TURN-SCOPED: it exists
                    // to enrich a blocking menu that parks the current turn
                    // ("grant it, then Retry — it resumes automatically").
                    // Its only other exit is a matching
                    // `permission_grant_resolved`, which a CANCELLED turn
                    // never produces — so without this the card outlived its
                    // turn and sat over an idle session offering a Retry that
                    // had nothing left to resume.
                    self.permission_card = None;
                }
                // W-G: a genuine turn OPENING (idle/none → non-terminal) resets
                // the streamed-output char tally so the throughput fallback
                // starts each turn from zero — a mid-turn RunState update
                // (Streaming → RunningTool → Streaming) must NOT reset it.
                let was_idle = self.run.as_ref().is_none_or(RunState::is_terminal);
                if was_idle && !run.is_terminal() {
                    self.request_budget = None;
                    self.streamed_output_chars = 0;
                    // escretract: the SAME opening edge closes the previous
                    // turn's retraction window. The boundary is per-run daemon
                    // truth, so every new run starts with it unseen — without
                    // this reset an earlier turn's response would make every
                    // later Esc a plain cancel forever.
                    self.response_started = false;
                    // Availability is re-probed by the daemon for every new
                    // turn. Drop a prior run's notice at the opening edge; if
                    // the root is still unavailable, this run's durable fact
                    // immediately reinstates it.
                    self.workspace_unavailable = None;
                    // tpsfix: the same opening starts a new throughput turn.
                    self.turn_epoch = self.turn_epoch.saturating_add(1);
                }
                if matches!(run, RunState::Cancelled) {
                    self.interrupted = true;
                } else if !run.is_terminal() {
                    // A new or progressing turn clears the idle(i) marker —
                    // and re-arms the F2e unpaired-error synthesizer.
                    self.interrupted = false;
                    self.run_failure_reported = false;
                }
                // F2e: an `Errored` turn with NO paired `RunFailed` reason
                // still gets a visible line — the pre-W5g-6 owner bug
                // (badge-only ✗) must stay dead even when the daemon
                // serves no public reason.
                if matches!(run, RunState::Errored) && !self.run_failure_reported {
                    self.run_failure_reported = true;
                    self.entries.push(TranscriptEntry::Error {
                        text: "errored — the daemon reported no public reason".to_owned(),
                        presentation: None,
                    });
                }
                self.run = Some(run.clone());
            }
            EventPayload::IdleDecayed => self.interrupted = false,
            EventPayload::MenuOpened(menu) => {
                self.pending_menus.insert(menu.id.clone());
                self.menu_instance = self.menu_instance.wrapping_add(1);
                self.menus.retain(|open| open.menu.id != menu.id);
                self.retired_menus.remove(&menu.id);
                self.menus.push(PendingMenu {
                    menu: menu.clone(),
                    instance: self.menu_instance,
                });
            }
            EventPayload::MenuAnswered(answer) => {
                self.pending_menus.remove(&answer.menu);
                if let Some(menu) = self
                    .menus
                    .iter()
                    .find(|pending| pending.menu.id == answer.menu)
                    .map(|pending| &pending.menu)
                    .or_else(|| self.retired_menus.get(&answer.menu))
                {
                    if matches!(
                        menu.kind,
                        haider_protocol::menu::MenuKind::Permission { .. }
                    ) {
                        let option = answer
                            .option_key
                            .as_ref()
                            .and_then(|key| menu.options.iter().find(|option| &option.key == key))
                            .or_else(|| menu.options.get(answer.option_index as usize));
                        if let Some(option) = option
                            && let Some(decision) = option.decision
                        {
                            let result = match decision {
                                haider_protocol::menu::DecisionKind::AllowOnce => "allowed once",
                                haider_protocol::menu::DecisionKind::AllowAlways => {
                                    "allowed for this session"
                                }
                                haider_protocol::menu::DecisionKind::RejectOnce => "rejected",
                                haider_protocol::menu::DecisionKind::RejectAlways => {
                                    "always rejected"
                                }
                            };
                            self.entries.push(TranscriptEntry::Note {
                                text: format!("permission {result} · {}", menu.title),
                                selection_notice_epoch: None,
                            });
                        }
                    }
                    self.menus.retain(|pending| pending.menu.id != answer.menu);
                    self.retired_menus.remove(&answer.menu);
                    self.menu_owner.remove(&answer.menu);
                }
            }
            EventPayload::MenuClosed { menu, .. } => {
                self.menus.retain(|open| open.menu.id != *menu);
                self.retired_menus.remove(menu);
                self.menu_owner.remove(menu);
                self.pending_menus.remove(menu);
            }
            EventPayload::UserMessage {
                text, attachments, ..
            } => {
                self.user_entries.push(self.entries.len());
                self.entries.push(TranscriptEntry::User {
                    text: text.clone(),
                    attachments: attachments.len(),
                    voice: false,
                    from_main: false,
                });
            }
            EventPayload::PeerMessage(message) => self.push_peer_message(
                message.msg_id.clone(),
                message.from.address(),
                message.from.display_identity(),
                peer_kind_label(message.from.kind).to_owned(),
                message.message.to_owned_string(),
            ),
            EventPayload::Item(event) => {
                self.apply_item(event, received_at, event_age, event_at_ms)
            }
            EventPayload::ToolResult { call_id, result } => self.apply_tool_result(call_id, result),
            EventPayload::Usage(usage) => {
                self.usage = Some(usage.clone());
                // tpsfix: stamp the frame with the turn that produced it.
                self.usage_turn = Some(self.turn_epoch);
            }
            // The failed run's PUBLIC reason joins the transcript (W5g-6):
            // the envelope always carried it; only the badge ever showed.
            EventPayload::RunFailed {
                code,
                message,
                presentation,
                ..
            } => {
                self.run_failure_reported = true;
                self.entries.push(TranscriptEntry::Error {
                    text: presentation.as_ref().map_or_else(
                        || format!("{} — {message}", code.as_str()),
                        format_error_presentation,
                    ),
                    presentation: presentation.clone(),
                });
            }
            EventPayload::ClientDiagnostic { code, .. } => {
                // Connection diagnoses cannot be restored from durable
                // session history (including false reports from old clients).
                self.push_note(format!(
                    "· historical client diagnostic: {code} (previous connection)"
                ));
            }
            // B2b-m3: a committed node ANCHORS its display entry — never a
            // transcript row of its own (the sim's tree reads entries; the
            // node is the durable identity riding beside them).
            EventPayload::NodeCommitted(node) => self.record_node_anchor(node),
            // F2e error-visibility sweep: every turn-level failure the
            // wire can carry surfaces as a VISIBLE session-view line with
            // its public reason — never a silent IDLE.
            EventPayload::Effect(haider_protocol::effect::EffectPhase::Intent(intent)) => {
                let owners = self.live_tool_owners();
                if !owners.is_empty() {
                    self.effect_tool_owners
                        .insert(intent.effect.clone(), owners);
                }
            }
            EventPayload::Effect(haider_protocol::effect::EffectPhase::Outcome {
                effect,
                outcome,
                ..
            }) => {
                use haider_protocol::effect::EffectOutcome;
                let owner = self.effect_tool_owners.remove(effect);
                match outcome {
                    EffectOutcome::Failed { error } => {
                        if let Some(owners) = owner {
                            if !self.effect_failure_is_inline(&owners, error) {
                                self.pending_effect_failures.push(PendingEffectFailure {
                                    owners,
                                    error: error.clone(),
                                });
                            }
                        } else {
                            self.push_effect_failure(error);
                        }
                    }
                    EffectOutcome::CancelledEscalated { note } => {
                        self.entries.push(TranscriptEntry::Error {
                            text: format!("effect cancel escalated — {note}"),
                            presentation: None,
                        });
                    }
                    EffectOutcome::Unknown => {
                        self.entries.push(TranscriptEntry::Error {
                            text: "effect outcome unknown — crash window; reconcile via the recovery menu"
                                .to_owned(),
                            presentation: None,
                        });
                    }
                    EffectOutcome::Ok | EffectOutcome::Cancelled => {}
                }
            }
            EventPayload::GateReport(report) => {
                use haider_protocol::verify::VerifyVerdict;
                let new_errors = report.new_errors.len();
                match &report.verdict {
                    VerifyVerdict::ErroredWithReport => {
                        self.entries.push(TranscriptEntry::Error {
                            text: format!(
                                "verify errored — cycle cap exhausted · {new_errors} new error(s)"
                            ),
                            presentation: None,
                        });
                    }
                    VerifyVerdict::FailedEnv { item } => {
                        self.entries.push(TranscriptEntry::Error {
                            text: format!("verify failed-env — {item}"),
                            presentation: None,
                        });
                    }
                    VerifyVerdict::Incomplete { reason } => {
                        self.entries.push(TranscriptEntry::Error {
                            text: format!("verify incomplete — {reason}"),
                            presentation: None,
                        });
                    }
                    VerifyVerdict::AcknowledgedRed => {
                        self.entries.push(TranscriptEntry::Error {
                            text: format!(
                                "verify acknowledged-red — {new_errors} new error(s) cited out of scope"
                            ),
                            presentation: None,
                        });
                    }
                    _ => {}
                }
            }
            // §4.4: a rotation surfaces like a model change — a visible
            // note naming the new account and the public cause.
            EventPayload::Rotation(rotation) => {
                use haider_protocol::credential::RotationCause;
                let cause = match rotation.cause {
                    RotationCause::RateLimit => "rate limit",
                    RotationCause::Error => "provider error",
                    RotationCause::Manual => "manual",
                };
                self.push_note(format!(
                    "account rotated → {} ({} · {cause})",
                    rotation.to.as_str(),
                    rotation.provider
                ));
            }
            EventPayload::LockdownRefused(refusal) => {
                self.entries.push(TranscriptEntry::Refusal {
                    provider: refusal.provider.clone(),
                    tool: refusal.tool.clone(),
                    reason: refusal.reason.clone(),
                });
            }
            EventPayload::LockdownQuota(_) => {}
            EventPayload::ProviderTrustChanged(change) => self.push_note(format!(
                "provider trust changed · {} → {}",
                change.provider, change.trust
            )),
            EventPayload::ProviderAuthChanged(change) => self.push_note(format!(
                "provider auth changed · {} → {}",
                change.provider, change.auth_requirement
            )),
            // Consumed by later waves (effects timeline, subagent tree,
            // accounts). The projection stays tolerant of them now.
            EventPayload::Effect(_)
            | EventPayload::AgentSpawned(_)
            | EventPayload::AgentReport(_)
            | EventPayload::AgentChipState { .. } => {}
            // Convergence Graph M1: the live strip and status view render the
            // daemon's reduction; the transcript keeps quiet `·` note rows so
            // the durable convergence story reads in scrollback too. State
            // changes only — forward advancement and first-attempt opens are
            // the strip's job, so we skip them here to keep scrollback calm.
            EventPayload::GraphPinned(pinned) => {
                // A fresh instance (initial pin or a switch): reset the epoch
                // watermark so the new graph's first retry notes correctly.
                self.graph_epoch = 0;
                self.push_note(format!(
                    "⚑ {} pinned · {}",
                    pinned.template,
                    graph_digest_short(&pinned.digest)
                ));
            }
            EventPayload::GraphAttemptOpened(opened) => {
                // M2b: the START node opens first at each new epoch, so the
                // first attempt above the watermark is the graph-wide retry.
                // Note it once (never on the first epoch); downstream opens at
                // the same epoch stay quiet.
                if opened.attempt > self.graph_epoch {
                    self.graph_epoch = opened.attempt;
                    if opened.attempt > 1 {
                        self.push_note(format!(
                            "{} attempt {} — earlier greens are stale",
                            opened.node.label(),
                            opened.attempt,
                        ));
                    }
                }
            }
            EventPayload::EvidenceRecorded(evidence) => {
                use haider_protocol::graph::EvidenceVerdict;
                let verdict = match evidence.verdict {
                    EvidenceVerdict::Green => "green",
                    EvidenceVerdict::Red => "red",
                };
                self.push_note(format!(
                    "evidence · {} {verdict} — {}",
                    evidence.node.label(),
                    graph_detail_fragment(&evidence.detail)
                ));
            }
            EventPayload::GraphGateSatisfied(satisfied) => {
                self.push_note(format!("{} gate satisfied", satisfied.node.label()));
            }
            EventPayload::GraphBlocked(blocked) => {
                self.push_note(format!(
                    "ship-loop blocked — {} at {}",
                    graph_block_reason(blocked.reason),
                    blocked.node.label()
                ));
            }
            EventPayload::GraphCompleted(_) => {
                self.push_note("✓ ship-loop complete · every gate satisfied".to_owned());
            }
            EventPayload::GraphAbandoned(abandoned) => {
                self.push_note(format!(
                    "ship-loop abandoned — {}",
                    graph_detail_fragment(&abandoned.why)
                ));
            }
            EventPayload::GraphAdvanced(_) => {}
            // M2a: a daemon-observed process signal is evidence PLUMBING — the
            // durable exit/arg/transcript provenance that a DaemonVerified slot
            // references. The convergence story surfaces through the
            // `EvidenceRecorded` note it backs (and the inspect screen), so the
            // transcript stays quiet here, like `GraphAdvanced`.
            EventPayload::ProcessSignalRecorded(_) => {}
            // M2b: a node became ready (its deps are satisfied) in the
            // dependency-driven engine — forward position is the strip's job,
            // so the transcript stays quiet, like `GraphAdvanced`.
            EventPayload::GraphNodeReadied(_) => {}
            // M2b: the pinned workflow was replaced by a mid-run switch. A new
            // `GraphPinned` note follows; this records the supersession itself.
            EventPayload::GraphSuperseded(_) => {
                self.push_note(
                    "⇄ workflow switched — the previous graph was superseded".to_owned(),
                );
            }
            // M2c: a final answer was DEFERRED because the active graph still
            // has unmet obligations. The guardrail never silently drops — the
            // model keeps working or explicitly abandons via the menu.
            EventPayload::GraphFinalizationDeferred(deferred) => {
                let count = deferred.unmet_nodes.len();
                let names = deferred
                    .unmet_nodes
                    .iter()
                    .take(3)
                    .map(haider_protocol::graph::GraphNodeName::label)
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = count.saturating_sub(3);
                let more = if more > 0 {
                    format!(" +{more}")
                } else {
                    String::new()
                };
                self.push_note(format!(
                    "⚠ finalize deferred — {count} unmet ({names}{more}) · keep working or abandon the graph"
                ));
            }
            // M2d: a per-todo workflow run-set opened over the current plan —
            // one aggregate note; the strip/status view carries completed/K.
            EventPayload::GraphRunSetOpened(opened) => {
                self.push_note(format!(
                    "⚑ run-set opened — {} todo workflow(s)",
                    opened.required_children
                ));
            }
            // M2d: one child graph bound to a todo — quiet (the run-set note +
            // the aggregate render carry the story), like `GraphNodeReadied`.
            EventPayload::TodoGraphAttached(_) => {}
            // M2e: a subagent was granted its own workflow (SPARSE by design —
            // the decision gate defaults to a bare attempt), worth one note.
            EventPayload::ChildGraphAttached(_) => {
                self.push_note("⚑ subagent workflow attached".to_owned());
            }
            // M2e: child-template cache bookkeeping (observation → promotion) is
            // internal — quiet until a render surfaces the reusable badge.
            EventPayload::ChildTemplateObserved(_) | EventPayload::ChildTemplatePromoted(_) => {}
            // Checkpoint facts power the explicit /checkpoints surface; raw
            // replay must not fabricate an extra transcript row for them.
            EventPayload::CheckpointRecorded(_) => {}
            // Sender delivery bookkeeping is exposed by peer status; replay
            // must not turn it into another transcript message.
            EventPayload::PeerOutbox(_) => {}
            EventPayload::PeerDelivery(receipt) => self.apply_peer_receipt(receipt),
            // The following lifecycle events are represented by their paired
            // RunState transitions in this projection.
            EventPayload::RunParked(_) | EventPayload::RunResumed(_) => {}
        }
    }

    fn live_tool_owners(&self) -> Vec<EffectToolOwner> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Item(block) if block.streaming => match &block.item {
                    TurnItem::ToolCall { call_id, .. } => Some(EffectToolOwner {
                        item_id: block.item_id.clone(),
                        call_id: call_id.clone(),
                    }),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn effect_failure_is_inline(&mut self, owners: &[EffectToolOwner], error: &str) -> bool {
        let mut mutated = false;
        let inline = self.entries.iter_mut().any(|entry| {
            let TranscriptEntry::Item(block) = entry else {
                return false;
            };
            let TurnItem::ToolCall {
                call_id, status, ..
            } = &block.item
            else {
                return false;
            };
            if !owners
                .iter()
                .any(|owner| owner.item_id == block.item_id && owner.call_id == *call_id)
                || !tool_status_carries_effect_failure(*status)
            {
                return false;
            }
            if let Some(reason) = &block.tool_reason {
                return reason.contains(&bounded_effect_error(error));
            }
            if block.streaming {
                return false;
            }
            block.tool_reason = Some(bounded_effect_error(error));
            mutated = true;
            true
        });
        if mutated {
            self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
        }
        inline
    }

    fn push_effect_failure(&mut self, error: &str) {
        self.entries.push(TranscriptEntry::Error {
            text: format!("effect failed — {error}"),
            presentation: None,
        });
    }

    fn flush_pending_effect_failures(&mut self) {
        let failures = std::mem::take(&mut self.pending_effect_failures);
        for failure in failures {
            self.push_effect_failure(&failure.error);
        }
    }

    /// Removes one settled row from every remaining pending failure's
    /// candidate list: a row that already resolved one effect cannot own
    /// another, so a later-settling row — not this one — resolves the rest.
    fn retire_effect_owner_row(
        failures: &mut [PendingEffectFailure],
        item_id: &ItemId,
        call_id: &str,
    ) {
        for failure in failures {
            failure
                .owners
                .retain(|owner| !(owner.item_id == *item_id && owner.call_id == call_id));
        }
    }

    fn settle_effect_failures_for_result(
        &mut self,
        item_id: &ItemId,
        call_id: &str,
        result: &haider_protocol::tool::BoundedResult,
    ) {
        // Core dispatches provider tool calls serially at ToolCallEnd, so one
        // settling result resolves AT MOST ONE pending effect failure. A
        // matching error text is the strongest join evidence and wins over
        // arrival order; otherwise the documented first-settling candidate
        // law picks the oldest candidate. Either way the settled row retires
        // from the remaining failures' candidate lists, so a mismatched-error
        // row never settles (or adopts) a second, foreign effect's text.
        // Unresolved failures keep the no-silent-swallow law via the
        // terminal-state flush.
        let mut failures = std::mem::take(&mut self.pending_effect_failures);
        let is_owner_row = |failure: &PendingEffectFailure| {
            failure
                .owners
                .iter()
                .any(|owner| owner.item_id == *item_id && owner.call_id == call_id)
        };
        let matched = tool_result_status_carries_effect_failure(result.status)
            .then(|| {
                failures.iter().position(|failure| {
                    is_owner_row(failure)
                        && tool_result_carries_effect_error(result, &failure.error)
                })
            })
            .flatten();
        let selected = matched.or_else(|| failures.iter().position(is_owner_row));
        if let Some(index) = selected {
            let failure = failures.remove(index);
            if matched.is_none() {
                self.push_effect_failure(&failure.error);
            }
            Self::retire_effect_owner_row(&mut failures, item_id, call_id);
        }
        self.pending_effect_failures = failures;
    }

    fn settle_effect_failures_for_completed_tool(
        &mut self,
        item_id: &ItemId,
        call_id: &str,
        status: haider_protocol::item::ToolStatus,
    ) {
        // Same one-settle-per-row law as the result door. Containment of an
        // effect's error in the row's existing reason is the strongest join
        // evidence; adoption (stamping the effect's error onto the row) is
        // allowed only into a row that carries NO error text of its own — a
        // mismatched-error row never adopts a foreign effect's text.
        let mut failures = std::mem::take(&mut self.pending_effect_failures);
        let is_owner_row = |failure: &PendingEffectFailure| {
            failure
                .owners
                .iter()
                .any(|owner| owner.item_id == *item_id && owner.call_id == call_id)
        };
        let carries_failure = tool_status_carries_effect_failure(status);
        let row_reason = self.entries.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Item(block) if block.item_id == *item_id => {
                Some(block.tool_reason.clone())
            }
            _ => None,
        });
        let matched = carries_failure
            .then(|| {
                row_reason
                    .as_ref()
                    .and_then(Option::as_ref)
                    .and_then(|reason| {
                        failures.iter().position(|failure| {
                            is_owner_row(failure)
                                && reason.contains(&bounded_effect_error(&failure.error))
                        })
                    })
            })
            .flatten();
        let selected = matched.or_else(|| failures.iter().position(is_owner_row));
        if let Some(index) = selected {
            let failure = failures.remove(index);
            let mut inline = matched.is_some();
            if !inline && carries_failure && matches!(row_reason, Some(None)) {
                // The row failed carrying no reason of its own: the
                // first-settling candidate law lets it adopt the oldest
                // candidate's error.
                inline = self
                    .entries
                    .iter_mut()
                    .rev()
                    .find_map(|entry| match entry {
                        TranscriptEntry::Item(block) if block.item_id == *item_id => {
                            if block.tool_reason.is_none() {
                                block.tool_reason = Some(bounded_effect_error(&failure.error));
                                Some(true)
                            } else {
                                Some(false)
                            }
                        }
                        _ => None,
                    })
                    .unwrap_or(false);
                if inline {
                    self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
                }
            }
            if !inline {
                self.push_effect_failure(&failure.error);
            }
            Self::retire_effect_owner_row(&mut failures, item_id, call_id);
        }
        self.pending_effect_failures = failures;
    }

    fn apply_tool_result(&mut self, call_id: &str, result: &haider_protocol::tool::BoundedResult) {
        let reason = bounded_tool_reason(result);
        let item = self.entries.iter_mut().rev().find_map(|entry| match entry {
            TranscriptEntry::Item(block) => match &mut block.item {
                TurnItem::ToolCall {
                    call_id: known,
                    status,
                    ..
                } if known == call_id => {
                    *status = result.status.item_status();
                    block.tool_reason = reason.clone();
                    block.tool_result = Some(Box::new(result.clone()));
                    Some((block.item_id.clone(), is_screen_control_item(&block.item)))
                }
                _ => None,
            },
            _ => None,
        });
        if let Some((item_id, screen_control_active)) = item {
            self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
            if screen_control_active {
                self.screen_control_items.insert(item_id.clone());
            } else {
                self.screen_control_items.remove(&item_id);
            }
            self.settle_effect_failures_for_result(&item_id, call_id, result);
        } else {
            self.pending_tool_results
                .insert(call_id.to_owned(), result.clone());
        }
    }

    /// F2a/F2e: a CLIENT-observed failure joins the transcript as a
    /// visible error line (a rejected command on this session, a typed
    /// selection refusal landing after its picker closed) — never a
    /// silent IDLE. Local display truth only: nothing durable claims it.
    pub fn record_local_error(&mut self, text: String) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Error {
            text,
            presentation: None,
        });
    }

    /// E8 visual pass: a client-observed failure that carries its TYPED
    /// presentation (the busy-retry-exhausted card) records both — the
    /// flattened text stays the plain/greppable authority while the styled
    /// renderer gives the row the same card-shaped err treatment a typed
    /// run failure gets.
    pub(crate) fn record_local_error_card(
        &mut self,
        presentation: haider_protocol::error::ErrorPresentation,
    ) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Error {
            text: format_error_presentation(&presentation),
            presentation: Some(presentation),
        });
    }

    /// B2b-m3: associate one committed node with the display entry it
    /// stands for. The daemon commits a turn's `UserMessage` and its
    /// `NodeCommitted` adjacently in ONE acceptance transaction (compaction
    /// likewise: item completed, then node), so at the moment the node
    /// event applies its display entry is the LAST matching entry — a
    /// stream-order association inside the same atomic batch, never text
    /// matching or cross-batch adjacency inference (research §Q3). A node
    /// kind with no display row records NOTHING: an anchor is never
    /// guessed, and an already-anchored entry is never re-bound.
    fn record_node_anchor(&mut self, node: &haider_protocol::history::TreeNode) {
        if self
            .node_entries
            .iter()
            .any(|(_, known)| known == &node.node)
        {
            return; // replayed fact — one anchor, ever
        }
        let entry = match &node.kind {
            haider_protocol::history::NodeKind::UserTurn { .. } => self
                .entries
                .iter()
                .rposition(|entry| matches!(entry, TranscriptEntry::User { .. })),
            haider_protocol::history::NodeKind::PeerTurn { .. }
            | haider_protocol::history::NodeKind::Agent { .. } => self
                .entries
                .iter()
                .rposition(|entry| matches!(entry, TranscriptEntry::Peer { .. })),
            haider_protocol::history::NodeKind::Compaction { .. } => {
                self.entries.iter().rposition(|entry| {
                    matches!(
                        entry,
                        TranscriptEntry::Item(block)
                            if matches!(block.item, TurnItem::ContextCompaction { .. })
                    )
                })
            }
            _ => None,
        };
        if let Some(entry) = entry
            && !self
                .node_entries
                .iter()
                .any(|(anchored, _)| *anchored == entry)
        {
            self.node_entries.push((entry, node.node.clone()));
        }
    }

    /// The display entry anchoring `node`, if this stream committed one
    /// (B2b-m3 — the render-resolved jump looks up here; a missing anchor
    /// keeps the pending jump armed, it never guesses another entry).
    #[must_use]
    pub fn entry_of_node(&self, node: &NodeId) -> Option<usize> {
        self.node_entries
            .iter()
            .find(|(_, known)| known == node)
            .map(|(entry, _)| *entry)
    }

    /// The node anchored at display entry `index` (the `/tree` typed rows).
    #[must_use]
    pub fn node_of_entry(&self, index: usize) -> Option<&NodeId> {
        self.node_entries
            .iter()
            .find(|(entry, _)| *entry == index)
            .map(|(_, node)| node)
    }

    fn apply_item(
        &mut self,
        event: &ItemEvent,
        received_at: std::time::Instant,
        event_age: std::time::Duration,
        event_at_ms: Option<u64>,
    ) {
        if self.consume_context_extension(event) {
            return;
        }
        match event {
            ItemEvent::Started { item_id, item } => {
                self.has_tool_entries |= is_foldable_tool_item(item);
                // Idempotency: a closed id never restarts, an open id never
                // doubles (replay/re-delivery under fresh seqs). Active plans
                // live in `todos`, not `entries` — a stale plan Started must
                // not overwrite a progressed plan (review r2 P2).
                let plan_active = self
                    .todos
                    .as_ref()
                    .is_some_and(|panel| panel.pinned && panel.item_id == *item_id);
                if self.finished_items.contains(item_id)
                    || plan_active
                    || self.open_block_mut(item_id).is_some()
                {
                    self.duplicate_items += 1;
                    return;
                }
                if let TurnItem::Plan { items } = item {
                    self.todos = Some(TodoPanel {
                        item_id: item_id.clone(),
                        items: items.clone(),
                        pinned: true,
                    });
                } else {
                    if is_screen_control_item(item) {
                        self.screen_control_items.insert(item_id.clone());
                    }
                    if let Some(surface) = cu_presence_surface(item) {
                        let activity = CuPresenceActivity {
                            surface,
                            received_at,
                            event_age,
                            event_at_ms,
                        };
                        if self
                            .cu_presence
                            .is_none_or(|previous| activity.is_at_least_as_recent_as(previous))
                        {
                            self.cu_presence = Some(activity);
                        }
                    }
                    if let Some(text) = item_reply_text(item) {
                        let mut writer = haider_protocol::reply::ReplyArenaWriter::new();
                        let _ = writer.append_shared(text);
                        self.reply_writers.insert(item_id.clone(), writer);
                    }
                    self.entries
                        .push(TranscriptEntry::Item(ItemBlock::new_spoken(
                            item_id.clone(),
                            item.clone(),
                            true,
                            self.voice_live,
                        )));
                }
            }
            ItemEvent::Delta { item_id, delta } => self.apply_delta(item_id, delta),
            ItemEvent::Completed { item_id, item } => {
                self.has_tool_entries |= is_foldable_tool_item(item);
                if self.finished_items.contains(item_id) {
                    self.duplicate_items += 1;
                    return;
                }
                if let Some(status) =
                    haider_protocol::request_budget::RequestBudgetStatusV1::from_extension_item(
                        item,
                    )
                {
                    self.request_budget = Some(status.budget);
                }
                if let TurnItem::Plan { items } = item {
                    let all_done = items.iter().all(|todo| todo.state == TodoState::Completed);
                    self.todos = Some(TodoPanel {
                        item_id: item_id.clone(),
                        items: items.clone(),
                        pinned: !all_done,
                    });
                    if all_done {
                        // The completed plan unpins INTO the transcript and
                        // the id closes — later duplicates are no-ops.
                        self.finished_items.insert(item_id.clone());
                        self.entries.push(TranscriptEntry::Item(ItemBlock::new(
                            item_id.clone(),
                            item.clone(),
                            false,
                        )));
                    }
                } else {
                    let mut completed_item = item.clone();
                    if let Some(writer) = self.reply_writers.get(item_id) {
                        let canonical = writer.snapshot();
                        if let Some(completed) = item_reply_text_mut(&mut completed_item)
                            && *completed == canonical
                        {
                            *completed = canonical;
                        }
                    }
                    if is_screen_control_item(&completed_item) {
                        self.screen_control_items.insert(item_id.clone());
                    } else {
                        self.screen_control_items.remove(item_id);
                    }
                    self.finished_items.insert(item_id.clone());
                    let replaced = if let Some(block) = self.open_block_mut(item_id) {
                        // Replace semantics: the final item is authoritative.
                        block.agent_line_starts = index_agent_lines(&completed_item);
                        block.item = completed_item;
                        block.streaming = false;
                        // The completed item carries the parsed args; the raw
                        // fragment accumulation is a duplicate — release it
                        // (efficiency rider #3).
                        block.args_fragments = String::new();
                        true
                    } else {
                        // Attach-mid-stream tolerance: a Completed we never
                        // saw start still lands as a finished block.
                        self.entries
                            .push(TranscriptEntry::Item(ItemBlock::new_spoken(
                                item_id.clone(),
                                completed_item,
                                false,
                                self.voice_live,
                            )));
                        false
                    };
                    if replaced {
                        self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
                    }
                    self.reply_writers.remove(item_id);
                }
                if let TurnItem::ToolCall {
                    call_id, status, ..
                } = item
                {
                    if let Some(result) = self.pending_tool_results.remove(call_id) {
                        self.apply_tool_result(call_id, &result);
                    }
                    self.settle_effect_failures_for_completed_tool(item_id, call_id, *status);
                }
            }
        }
    }

    fn apply_delta(&mut self, item_id: &ItemId, delta: &ItemDelta) {
        // W-G: GENERATED text characters that land on the open block, tallied
        // AFTER the block borrow ends (the counter and the block are both
        // fields of `self`). Reasoning and tool-call arguments ARE provider
        // output — the model generates (and the provider meters) them — so
        // they count toward the throughput rate; without them the readout
        // flatlined at 0 through thinking- and tool-heavy turns (owner bug
        // 2026-08-15). Command OUTPUT is tool-execution data, not generation,
        // and stays excluded.
        let mut output_chars = 0u64;
        let reply_snapshot = match delta {
            ItemDelta::Text { text } | ItemDelta::Reasoning { text } => {
                output_chars = u64::try_from(text.char_count()).unwrap_or(u64::MAX);
                self.reply_writers.get_mut(item_id).map(|writer| {
                    let _ = writer.append_shared(text);
                    writer.snapshot()
                })
            }
            _ => None,
        };
        let mut mutated = false;
        {
            let Some(block) = self.open_block_mut(item_id) else {
                self.orphan_deltas += 1;
                return;
            };
            match delta {
                ItemDelta::Text { text } => {
                    if let TurnItem::AgentMessage { text: body } = &mut block.item {
                        let previous_len = body.len();
                        if let Some(snapshot) = reply_snapshot.clone() {
                            *body = snapshot;
                        } else {
                            *body = text.clone();
                        }
                        if body.len() > LARGE_AGENT_MESSAGE_BYTES {
                            if block.agent_line_starts.is_empty() {
                                block.agent_line_starts = index_agent_reply(body);
                            } else {
                                append_agent_line_starts(
                                    &mut block.agent_line_starts,
                                    previous_len,
                                    text,
                                );
                            }
                        }
                        mutated = true;
                    }
                }
                ItemDelta::Reasoning { text } => {
                    if let TurnItem::Reasoning { summary } = &mut block.item {
                        if let Some(snapshot) = reply_snapshot {
                            *summary = snapshot;
                        } else {
                            *summary = text.clone();
                        }
                        mutated = true;
                    }
                }
                ItemDelta::ToolArgs { fragment } => {
                    block.args_fragments.push_str(fragment);
                    output_chars = fragment.chars().count() as u64;
                    mutated = true;
                }
                ItemDelta::CommandOutput { chunk_b64, .. } => {
                    mutated = true;
                    match base64::engine::general_purpose::STANDARD.decode(chunk_b64) {
                        Ok(bytes) => {
                            // Bound BEFORE appending so the tail's capacity never
                            // grows past the cap (efficiency rider #4: append-
                            // then-drain retained chunk-sized high-water marks).
                            let keep = bytes.len().min(OUTPUT_TAIL_MAX);
                            let incoming = &bytes[bytes.len() - keep..];
                            if bytes.len() > keep {
                                block.output_truncated = true;
                            }
                            let overflow = (block.output_tail.len() + incoming.len())
                                .saturating_sub(OUTPUT_TAIL_MAX);
                            if overflow > 0 {
                                block.output_tail.drain(..overflow);
                                block.output_truncated = true;
                            }
                            block.output_tail.extend_from_slice(incoming);
                        }
                        Err(_) => block.output_decode_error = true,
                    }
                }
            }
        }
        if mutated {
            self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
        }
        self.streamed_output_chars = self.streamed_output_chars.saturating_add(output_chars);
    }

    /// The most recent still-streaming block for `item_id` (deltas always
    /// target the open block; searching from the back keeps this O(open)).
    fn open_block_mut(&mut self, item_id: &ItemId) -> Option<&mut ItemBlock> {
        self.entries.iter_mut().rev().find_map(|entry| match entry {
            TranscriptEntry::Item(block) if block.streaming && &block.item_id == item_id => {
                Some(block)
            }
            _ => None,
        })
    }

    /// True while the run is in its THINKING beat SPECIFICALLY. This is the
    /// narrow beat predicate — it is NOT the tail-indicator gate (that is
    /// [`Self::is_turn_active`]). Its remaining caller is the provider-open
    /// progress readout, which is only meaningful before the response stream
    /// opens; once the provider is streaming there is nothing left to wait on.
    #[must_use]
    pub const fn is_thinking(&self) -> bool {
        matches!(self.run, Some(RunState::Thinking))
    }

    /// True while a turn is ACTIVELY RUNNING — the gate for the transcript-tail
    /// `● thinking…` indicator (owner report: the indicator vanished the moment
    /// the run left the Thinking beat, so a visibly `▮ STREAMING` turn showed
    /// nothing above the composer; it must be up for the whole run).
    ///
    /// Derived from [`Self::badge_tone`] ON PURPOSE rather than from a second
    /// hand-written variant list: the badge already classifies every
    /// `RunState`, and two parallel taxonomies would drift the first time a
    /// variant is added. A new state is therefore classified in exactly one
    /// place, and the exhaustive match there is the compiler's reminder.
    ///
    /// Shows for the Active / Tool / Compacting groups (`Thinking`,
    /// `Streaming`, `Concluding`, `Verifying`, `RunningTool`, `Cancelling`,
    /// `Compacting`). Deliberately EXCLUDED:
    /// * Idle — `None`/`Done`/`Cancelled`: nothing is running.
    /// * Restful — `Queued`/`Waiting`/`Retrying`: the owner excluded waiting,
    ///   and `Retrying` already owns a dedicated tail row (`retrying_line`),
    ///   so including it would stack two indicators at the same tail.
    /// * Attention — `InputRequired`/`PermissionRequired`: blocked on the
    ///   user, with a menu already on screen.
    /// * `EffectUnknown` / `Error`: terminal honesty states, not work.
    ///
    /// Also false while the harness is `Starting` (the badge's own early
    /// return), which keeps the boot screen's animation the only one running.
    #[must_use]
    pub fn is_turn_active(&self) -> bool {
        matches!(
            self.badge_tone(),
            BadgeTone::Active | BadgeTone::Tool | BadgeTone::Compacting
        )
    }

    /// W-G: true while the turn is actively producing OUTPUT — `Streaming`
    /// (assistant text) or `RunningTool` (a tool call mid-turn). The
    /// throughput row shows only in these states; every other state (idle,
    /// thinking, waiting, terminal) hides it so idle frames cost nothing.
    #[must_use]
    pub const fn is_streaming(&self) -> bool {
        matches!(self.run, Some(RunState::Streaming | RunState::RunningTool))
    }

    /// escretract: record the daemon's committed first-response boundary for
    /// the current run. Idempotent — the boundary commits at most once per
    /// run, and a re-delivery must never reopen the editing window.
    pub const fn note_response_started(&mut self) {
        self.response_started = true;
    }

    /// escretract: true once this run's first semantic response has been
    /// committed, which is exactly when the prompt stops being retractable.
    #[must_use]
    pub const fn response_started(&self) -> bool {
        self.response_started
    }

    /// W-G: an APPROXIMATE output-token count for this turn, derived from the
    /// streamed assistant-text characters (~4 chars per token). Used only as
    /// the honest fallback when the provider reports no incremental usage —
    /// the readout is marked `~` when it feeds the tracker.
    #[must_use]
    pub const fn streamed_output_tokens_approx(&self) -> u64 {
        self.streamed_output_chars / 4
    }

    /// tpsfix: this turn's cumulative GENERATED characters — assistant text,
    /// reasoning, and tool-call arguments. The smooth signal the throughput
    /// estimator differentiates (provider usage arrives as a step function and
    /// is used only to calibrate the ratio).
    #[must_use]
    pub const fn streamed_output_chars(&self) -> u64 {
        self.streamed_output_chars
    }

    /// tpsfix: the monotone turn counter — see [`Self::turn_epoch`]'s field.
    #[must_use]
    pub const fn turn_epoch(&self) -> u64 {
        self.turn_epoch
    }

    /// tpsfix: true while a turn is live (a non-terminal run state). Broader
    /// than [`Self::is_streaming`] on purpose: a turn parked on a tool, a
    /// permission menu or provider backoff has NOT ended, and settling its
    /// throughput early would publish a final figure mid-turn.
    #[must_use]
    pub fn turn_live(&self) -> bool {
        self.run.as_ref().is_some_and(|run| !run.is_terminal())
    }

    /// tpsfix: the provider's EXACT output-token total for the CURRENT turn, or
    /// `None` when the retained usage frame belongs to an earlier turn (or none
    /// exists). `Usage::output` already includes reasoning tokens on every
    /// provider the harness speaks, so `Usage::reasoning` is never added to it.
    #[must_use]
    pub fn turn_output_tokens_exact(&self) -> Option<u64> {
        if self.turn_epoch == 0 || self.usage_turn != Some(self.turn_epoch) {
            return None;
        }
        self.usage
            .as_ref()
            .map(|usage| usage.output)
            .filter(|output| *output > 0)
    }

    /// M4: the visible retry view — `(attempt, max, delay_ms)` while the run
    /// is backing off after a retryable provider failure, so the transcript
    /// tail can render `✻ API error · Retrying in Ns · attempt K/max`. `None`
    /// in every other state.
    #[must_use]
    pub const fn retrying(&self) -> Option<(u32, u32, u64)> {
        if let Some(RunState::Retrying {
            attempt,
            max,
            delay_ms,
            ..
        }) = self.run
        {
            Some((attempt, max, delay_ms))
        } else {
            None
        }
    }

    /// True while the idle(i) marker is set (esc interrupted the last turn).
    #[must_use]
    pub const fn interrupted(&self) -> bool {
        self.interrupted
    }

    /// Append a display-only note row (sim `NoteRow`): auto-title,
    /// interrupt, mid-turn input echoes. Never sourced from envelopes.
    pub fn push_note(&mut self, text: String) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Note {
            text,
            selection_notice_epoch: None,
        });
    }

    /// Store a selection warning in the transcript itself. The journal and
    /// RPC reply can arrive in either order without creating duplicate notes.
    pub fn push_selection_notice(&mut self, epoch: Option<u64>, text: String) {
        if epoch.is_some() && self.entries.iter().any(|entry| matches!(entry,
            TranscriptEntry::Note { selection_notice_epoch, .. } if *selection_notice_epoch == epoch)) {
            return;
        }
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Note {
            text,
            selection_notice_epoch: epoch,
        });
    }

    /// Append one peer-message block from daemon event truth.
    pub fn push_peer_message(
        &mut self,
        msg_id: String,
        sender_address: String,
        sender: String,
        sender_kind: String,
        text: String,
    ) {
        if self.has_peer_message(&sender_address, &msg_id) {
            return;
        }
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Peer {
            msg_id,
            sender_address,
            sender,
            sender_kind,
            text,
            receipt: None,
        });
    }

    /// Attach an optional delivery receipt to an existing peer block.
    pub fn apply_peer_receipt(&mut self, receipt: &haider_protocol::peer::PeerReceipt) {
        if let Some(from) = receipt
            .status
            .as_ref()
            .and_then(|status| status.from.as_deref())
        {
            self.set_peer_receipt(from, &receipt.msg_id, receipt.delivery);
        }
    }

    pub fn set_peer_receipt(&mut self, sender_address: &str, msg_id: &str, receipt: PeerDelivery) {
        let Some(entry) = self.entries.iter_mut().rev().find(|entry| {
            matches!(entry, TranscriptEntry::Peer { msg_id: existing, sender_address: address, .. } if existing == msg_id && address == sender_address)
        }) else {
            return;
        };
        if let TranscriptEntry::Peer {
            receipt: current, ..
        } = entry
            && *current != Some(receipt)
        {
            *current = Some(receipt);
            self.render_revision = self.render_revision.wrapping_add(1);
            self.entry_mutation_revision = self.entry_mutation_revision.wrapping_add(1);
        }
    }

    fn has_peer_message(&self, sender_address: &str, msg_id: &str) -> bool {
        self.entries.iter().rev().any(|entry| {
            matches!(entry, TranscriptEntry::Peer { msg_id: existing, sender_address: address, .. } if existing == msg_id && address == sender_address)
        })
    }

    /// Append a voice user row (sim /say + talk: ◉ sigil, ` · spoken`).
    /// Demo-local like notes — the protocol has no voice surface yet.
    pub fn push_user_voice(&mut self, text: String) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.user_entries.push(self.entries.len());
        self.entries.push(TranscriptEntry::User {
            text,
            attachments: 0,
            voice: true,
            from_main: false,
        });
    }

    /// Append a PARENT-AUTHORED user row (S3): a `UserMessage` that
    /// reached a chip transcript through the parent session's
    /// agent-scoped stream. The daemon's child-prompt projection is the
    /// only writer of such envelopes, so the marking is stream truth —
    /// see [`crate::session::chip_apply`].
    pub fn push_user_from_main(&mut self, text: String, attachments: usize) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.user_entries.push(self.entries.len());
        self.entries.push(TranscriptEntry::User {
            text,
            attachments,
            voice: false,
            from_main: true,
        });
    }

    /// Append a shell-builtin row (sim ShellRow — deliberately
    /// envelope-free; the sim bypasses the model/harness entirely).
    /// Apply one SEEDED transcript row (sim `U`/`A`/`T`/`N`, tui.js:469-472).
    /// Attaching a sample session replays these; it starts no turn, so the
    /// rows arrive already complete and no run state moves.
    pub fn apply_seed_row(&mut self, row: &crate::mock::SeedRow) {
        use crate::mock::SeedRow;
        self.seed_seq += 1;
        let id = crate::mock::seed_item_id(self.seed_seq);
        match row {
            SeedRow::User(text) => self.apply(&EventPayload::UserMessage {
                text: (*text).to_owned(),
                attachments: vec![],
                mode: haider_protocol::DeliveryMode::Steer,
            }),
            SeedRow::Agent(text) => self.apply(&EventPayload::Item(ItemEvent::Completed {
                item_id: id,
                item: TurnItem::AgentMessage {
                    text: (*text).into(),
                },
            })),
            SeedRow::Tool { name, desc, meta } => {
                self.apply(&EventPayload::Item(ItemEvent::Completed {
                    item_id: id.clone(),
                    item: TurnItem::ToolCall {
                        call_id: id.as_str().to_owned(),
                        name: (*name).to_owned(),
                        args: serde_json::json!({ "desc": desc, "meta": meta }),
                        status: haider_protocol::item::ToolStatus::Completed,
                        activity: None,
                    },
                }));
            }
            SeedRow::Note(text) => self.push_note((*text).to_owned()),
        }
    }

    pub fn push_shell(&mut self, cmd: String, out: String) {
        self.render_revision = self.render_revision.wrapping_add(1);
        self.entries.push(TranscriptEntry::Shell { cmd, out });
    }

    /// Toggle the voice-turn tag for blocks started from now on.
    pub fn set_voice_live(&mut self, on: bool) {
        self.voice_live = on;
    }

    /// True while a voice turn is live (spoken agent rows streaming).
    #[must_use]
    pub const fn voice_live(&self) -> bool {
        self.voice_live
    }

    /// The last turn ended in `Errored` — a TERMINAL state, distinct from
    /// every "still going" badge. Launcher rows read this so a dead turn
    /// is never dressed as a running one (owner report, W5f-0).
    #[must_use]
    pub const fn run_errored(&self) -> bool {
        matches!(self.run, Some(RunState::Errored))
    }

    /// The status-bar badge, sim `BADGE_LABEL` goldens.
    #[must_use]
    pub fn badge(&self) -> String {
        if matches!(self.harness, Some(HarnessStatus::Starting { .. })) {
            return "◌ STARTING".to_owned();
        }
        let Some(run) = &self.run else {
            return self.idle_label();
        };
        match run {
            RunState::Queued => "◌ QUEUED".to_owned(),
            RunState::Thinking => "● THINKING".to_owned(),
            RunState::Streaming => "▮ STREAMING".to_owned(),
            RunState::RunningTool => "⚒ TOOL_RUNNING".to_owned(),
            RunState::Waiting { reason } => format!("◔ WAITING · {}", wait_reason_label(reason)),
            // M4: the plain/greppable equivalent of the warn-toned retry line.
            RunState::Retrying {
                attempt,
                max,
                delay_ms,
                ..
            } => format!(
                "✻ API error · Retrying in {}s · attempt {attempt}/{max}",
                delay_ms.div_ceil(1_000)
            ),
            RunState::InputRequired { .. } => "? INPUT_REQUIRED".to_owned(),
            RunState::PermissionRequired { .. } => "? PERMISSION_REQUIRED".to_owned(),
            RunState::Compacting => "⊟ COMPACTING".to_owned(),
            RunState::Verifying { step } => {
                format!("⚙ VERIFYING · {}", verify_step_label(*step))
            }
            RunState::Concluding => "◆ CONCLUDING".to_owned(),
            RunState::EffectOutcomeUnknown => "⌁ EFFECT_UNKNOWN".to_owned(),
            RunState::Cancelling => "⊘ CANCELLING".to_owned(),
            RunState::Errored => "✗ ERRORED".to_owned(),
            RunState::Done | RunState::Cancelled => self.idle_label(),
        }
    }

    /// The status badge's machine-readable state and human detail. This is
    /// derived directly from typed run state, never by parsing [`Self::badge`]
    /// after it has become display text.
    #[must_use]
    pub fn status_state_detail(&self) -> (String, Option<String>) {
        if matches!(self.harness, Some(HarnessStatus::Starting { .. })) {
            return ("starting".to_owned(), None);
        }
        match &self.run {
            None | Some(RunState::Done | RunState::Cancelled) => (
                "idle".to_owned(),
                self.interrupted.then(|| "interrupted".to_owned()),
            ),
            Some(RunState::Queued) => ("waiting".to_owned(), Some("queued".to_owned())),
            Some(RunState::Thinking) => ("running".to_owned(), Some("thinking".to_owned())),
            Some(RunState::Streaming) => ("running".to_owned(), Some("streaming".to_owned())),
            Some(RunState::RunningTool) => ("running".to_owned(), Some("running tool".to_owned())),
            Some(RunState::Waiting { reason }) => {
                ("waiting".to_owned(), Some(wait_reason_label(reason)))
            }
            Some(RunState::Retrying {
                attempt,
                max,
                delay_ms,
                ..
            }) => (
                "waiting".to_owned(),
                Some(format!(
                    "retrying in {}s · attempt {attempt}/{max}",
                    delay_ms.div_ceil(1_000)
                )),
            ),
            Some(RunState::InputRequired { .. }) => {
                ("waiting".to_owned(), Some("input required".to_owned()))
            }
            Some(RunState::PermissionRequired { .. }) => {
                ("waiting".to_owned(), Some("permission required".to_owned()))
            }
            Some(RunState::Compacting) => ("running".to_owned(), Some("compacting".to_owned())),
            Some(RunState::Verifying { step }) => (
                "running".to_owned(),
                Some(format!("verifying {}", verify_step_label(*step))),
            ),
            Some(RunState::Concluding) => ("running".to_owned(), Some("concluding".to_owned())),
            Some(RunState::EffectOutcomeUnknown) => (
                "errored".to_owned(),
                Some("effect outcome unknown".to_owned()),
            ),
            Some(RunState::Cancelling) => ("running".to_owned(), Some("cancelling".to_owned())),
            Some(RunState::Errored) => ("errored".to_owned(), None),
        }
    }

    /// Whether the typed run state is the durable local-subagent wait that
    /// the application augments with its live child count.
    #[must_use]
    pub fn waiting_on_local_subagent(&self) -> bool {
        matches!(
            self.run,
            Some(RunState::Waiting {
                reason: WaitReason::LocalChild
            })
        )
    }

    /// Terminal rest, idle(i) INCLUDED: no run, or the last run reached
    /// Done/Cancelled/Errored. The interrupt marker is HISTORY, not
    /// activity (owner report: a visited-then-left session wore
    /// `running…` on the launcher forever because `⏸ IDLE (i)` failed a
    /// string comparison against plain `IDLE`).
    #[must_use]
    pub fn settled(&self) -> bool {
        !matches!(self.harness, Some(HarnessStatus::Starting { .. }))
            && matches!(
                &self.run,
                None | Some(RunState::Done | RunState::Cancelled | RunState::Errored)
            )
    }

    fn idle_label(&self) -> String {
        if self.interrupted {
            "⏸ IDLE (i)".to_owned()
        } else {
            "IDLE".to_owned()
        }
    }

    /// Visual class of the badge — the sim's `BADGE_OUTLINE`/`badgeTone`
    /// vocabulary (tui.js:5531-5547): idle AND interrupted-idle both fall
    /// through to the QUIET dim outline — the `⏸ IDLE (i)` label carries
    /// the distinction (review r2 P2-11); waiting/starting outline gold;
    /// needs-you states outline warn (never filled); effect-unknown
    /// outlines err; fills are reserved for live machinery (gold work ·
    /// maroon tool · warn compaction · err failure).
    #[must_use]
    pub fn badge_tone(&self) -> BadgeTone {
        if matches!(self.harness, Some(HarnessStatus::Starting { .. })) {
            return BadgeTone::Restful;
        }
        match &self.run {
            None | Some(RunState::Done | RunState::Cancelled) => BadgeTone::Idle,
            Some(RunState::Queued | RunState::Waiting { .. } | RunState::Retrying { .. }) => {
                BadgeTone::Restful
            }
            Some(
                RunState::Thinking
                | RunState::Streaming
                | RunState::Concluding
                | RunState::Verifying { .. },
            ) => BadgeTone::Active,
            Some(RunState::RunningTool | RunState::Cancelling) => BadgeTone::Tool,
            Some(RunState::Compacting) => BadgeTone::Compacting,
            Some(RunState::InputRequired { .. } | RunState::PermissionRequired { .. }) => {
                BadgeTone::Attention
            }
            Some(RunState::EffectOutcomeUnknown) => BadgeTone::EffectUnknown,
            Some(RunState::Errored) => BadgeTone::Error,
        }
    }

    /// Boot-screen readiness checklist while the harness is starting.
    #[must_use]
    pub fn boot_checks(&self) -> Option<&[ReadinessCheck]> {
        match &self.harness {
            Some(HarnessStatus::Starting { checks }) => Some(checks),
            _ => None,
        }
    }

    /// Context-meter tokens: the latest usage frame's total footprint
    /// (input + cached + output + reasoning). v0 upper-bound approximation —
    /// exact per-provider window accounting lands with the real adapters.
    /// Saturating: adversarial usage frames must not panic the meter.
    #[must_use]
    /// W7b: context extensions are CONSUMED, never transcript rows. A
    /// footprint snapshot feeds the meter and /tokens; the compaction
    /// intent marker becomes the pre-announce note (sim tui.js:3922
    /// vocabulary family). Returns true when the event was swallowed.
    fn consume_context_extension(&mut self, event: &ItemEvent) -> bool {
        let (item_id, item, completed) = match event {
            ItemEvent::Started { item_id, item } => (item_id, item, false),
            ItemEvent::Completed { item_id, item } => (item_id, item, true),
            ItemEvent::Delta { .. } => return false,
        };
        let TurnItem::Extension { kind, .. } = item else {
            return false;
        };
        let footprint = haider_protocol::context::ContextFootprint::from_extension_item(item);
        let intent = kind == haider_protocol::history::COMPACTION_INTENT_EXTENSION_KIND;
        let cache_transition =
            haider_protocol::cache::CacheEpochTransitionV1::from_extension_item(item);
        if footprint.is_none() && !intent && cache_transition.is_none() {
            return false;
        }
        if !completed {
            // The Started half of the marker batch: swallow without
            // opening a streaming block.
            return true;
        }
        if !self.finished_items.insert(item_id.clone()) {
            self.duplicate_items += 1;
            return true;
        }
        if let Some(footprint) = footprint {
            self.latest_footprint = Some(footprint);
            return true;
        }
        if let Some(transition) = cache_transition {
            self.push_note(transition.display_label());
            return true;
        }
        // Pre-announce (research §Q2: the sim's `· context at 85% —
        // compacting` line): percent from the latest snapshot when the
        // window is known; the honest count-free line otherwise.
        let note = self.latest_footprint.as_ref()
            .and_then(|footprint| {
                self.compaction_note_window.map(|window| {
                    format!(
                        "· context at {}% — compacting · planned cache epoch transition; next turn history cold (summary retained · originals stay in /tree)",
                        crate::context_meter::percent_of(footprint.used_tokens, window)
                    )
                })
            })
            .unwrap_or_else(|| {
                "· compacting · planned cache epoch transition; next turn history cold — summary retained · originals stay in /tree".to_owned()
            });
        self.push_note(note);
        true
    }

    pub fn set_compaction_note_window(&mut self, window: Option<u64>) {
        self.compaction_note_window = window.filter(|window| *window > 0);
    }

    /// Latest context-occupancy snapshot (W7b) — the meter and /tokens
    /// truth source in live mode.
    #[must_use]
    pub fn latest_footprint(&self) -> Option<&haider_protocol::context::ContextFootprint> {
        self.latest_footprint.as_ref()
    }

    pub fn context_tokens(&self) -> u64 {
        self.usage.as_ref().map_or(0, |u| {
            u.input
                .saturating_add(u.cached)
                .saturating_add(u.output)
                .saturating_add(u.reasoning)
        })
    }

    #[must_use]
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// CU-2 safety signal: is the model mid-flight on a `computer` action
    /// that MOVES the screen (any click/type/key/move/scroll/drag), as
    /// opposed to a passive screenshot/cursor read? Drives the sacred
    /// "controlling your screen" banner so the owner can never miss that a
    /// session is driving their real machine.
    #[must_use]
    pub fn screen_control_active(&self) -> bool {
        !self.screen_control_items.is_empty()
    }

    /// The session-header presence chip: what the current run is
    /// controlling, while it has used `computer`/`mobile` within the shared
    /// idle window. Esc (the existing turn cancel) is its Stop.
    #[must_use]
    pub fn cu_presence(&self) -> Option<CuPresenceSurface> {
        self.cu_presence_at(std::time::Instant::now())
    }

    #[must_use]
    pub fn cu_presence_at(&self, now: std::time::Instant) -> Option<CuPresenceSurface> {
        let idle = std::time::Duration::from_secs(haider_protocol::computer::CU_PRESENCE_IDLE_SECS);
        self.cu_presence
            .filter(|activity| activity.age_at(now) < idle)
            .map(|activity| activity.surface)
    }

    /// View-cache invalidation token; no semantic state is derived from it.
    #[must_use]
    pub const fn render_revision(&self) -> u64 {
        self.render_revision
    }

    /// Existing-entry mutation epoch used by the bounded render cache.
    #[must_use]
    pub(crate) const fn entry_mutation_revision(&self) -> u64 {
        self.entry_mutation_revision
    }

    #[must_use]
    pub(crate) const fn has_tool_entries(&self) -> bool {
        self.has_tool_entries
    }

    /// Raw prompt-entry ordinals, in transcript order. Rendering uses this
    /// compact ingest-time index for O(log U) sticky-origin lookup (`U` is
    /// the number of user prompts), never an O(N) frame-path scan.
    #[must_use]
    pub(crate) fn user_entries(&self) -> &[usize] {
        &self.user_entries
    }

    /// User prompt rows — the launcher row's turn count (sim tui.js:3248:
    /// `entries.filter((e) => e.kind === "user").length`).
    #[must_use]
    pub fn user_row_count(&self) -> u32 {
        u32::try_from(self.user_entries.len()).unwrap_or(u32::MAX)
    }

    #[must_use]
    pub fn open_menu(&self) -> Option<&Menu> {
        self.open_menu_state().map(|pending| &pending.menu)
    }

    fn open_menu_state(&self) -> Option<&PendingMenu> {
        self.menus
            .iter()
            .rev()
            .find(|pending| {
                pending.menu.blocking
                    && !matches!(
                        pending.menu.kind,
                        haider_protocol::menu::MenuKind::DeferredApproval { .. }
                    )
            })
            .or_else(|| self.menus.last())
    }

    /// Hide an answer immediately without treating it as a daemon receipt.
    /// Repeated local gestures cannot queue a second answer for this menu.
    pub fn retire_local_answer(&mut self, id: &haider_protocol::ids::MenuId) {
        if let Some(index) = self.menus.iter().position(|pending| &pending.menu.id == id) {
            let menu = self.menus.remove(index);
            self.pending_menus.remove(id);
            self.retired_menus.insert(id.clone(), menu.menu);
            self.render_revision = self.render_revision.wrapping_add(1);
        }
    }

    /// Incarnations are minted at ingestion, so input identity does not
    /// format or copy the card body (which can contain a large file diff).
    #[must_use]
    pub(crate) fn menu_instance(&self) -> u64 {
        self.open_menu_state().map_or(0, |pending| pending.instance)
    }

    #[must_use]
    pub(crate) fn permission_instance(&self) -> u64 {
        self.permission_instance
    }

    /// Stable pending identities for snapshot persistence.
    pub(crate) fn pending_menu_ids(&self) -> Vec<haider_protocol::ids::MenuId> {
        let mut ids: Vec<_> = self.pending_menus.iter().cloned().collect();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids
    }

    pub(crate) fn restore_pending_menu_ids(&mut self, ids: Vec<haider_protocol::ids::MenuId>) {
        self.pending_menus.extend(ids);
    }

    /// Unresolved decisions, including cards covered by a later question.
    #[must_use]
    pub fn pending_menu_count(&self) -> usize {
        self.pending_menus.len()
            + usize::from(
                self.permission_card
                    .as_ref()
                    .is_some_and(|card| !self.pending_menus.contains(&card.menu_id)),
            )
    }

    /// The active computer OS-permission grant card, if any.
    #[must_use]
    pub fn permission_card(&self) -> Option<&haider_protocol::permission::PermissionGrantNeeded> {
        self.permission_card.as_ref()
    }

    /// Records a `permission_grant_needed` card (additive event, decoded by
    /// [`crate::session::route_permission_event`]).
    pub fn set_permission_card(
        &mut self,
        card: haider_protocol::permission::PermissionGrantNeeded,
    ) {
        self.permission_instance = self.permission_instance.wrapping_add(1);
        self.permission_card = Some(card);
    }

    /// Clears the card once its matching `permission_grant_resolved` arrives
    /// (request_id-scoped so a superseding card is never dropped by a stale
    /// resolution).
    pub fn resolve_permission_card(&mut self, request_id: &str) {
        if self
            .permission_card
            .as_ref()
            .is_some_and(|card| card.request_id == request_id)
        {
            self.permission_card = None;
        }
    }

    #[must_use]
    pub fn todos(&self) -> Option<&TodoPanel> {
        self.todos.as_ref()
    }

    #[must_use]
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    #[must_use]
    pub fn gap_seen(&self) -> bool {
        self.gap_seen
    }

    #[must_use]
    pub fn orphan_deltas(&self) -> u64 {
        self.orphan_deltas
    }

    #[must_use]
    pub fn unknown_payloads(&self) -> u64 {
        self.unknown_payloads
    }

    #[must_use]
    pub fn duplicate_items(&self) -> u64 {
        self.duplicate_items
    }
}

fn bounded_tool_reason(result: &haider_protocol::tool::BoundedResult) -> Option<String> {
    if result.status.is_completed() {
        return result.reason.as_deref().map(|reason| {
            reason
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(240)
                .collect()
        });
    }
    if let Some(presentation) = &result.presentation {
        return Some(format_error_presentation(presentation));
    }
    let reason = result.reason.as_deref().unwrap_or("tool did not complete");
    let normalized = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(normalized.chars().take(240).collect())
}

fn tool_result_carries_effect_error(
    result: &haider_protocol::tool::BoundedResult,
    error: &str,
) -> bool {
    let normalized = bounded_effect_error(error);
    result
        .reason
        .as_deref()
        .is_some_and(|reason| bounded_effect_error(reason) == normalized)
        || result.preview.contains(error)
        || result.presentation.as_ref().is_some_and(|presentation| {
            presentation.title.contains(error) || presentation.detail.contains(error)
        })
}

fn bounded_effect_error(error: &str) -> String {
    error
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

fn tool_result_status_carries_effect_failure(
    status: haider_protocol::tool::ToolResultStatus,
) -> bool {
    matches!(
        status,
        haider_protocol::tool::ToolResultStatus::Rejected
            | haider_protocol::tool::ToolResultStatus::Conflict
            | haider_protocol::tool::ToolResultStatus::Failed
    )
}

fn tool_status_carries_effect_failure(status: haider_protocol::item::ToolStatus) -> bool {
    matches!(
        status,
        haider_protocol::item::ToolStatus::Rejected
            | haider_protocol::item::ToolStatus::Conflict
            | haider_protocol::item::ToolStatus::Failed
    )
}

/// One typed action's lowercase display word — shared by the transcript
/// string, the styled fact line, and plain mode (one vocabulary).
#[must_use]
pub const fn error_action_word(action: ErrorAction) -> &'static str {
    match action {
        ErrorAction::Retry => "retry",
        ErrorAction::Relogin => "re-login",
        ErrorAction::Reimport => "re-import",
        ErrorAction::EditKey => "edit key",
        ErrorAction::SwitchAccount => "switch account",
        ErrorAction::TopUp => "top up",
        ErrorAction::Wait => "wait",
        ErrorAction::ChooseModel => "choose model",
        ErrorAction::ContactAdmin => "contact admin",
        ErrorAction::ContinuePartial => "continue partial",
        ErrorAction::RetryFresh => "retry fresh",
        ErrorAction::Reconnect => "reconnect /reconnect",
        ErrorAction::None => "none",
    }
}

/// Fact-line shed ranks. Rank zero is permanent; higher ranks shed first.
pub const FACT_RANK_SUBCODE: u8 = 0;
pub const FACT_RANK_RESET: u8 = 1;
pub const FACT_RANK_ACTIONS: u8 = 2;
pub const FACT_RANK_HTTP: u8 = 3;
pub const FACT_RANK_REQUEST: u8 = 4;
pub const FACT_RANK_ERROR_TYPE: u8 = 5;

/// The expanded error card's full-length provider identity lines (provider
/// error type, the unshortened request id, then the owner-local raw
/// provider text), shared by the transcript card, recovery menus and the
/// plain renderer so every TUI error surface shows the same facts. Absent
/// fields produce no line.
#[must_use]
pub fn error_identity_lines(presentation: &ErrorPresentation) -> Vec<String> {
    let mut lines = Vec::with_capacity(3);
    if let Some(error_type) = &presentation.provider_error_type {
        lines.push(format!("Provider error type: {error_type}"));
    }
    if let Some(request_id) = &presentation.provider_request_id {
        lines.push(format!("Request id: {request_id}"));
    }
    if let Some(raw) = &presentation.provider_raw_detail {
        lines.push(format!(
            "{}: {raw}",
            haider_protocol::error::PROVIDER_RAW_DETAIL_LABEL
        ));
    }
    lines
}

/// The compact fact line's segments, display-ordered (`subcode · HTTP 429
/// · Request id: 8f3a2c1d… · resets in 2m 14s`), each with its shed rank. A
/// missing datum DROPS its whole segment — never a placeholder. The
/// request id is shortened to its first 8 chars (the journal keeps the
/// full id; the transcript string and expanded card render it whole). The
/// provider error type is a separate, shedable segment. The reset segment is
/// LIVE when the caller supplies the daemon clock (`reset_at_ms − now`)
/// and otherwise the static provider delay recorded at failure time.
#[must_use]
pub fn error_fact_segments(
    presentation: &ErrorPresentation,
    now_ms: Option<u64>,
) -> Vec<(String, u8)> {
    build_error_fact_segments(presentation, now_ms, 0)
}

fn build_error_fact_segments(
    presentation: &ErrorPresentation,
    now_ms: Option<u64>,
    additional_capacity: usize,
) -> Vec<(String, u8)> {
    let reset = match (
        now_ms,
        presentation.reset_at_ms,
        presentation.retry_after_ms,
    ) {
        (Some(now), Some(reset_at), _) => {
            Some(crate::format::fmt_reset_in(reset_at.saturating_sub(now)))
        }
        (_, _, Some(retry_after)) => Some(crate::format::fmt_reset_in(retry_after)),
        _ => None,
    };
    let capacity = 1
        + usize::from(presentation.provider_http_status.is_some())
        + usize::from(presentation.provider_request_id.is_some())
        + usize::from(presentation.provider_error_type.is_some())
        + usize::from(reset.is_some())
        + additional_capacity;
    let mut segments = Vec::with_capacity(capacity);
    segments.push((presentation.subcode.as_str().to_owned(), FACT_RANK_SUBCODE));
    if let Some(status) = presentation.provider_http_status {
        segments.push((format!("HTTP {status}"), FACT_RANK_HTTP));
    }
    if let Some(request_id) = &presentation.provider_request_id {
        segments.push((
            format!("Request id: {}", short_request_id(request_id)),
            FACT_RANK_REQUEST,
        ));
    }
    if let Some(error_type) = &presentation.provider_error_type {
        segments.push((
            format!("Provider error type: {error_type}"),
            FACT_RANK_ERROR_TYPE,
        ));
    }
    if let Some(reset) = reset {
        segments.push((reset, FACT_RANK_RESET));
    }
    segments
}

/// [`error_fact_segments`] plus the trailing `actions: …` hint — the
/// transcript row's form, where the card's option list is not on screen
/// to carry the recovery vocabulary.
#[must_use]
pub fn error_fact_segments_with_actions(
    presentation: &ErrorPresentation,
    now_ms: Option<u64>,
) -> Vec<(String, u8)> {
    let mut segments = build_error_fact_segments(presentation, now_ms, 1);
    let mut actions = "actions: ".to_owned();
    push_error_actions(&mut actions, &presentation.allowed_actions);
    segments.push((actions, FACT_RANK_ACTIONS));
    segments
}

pub(crate) fn join_error_fact_segments(segments: &[(String, u8)]) -> String {
    let capacity = segments
        .iter()
        .map(|(segment, _)| segment.len())
        .sum::<usize>()
        + segments.len().saturating_sub(1) * " · ".len();
    let mut joined = String::with_capacity(capacity);
    for (index, (segment, _)) in segments.iter().enumerate() {
        if index > 0 {
            joined.push_str(" · ");
        }
        joined.push_str(segment);
    }
    joined
}

/// E8 visual pass: the human label for a bounded in-flight retry marker
/// (`TurnItem::Extension`), shared by the styled and plain renderers so
/// both surfaces speak one sentence. `Some` marks the kind as a QUIET
/// retry fact (dim ⟳ row — recovery in progress, never alarming);
/// unknown kinds return `None` and keep the generic `⋯` treatment.
#[must_use]
pub(crate) fn retry_marker_label(kind: &str, data: &serde_json::Value) -> Option<String> {
    let label = data.get("label").and_then(serde_json::Value::as_str);
    match kind {
        // The daemon's fallback marker carries its own sentence
        // ("provider hosted web tool rejected — using local web_fetch");
        // a one-time capability switch, not an attempt counter.
        "provider_tool_fallback" => Some(
            label
                .unwrap_or("provider tool rejected — using the local fallback")
                .to_owned(),
        ),
        "tool_json_repair" => {
            if let Some(label) = label {
                return Some(label.to_owned());
            }
            let tool = data
                .get("tool")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("tool");
            let mut composed = format!("malformed {tool} arguments — model asked to reissue");
            if let (Some(attempt), Some(max)) = (
                data.get("attempt").and_then(serde_json::Value::as_u64),
                data.get("max_attempts").and_then(serde_json::Value::as_u64),
            ) {
                composed.push_str(&format!(" (attempt {attempt}/{max})"));
            }
            Some(composed)
        }
        _ => None,
    }
}

/// Decode the durable image fact without projecting its action path.
#[must_use]
pub(crate) fn image_created(
    kind: &str,
    data: &serde_json::Value,
) -> Option<haider_protocol::image::ImageCreatedV1> {
    if kind != haider_protocol::image::IMAGE_CREATED_EXTENSION_KIND {
        return None;
    }
    serde_json::from_value(data.clone()).ok()
}

/// Styled and plain image rows share the session's path projection.
pub(crate) fn image_created_fact_with_context(
    kind: &str,
    data: &serde_json::Value,
    paths: &crate::toolview::PathContext,
) -> Option<(haider_protocol::image::ImageCreatedV1, String)> {
    let image = image_created(kind, data)?;
    let homes = paths
        .homes
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect::<Vec<_>>();
    let protected = haider_client::launch_origin::sanitize_origin_path_with_homes(
        Some(std::path::Path::new(&image.path)),
        &homes,
    )
    .map(|projection| {
        matches!(
            projection.kind,
            haider_client::launch_origin::OriginPathKind::Redacted
                | haider_client::launch_origin::OriginPathKind::HomeRelative
        )
    })
    .unwrap_or(true);
    let in_workspace = paths.workspace.as_deref().is_some_and(|root| {
        haider_client::launch_origin::workspace_relative_display(
            std::path::Path::new(&image.path),
            std::path::Path::new(root),
        )
        .is_some()
    });
    // A wire-relative label is useful when the client lacks workspace
    // metadata, but it cannot erase an account mask from a broad root.
    let display = if protected || in_workspace {
        paths.shorten(&image.path)
    } else {
        paths.shorten(&image.display_path)
    };
    let dimensions = match (image.width, image.height) {
        (Some(width), Some(height)) => format!(" · {width}×{height}"),
        _ => String::new(),
    };
    let kilobytes = image.byte_len.div_ceil(1024);
    let label = format!("🖼 image · {}{dimensions} · {kilobytes} KB", display);
    Some((image, label))
}

/// The fact line's request-id form: the first 8 chars, `…`-marked when
/// shortened. Support-grade full ids stay in the transcript string and
/// the journal.
fn short_request_id(request_id: &str) -> String {
    let mut characters = request_id.chars();
    let mut short: String = characters.by_ref().take(8).collect();
    if characters.next().is_some() {
        short.push('…');
    }
    short
}

/// The canonical flattened formatter for typed failures and the
/// plain/greppable authority. Shape: `{title} — {detail} [{subcode}] · HTTP {status} · Request id: {id}
/// · Provider error type: {provider type} · {resets in …} · actions: {…}` — provider facts additive after the
/// subcode (full request id here; the styled fact line shortens it), the
/// reset human-readable via the h/m/s vocabulary, absent facts dropping
/// their whole segment.
#[must_use]
pub fn format_error_presentation(presentation: &ErrorPresentation) -> String {
    let mut out = String::with_capacity(
        presentation.title.len()
            + presentation.detail.len()
            + presentation.subcode.as_str().len()
            + 32,
    );
    // Writing to a String is infallible; discard the Ok(()) result.
    let _ = write!(
        out,
        "{} — {} [{}]",
        presentation.title,
        presentation.detail,
        presentation.subcode.as_str()
    );
    if let Some(status) = presentation.provider_http_status {
        let _ = write!(out, " · HTTP {status}");
    }
    if let Some(request_id) = &presentation.provider_request_id {
        let _ = write!(out, " · Request id: {request_id}");
    }
    if let Some(error_type) = &presentation.provider_error_type {
        let _ = write!(out, " · Provider error type: {error_type}");
    }
    if let Some(retry_after) = presentation.retry_after_ms {
        out.push_str(" · ");
        out.push_str(&crate::format::fmt_reset_in(retry_after));
    }
    out.push_str(" · actions: ");
    push_error_actions(&mut out, &presentation.allowed_actions);
    // The TUI is an owner-local surface: unknown provider text is shown here
    // (never in exports or shareable output, which strip the field).
    if let Some(raw) = &presentation.provider_raw_detail {
        let _ = write!(
            out,
            " · {}: {raw}",
            haider_protocol::error::PROVIDER_RAW_DETAIL_LABEL
        );
    }
    out
}

fn push_error_actions(out: &mut String, actions: &[ErrorAction]) {
    for (index, action) in actions.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(error_action_word(*action));
    }
}

/// The sim's badge PULSE set, verbatim (tui.js:5558-5563:
/// `["WAITING", "STARTING", "PERMISSION", "EFFECT_UNKNOWN"]`) — and
/// nothing else: `IDLE_I` and `INPUT_REQUIRED` are outlined but
/// deliberately still. Keyed on the rendered label so the derived
/// `◔ WAITING · N subagents` badge pulses exactly like a run-state
/// WAITING (one vocabulary, tui.js:2815).
#[must_use]
pub fn badge_pulses(label: &str) -> bool {
    label.starts_with("◔ WAITING")
        || label.starts_with("◌ STARTING")
        || label.starts_with("? PERMISSION_REQUIRED")
        || label.starts_with("⌁ EFFECT_UNKNOWN")
}

/// Badge visual class — see [`SessionProjection::badge_tone`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BadgeTone {
    /// Plain IDLE — quiet dim outline (sim: dim ink, frame border).
    Idle,
    /// Notable-but-restful outline states — interrupted idle, waiting,
    /// starting, queued: gold outline.
    Restful,
    /// Active thinking/streaming work: gold fill.
    Active,
    /// Tool machinery: maroon fill.
    Tool,
    /// Context compaction: warn fill.
    Compacting,
    /// Needs-you (permission / input required): warn OUTLINE, never filled.
    Attention,
    /// Effect outcome unknown: err outline.
    EffectUnknown,
    /// Failure: err fill.
    Error,
}

fn wait_reason_label(reason: &WaitReason) -> String {
    match reason {
        WaitReason::NetworkUnavailable => "network unavailable".to_owned(),
        WaitReason::ProviderBackoff => "provider backoff".to_owned(),
        WaitReason::RateLimit => "rate limit".to_owned(),
        WaitReason::UsageLimit {
            until_ms,
            source,
            credit_offer: _,
            ..
        } => {
            let reset = until_ms.map_or_else(
                || "reset time unknown".to_owned(),
                |until| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| {
                            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                        });
                    crate::format::fmt_reset_in(until.saturating_sub(now))
                },
            );
            let estimate = if until_ms.is_some()
                && matches!(
                    source,
                    haider_protocol::state::LimitResetSource::RetryAfter
                        | haider_protocol::state::LimitResetSource::UsageMeter
                        | haider_protocol::state::LimitResetSource::MessageParse
                        | haider_protocol::state::LimitResetSource::Unknown
                ) {
                " estimated"
            } else {
                ""
            };
            format!("usage limit · {reset}{estimate} · Esc stop")
        }
        WaitReason::RemoteChild => "unsupported remote wait — local-only".to_owned(),
        WaitReason::LocalChild => "subagent".to_owned(),
        WaitReason::DeviceUnreachable => "unsupported device wait — local-only".to_owned(),
        WaitReason::BlockingHook => "hook".to_owned(),
        WaitReason::Dependency => "dependency".to_owned(),
        WaitReason::VerifyHold => "verify hold".to_owned(),
        WaitReason::VerifyQueue => "verify queue".to_owned(),
        WaitReason::WorkspaceSettlement => "workspace settlement".to_owned(),
        WaitReason::WorkspaceVerify => "workspace verify".to_owned(),
        WaitReason::Other { tag } => tag.clone(),
    }
}

fn verify_step_label(step: VerifyStep) -> &'static str {
    match step {
        VerifyStep::Check => "check",
        VerifyStep::Format => "format",
        VerifyStep::Test => "test",
    }
}

/// The first 8 hex of a graph template digest — enough to read in scrollback,
/// short enough for a note row.
fn graph_digest_short(digest: &str) -> &str {
    &digest[..digest.len().min(8)]
}

/// A bounded, single-line fragment of graph evidence/abandon detail for a note
/// row: newlines collapse to spaces and the tail is elided past 80 chars.
fn graph_detail_fragment(detail: &str) -> String {
    let flat = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in flat.chars() {
        if out.chars().count() >= 80 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "(no detail)".to_owned()
    } else {
        out
    }
}

fn graph_block_reason(reason: haider_protocol::graph::GraphBlockReason) -> &'static str {
    use haider_protocol::graph::GraphBlockReason;
    match reason {
        GraphBlockReason::RoundsExhausted => "attempts exhausted",
        GraphBlockReason::NoProgress => "no progress (repeated failure)",
        GraphBlockReason::HumanHold => "held for review",
    }
}

#[cfg(test)]
mod usage_wait_hint_tests {
    #[test]
    fn usage_wait_badge_preserves_stop_without_advertising_credit_approval() {
        for credit_offer in [false, true] {
            for until_ms in [None, Some(u64::MAX)] {
                let label =
                    super::wait_reason_label(&haider_protocol::state::WaitReason::UsageLimit {
                        until_ms,
                        window: "weekly".into(),
                        provider: "synthetic".into(),
                        account: "saved-account".into(),
                        source: haider_protocol::state::LimitResetSource::Unknown,
                        credit_offer,
                    });
                assert!(label.contains("usage limit"));
                assert!(label.contains("Esc stop"));
                assert!(!label.contains("/usage"));
                assert!(!label.contains("credit"));
            }
        }
    }
}
