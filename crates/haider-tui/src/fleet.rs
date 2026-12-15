//! The FLEET VIEW (slice 1) — a session-born, full-screen view of the
//! session's recursive subagent fleet, backed by the daemon's bounded
//! `session.fleet` snapshot (`session_fleet_v1`).
//!
//! Entry is SESSION-BORN, never a menu destination: under five tree nodes
//! the subagents panel keeps today's inline rows; at five or more the rows
//! collapse into ONE summary row (`⣿ N subagents · … · ⌥F fleet`), and ⌥F
//! or the row opens this view for the CURRENT session.
//!
//! Densities (mockup grammar, tui.js `FleetStage`):
//!
//! * ≤ [`GRID_THRESHOLD`] nodes at the current root — the depth-annotated
//!   tree LIST: state glyph · callsign · [`node_identity`]'s
//!   `model · provider` tail · task fragment · right-aligned
//!   `Nt · <tok> · ≈$<cost>` metrics (the S4 cost vocabulary: OAuth lanes
//!   stay the labeled `≈$` API-equivalent form, never a bare `$`);
//! * above it — the max-density GRID: one compact cell per DIRECT child,
//!   the agent's deterministic 8-bit matrix-dot pattern state-tinted, the
//!   callsign under the cell and [`node_identity_cell`]'s single fact under
//!   that. The switch is automatic; slice 1 ships no manual density toggle.
//!
//! IDENTITY IS NEVER INVENTED. A node renders only what the wire told it:
//! no model and no provider renders NEITHER, exactly as [`node_metric`]
//! drops a segment whose durable figure is absent and [`callsign`] falls
//! back to the opaque id rather than minting a name.
//!
//! Drill-down re-roots: ⏎ on a row/cell WITH children re-roots the view on
//! that subtree (the header shows the path), esc walks up one level, esc at
//! the root closes back to the session.
//!
//! Data: LIVE sessions re-read on the existing event cadence — the driver
//! chases one `session.fleet` read per applied-envelope burst while the
//! screen is open (single-flight, no new polling loop). Terminal sessions
//! render the durable snapshot once. A truncated snapshot renders an honest
//! footer row. Demo mode synthesizes the snapshot from the local chip tree
//! at open (the sim's session-born fleet), the same once-rendered shape as
//! a terminal session.

pub use haider_client::fleet::{
    FlatRow, ViewRollup, activities_summary, activity_glyph, callsign, child_marker, flatten,
    header_line, node_metric, rollup, state_glyph, truncation_footer,
};

use haider_protocol::ids::{AgentId, SessionId};
use haider_protocol::state::{LimitResetSource, WaitReason};
use haider_rpc::{
    FLEET_MAX_DEPTH, FLEET_MAX_NODES, FleetAgentStateWire, FleetMetricsTotalsWire, FleetNodeWire,
    FleetRollupWire, FleetStateCountsWire, SessionFleetSnapshot,
};

/// Above this many nodes in the CURRENT root's subtree the view auto-switches
/// to the max-density grid (mockup: `total > 20 ? "max" : "list"`).
pub const GRID_THRESHOLD: usize = 20;

/// At this many tree nodes the session panel collapses its per-chip rows
/// into the single fleet summary row.
pub const ENTRY_COLLAPSE: usize = 5;

/// The fleet view's state. The snapshot is daemon truth (live) or the
/// open-instant chip synthesis (demo); the drill stack re-roots by agent
/// id so a refreshed snapshot re-resolves the same subtree.
#[derive(Debug, Default)]
pub struct FleetView {
    pub snapshot: Option<SessionFleetSnapshot>,
    /// Drill path, outermost first. Empty = the whole-session root.
    pub stack: Vec<AgentId>,
    /// Selected row (list: flattened index) / cell (grid: child index).
    pub sel: usize,
    /// A live `session.fleet` read is outstanding for THIS screen.
    pub fetching: bool,
    /// The last read failed — rendered honestly, never a silent stale view.
    pub error: Option<String>,
    /// Grid geometry measured by RENDER (the layout authority — the
    /// `scroll_max` discipline): columns for ↑/↓ arithmetic.
    pub grid_cols: std::cell::Cell<usize>,
    /// Visible body rows measured by RENDER, for PgUp/PgDn.
    pub page_rows: std::cell::Cell<usize>,
    /// Owner 2026-08-16: a LEAF member's DETAIL frame — drilling a leaf
    /// opens its transcript/workflow page; esc closes it before popping
    /// the drill stack.
    pub detail: Option<AgentId>,
    /// The detail member's OWN child-graph status. `None` = no answer yet;
    /// `Some((session, None))` = answered honestly: no personal workflow.
    pub detail_graph: Option<(SessionId, Option<haider_protocol::graph::GraphStatus>)>,
    /// The member whose DESTROY is armed and awaiting its confirming press
    /// (the `ssh_remove_armed` precedent). VALUE-CARRYING on purpose: it
    /// names the agent, so a snapshot refreshed under the arm can never
    /// retarget the kill at whatever now occupies that row. Any navigation,
    /// and leaving the frame, disarms it.
    pub kill_armed: Option<AgentId>,
}

/// Which density the current root renders at. Derived, never stored —
/// slice 1 has no manual toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Density {
    List,
    Grid,
}

#[must_use]
pub fn density(subtree_nodes: usize) -> Density {
    if subtree_nodes > GRID_THRESHOLD {
        Density::Grid
    } else {
        Density::List
    }
}

fn find_in<'t>(nodes: &'t [FleetNodeWire], agent: &AgentId) -> Option<&'t FleetNodeWire> {
    for node in nodes {
        if &node.agent_id == agent {
            return Some(node);
        }
        if let Some(found) = find_in(&node.children, agent) {
            return Some(found);
        }
    }
    None
}

/// Resolve the drill stack against the snapshot: the sibling level at the
/// current root plus the resolved path nodes. A hop that no longer resolves
/// (the node left a refreshed snapshot) TRUNCATES the path there — the view
/// honestly falls back to the nearest surviving ancestor.
#[must_use]
pub fn resolve<'t>(
    snapshot: &'t SessionFleetSnapshot,
    stack: &[AgentId],
) -> (&'t [FleetNodeWire], Vec<&'t FleetNodeWire>) {
    let mut level: &'t [FleetNodeWire] = &snapshot.roots;
    let mut path = Vec::new();
    for agent in stack {
        match find_in(level, agent) {
            Some(node) => {
                path.push(node);
                level = &node.children;
            }
            None => break,
        }
    }
    (level, path)
}

/// Locate ONE node anywhere in a snapshot by agent id — the only way a
/// client is TOLD a member's own wire facts (its provider, among them).
#[must_use]
pub fn find_node<'t>(snapshot: &'t SessionFleetSnapshot, agent: &str) -> Option<&'t FleetNodeWire> {
    fn walk<'t>(nodes: &'t [FleetNodeWire], agent: &str) -> Option<&'t FleetNodeWire> {
        for node in nodes {
            if node.agent_id.as_str() == agent {
                return Some(node);
            }
            if let Some(found) = walk(&node.children, agent) {
                return Some(found);
            }
        }
        None
    }
    walk(&snapshot.roots, agent)
}

/// The deterministic 8-bit matrix-dot pattern (mockup `agent.matrix`):
/// an FNV-1a fold of the agent id, OR `0x42` so a pattern is never empty.
/// Same id → same pattern, forever — no randomness anywhere.
#[must_use]
pub fn matrix_bits(agent: &str) -> u8 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in agent.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let folded = (hash ^ (hash >> 8) ^ (hash >> 16) ^ (hash >> 32)) as u8;
    folded | 0x42
}

/// The 4×2 dot matrix as two 4-char terminal rows (bit 0 top-left,
/// row-major — the mockup's grid order): lit `●`, unlit `·`.
#[must_use]
pub fn matrix_rows(bits: u8) -> [String; 2] {
    let row = |offset: u8| {
        (0..4u8)
            .map(|bit| {
                if (bits >> (offset + bit)) & 1 == 1 {
                    '●'
                } else {
                    '·'
                }
            })
            .collect::<String>()
    };
    [row(0), row(4)]
}

/// A node's IDENTITY tail — `model · provider` — for the LIST density.
///
/// Each half renders only when the node carries it: a node with neither
/// renders NOTHING. This is [`node_metric`]'s law (a missing durable fact
/// DROPS its segment rather than printing a zero it does not know) and
/// [`callsign`]'s ("never a fabrication") applied to identity — the row
/// never guesses a model or a provider it was not told.
///
/// WIDTH-DEGRADATION LAW, borrowed whole from the composer rule
/// (`AppModel::composer_identity`): segments drop WHOLE, never truncated
/// mid-word. The provider drops first, then the model, then the tail.
/// The model outranks the provider because it is the fact the row exists
/// to carry; a node that knows ONLY its provider still shows it, because
/// a true half beats an empty line.
#[must_use]
pub fn node_identity(node: &FleetNodeWire, budget: usize) -> Option<String> {
    let model = node.model.as_deref().filter(|text| !text.is_empty());
    let provider = node.provider.as_deref().filter(|text| !text.is_empty());
    let mut candidates: Vec<String> = Vec::new();
    if let (Some(model), Some(provider)) = (model, provider) {
        candidates.push(format!("{model} · {provider}"));
    }
    match (model, provider) {
        (Some(model), _) => candidates.push(model.to_owned()),
        (None, Some(provider)) => candidates.push(provider.to_owned()),
        (None, None) => {}
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.chars().count() <= budget)
}

/// The GRID cell's identity line, rendered under the callsign.
///
/// A cell is [`crate::render::FLEET_CELL_W`] columns wide — it cannot hold
/// two facts, so it carries ONE: the model, or the provider when the node
/// has no model. Absent both, the line stays EMPTY (the grid then renders
/// byte-identically to a fleet that knows no identity at all).
///
/// Unlike the list tail this form TRUNCATES rather than dropping whole:
/// that is the grid's own established law — the callsign directly above it
/// is already cut to the same width. The cut is MARKED with `…` so a
/// clipped name can never be read as a whole one.
#[must_use]
pub fn node_identity_cell(node: &FleetNodeWire, width: usize) -> Option<String> {
    let fact = node
        .model
        .as_deref()
        .filter(|text| !text.is_empty())
        .or_else(|| node.provider.as_deref().filter(|text| !text.is_empty()))?;
    if width < 2 {
        return None;
    }
    if fact.chars().count() <= width {
        return Some(fact.to_owned());
    }
    let mut cut: String = fact.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    Some(cut)
}

/// The child run's typed usage reset, carried by the additive fleet field.
/// Generic `Waiting` nodes retain their existing task and metric display.
#[must_use]
pub fn node_limit_wait(node: &FleetNodeWire, now_ms: u64) -> Option<String> {
    let Some(WaitReason::UsageLimit {
        until_ms,
        window,
        provider,
        account,
        source,
        credit_offer: _,
    }) = node.limit_wait.as_ref()
    else {
        return None;
    };
    let reset = until_ms.map_or_else(
        || "reset time unknown".to_owned(),
        |until| {
            format!(
                "reset {} · {}",
                crate::render::local_reset_instant(until),
                crate::format::fmt_reset_in(until.saturating_sub(now_ms))
            )
        },
    );
    let estimate = if matches!(
        source,
        LimitResetSource::RetryAfter
            | LimitResetSource::UsageMeter
            | LimitResetSource::MessageParse
    ) {
        " · estimated"
    } else {
        ""
    };
    Some(format!("{provider}/{account} {window} · {reset}{estimate}"))
}

#[must_use]
pub fn node_limit_wait_short(node: &FleetNodeWire, now_ms: u64) -> Option<String> {
    let Some(WaitReason::UsageLimit {
        until_ms,
        window,
        account,
        ..
    }) = node.limit_wait.as_ref()
    else {
        return None;
    };
    let countdown = until_ms.map_or_else(
        || "reset unknown".to_owned(),
        |until| crate::format::fmt_reset_in(until.saturating_sub(now_ms)),
    );
    Some(format!("wait {account} {window} {countdown}"))
}

/// Any live node anywhere in the snapshot — the `animated()` gate for the
/// ◉ glyph / matrix pulse.
#[must_use]
pub fn has_live(snapshot: &SessionFleetSnapshot) -> bool {
    fn walk(nodes: &[FleetNodeWire]) -> bool {
        nodes
            .iter()
            .any(|node| node.state == FleetAgentStateWire::Live || walk(&node.children))
    }
    walk(&snapshot.roots)
}

// ---------------------------------------------------------------- entry ----

/// The chip panel's display state → the fleet state vocabulary, for the
/// entry summary row and the demo synthesis. `closed` is a cancellation in
/// flight; the working states are all LIVE; input-required is the user's
/// wait, so it joins `waiting` (the calm bucket).
#[must_use]
pub fn chip_fleet_state(chip: &crate::app::ChipModel) -> FleetAgentStateWire {
    use crate::script::ChipDisplayState as S;
    if chip.closed {
        return FleetAgentStateWire::Cancelled;
    }
    match chip.display_state() {
        S::Idle => FleetAgentStateWire::Queued,
        S::Thinking | S::Streaming | S::Running | S::Tool => FleetAgentStateWire::Live,
        S::InputRequired | S::Waiting => FleetAgentStateWire::Waiting,
        S::Done => FleetAgentStateWire::Done,
        S::Error => FleetAgentStateWire::Failed,
        S::Cancelled => FleetAgentStateWire::Cancelled,
    }
}

/// Rollup over the LOCAL chip tree — what the summary row replaces, so the
/// counts describe exactly the rows the panel would have drawn.
#[must_use]
pub fn entry_rollup(chips: &[crate::app::ChipModel]) -> ViewRollup {
    let mut roll = ViewRollup::default();
    for (depth, chip) in crate::app::flatten_chips(chips) {
        roll.total += 1;
        roll.max_depth = roll
            .max_depth
            .max(u32::try_from(depth + 1).unwrap_or(u32::MAX));
        match chip_fleet_state(chip) {
            FleetAgentStateWire::Queued => roll.queued += 1,
            FleetAgentStateWire::Live => roll.live += 1,
            FleetAgentStateWire::Waiting => roll.waiting += 1,
            FleetAgentStateWire::Done => roll.done += 1,
            FleetAgentStateWire::Failed => roll.failed += 1,
            FleetAgentStateWire::Cancelled => roll.cancelled += 1,
            _ => roll.unknown += 1,
        }
    }
    roll
}

/// The collapsed entry row (mockup tui.js:4562-4565):
/// `⣿ N subagents · a done · b live[ · …] · ⌥F fleet` — done and live
/// always named, the quieter buckets only when non-zero.
#[must_use]
pub fn entry_summary(roll: &ViewRollup) -> String {
    let mut out = format!(
        "{} subagents · {} done · {} live",
        roll.total, roll.done, roll.live
    );
    if roll.waiting > 0 {
        out.push_str(&format!(" · {} waiting", roll.waiting));
    }
    if roll.failed > 0 {
        out.push_str(&format!(" · {} failed", roll.failed));
    }
    if roll.queued > 0 {
        out.push_str(&format!(" · {} queued", roll.queued));
    }
    if roll.cancelled > 0 {
        out.push_str(&format!(" · {} cancelled", roll.cancelled));
    }
    out.push_str(" · ⌥F fleet");
    out
}

// ----------------------------------------------------------- synthesis ----

/// Demo-mode synthesis: the local chip tree as a fleet snapshot, built at
/// open (the sim's session-born fleet). Deterministic over the chips —
/// callsigns, tasks, metrics and states come straight from the panel's own
/// rows; nothing is invented. Live mode NEVER calls this: the daemon's
/// durable snapshot is the only truth there.
#[must_use]
pub fn snapshot_from_chips(
    chips: &[crate::app::ChipModel],
    session: &SessionId,
    now_ms: u64,
) -> SessionFleetSnapshot {
    fn node_of(
        chip: &crate::app::ChipModel,
        parent_session: &SessionId,
        parent_agent: Option<&AgentId>,
        depth: u32,
        now_ms: u64,
    ) -> FleetNodeWire {
        let session_id = chip.child_session.clone().map_or_else(
            || SessionId::new(format!("demo-{}", chip.agent)),
            SessionId::new,
        );
        let agent_id = AgentId::new(chip.agent.clone());
        let children = chip
            .children
            .iter()
            .map(|child| node_of(child, &session_id, Some(&agent_id), depth + 1, now_ms))
            .collect();
        // 973-activity-icons: the chip's own live tracker, at the open
        // instant (the render path re-reads the chip for live updates).
        let state = chip_fleet_state(chip);
        let terminal = matches!(
            state,
            FleetAgentStateWire::Done
                | FleetAgentStateWire::Failed
                | FleetAgentStateWire::Cancelled
        );
        let live_children = chip.children.iter().any(|child| {
            !matches!(
                chip_fleet_state(child),
                FleetAgentStateWire::Done
                    | FleetAgentStateWire::Failed
                    | FleetAgentStateWire::Cancelled
            )
        });
        let activity = (!terminal)
            .then(|| chip.activity.current(now_ms, live_children))
            .flatten();
        FleetNodeWire {
            agent_id,
            session_id,
            callsign: (!chip.callsign.is_empty()).then(|| chip.callsign.clone()),
            model: None,
            provider: None,
            task: chip.name.clone(),
            depth,
            parent_session_id: parent_session.clone(),
            parent_agent_id: parent_agent.cloned(),
            state,
            limit_wait: None,
            metrics: chip.metrics.clone(),
            activity,
            activities: chip.activity.used(),
            folded_children: 0,
            children,
        }
    }
    let roots: Vec<FleetNodeWire> = chips
        .iter()
        .map(|chip| node_of(chip, session, None, 1, now_ms))
        .collect();
    let roll = rollup(&roots);
    let flat = flatten(&roots);
    let mut elapsed_ms = 0_u64;
    let mut tool_attempts = 0_u64;
    let metrics_complete = flat.iter().all(|row| {
        row.node
            .metrics
            .as_ref()
            .is_some_and(|metrics| metrics.usage.is_some())
    }) && !flat.is_empty();
    for row in &flat {
        if let Some(metrics) = &row.node.metrics {
            elapsed_ms =
                elapsed_ms.saturating_add(crate::agent_metrics::elapsed_ms(metrics, now_ms));
            tool_attempts = tool_attempts.saturating_add(metrics.tool_attempts);
        }
    }
    let usage =
        crate::agent_metrics::aggregate(flat.iter().filter_map(|row| row.node.metrics.as_ref()))
            .and_then(|aggregate| aggregate.usage);
    let states = FleetStateCountsWire {
        queued: u32::try_from(roll.queued).unwrap_or(u32::MAX),
        live: u32::try_from(roll.live).unwrap_or(u32::MAX),
        waiting: u32::try_from(roll.waiting).unwrap_or(u32::MAX),
        done: u32::try_from(roll.done).unwrap_or(u32::MAX),
        failed: u32::try_from(roll.failed).unwrap_or(u32::MAX),
        cancelled: u32::try_from(roll.cancelled).unwrap_or(u32::MAX),
    };
    SessionFleetSnapshot {
        session_id: session.clone(),
        generated_at_ms: now_ms,
        node_limit: FLEET_MAX_NODES,
        depth_limit: FLEET_MAX_DEPTH,
        rollup: FleetRollupWire {
            node_count: u32::try_from(roll.total).unwrap_or(u32::MAX),
            states,
            max_depth: roll.max_depth,
            metrics: FleetMetricsTotalsWire {
                elapsed_ms,
                tool_attempts,
                usage,
            },
            metrics_complete,
            complete: true,
        },
        roots,
        truncated: false,
    }
}

// ---------------------------------------------------------------- plain ----

/// Plain parity for the fleet screen — the same information as the styled
/// surface in honest UTF-8 lines: crumb path, the rollup header, one line
/// per node in tree order (BOTH densities carry the list grammar — plain
/// has no grid geometry, the information is what must survive), and the
/// truncation footer.
#[must_use]
pub fn fleet_plain(model: &crate::app::AppModel) -> String {
    let view = &model.fleet;
    let mut out = String::from("FLEET — ");
    out.push_str(model.display_name());
    out.push_str(" › fleet");
    if let Some(snapshot) = &view.snapshot {
        let (level, path) = resolve(snapshot, &view.stack);
        for node in &path {
            out.push_str(" › ");
            out.push_str(callsign(node));
        }
        out.push('\n');
        out.push_str(&header_line(&rollup(level)));
        out.push('\n');
        for row in flatten(level) {
            out.push_str("  ");
            out.push_str(&" │ ".repeat(row.rel_depth));
            out.push_str(state_glyph(row.node.state));
            out.push(' ');
            // 973-activity-icons: plain is the screen-reader/NO_COLOR
            // surface — activity always renders as its TEXT label here
            // (unless icons are off).
            if model.activity_display != haider_protocol::activity::ActivityDisplay::Off
                && let Some(label) = model
                    .node_activity(row.node)
                    .and_then(|kind| haider_protocol::activity::ActivityDisplay::Text.glyph(kind))
            {
                out.push_str(label);
                out.push(' ');
            }
            out.push_str(callsign(row.node));
            if let Some(marker) = child_marker(row.node) {
                out.push(' ');
                out.push_str(&marker);
            }
            // Plain carries the identity UNBUDGETED — plain parity is about
            // information, not geometry, so nothing degrades here.
            if let Some(identity) = node_identity(row.node, usize::MAX) {
                out.push_str(" · ");
                out.push_str(&identity);
            }
            if !row.node.task.is_empty() {
                out.push_str(" — ");
                out.push_str(&row.node.task);
            }
            if let Some(wait) = node_limit_wait(row.node, model.clock_ms) {
                out.push_str(" · ");
                out.push_str(&wait);
            }
            let metric = node_metric(row.node);
            if !metric.is_empty() {
                out.push_str(" · ");
                out.push_str(&metric);
            }
            out.push('\n');
        }
        if let Some(footer) = truncation_footer(snapshot) {
            out.push_str(&footer);
            out.push('\n');
        }
    } else {
        out.push('\n');
        if let Some(error) = &view.error {
            out.push_str(&format!("✗ fleet read failed — {error}\n"));
        } else if view.fetching {
            out.push_str("fetching fleet…\n");
        } else {
            out.push_str("no fleet — this session has no subagents\n");
        }
    }
    out
}
