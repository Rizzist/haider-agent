//! Error taxonomy: stable codes, explicit retryability, structured details.
//! Headless exit codes map from these (documented in haider-cli).

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const SUBCODE_LIMIT: usize = 64;
const TITLE_LIMIT: usize = 96;
const DETAIL_LIMIT: usize = 512;
const REQUEST_ID_LIMIT: usize = 128;
const PROVIDER_ERROR_TYPE_LIMIT: usize = 128;
const PROVIDER_RAW_DETAIL_LIMIT: usize = 2048;

/// Fixed public detail suffix used whenever provider prose matched no known
/// template (see `haider-provider`'s `error_templates`). Provider prose is
/// untrusted and may echo account data, so shareable surfaces show the
/// provider-class default explanation plus this notice instead.
pub const PROVIDER_DETAIL_WITHHELD: &str = "details withheld";

/// JSON key of [`ErrorPresentation::provider_raw_detail`]. Shareable
/// projections remove every occurrence with [`strip_local_only_fields`].
pub const PROVIDER_RAW_DETAIL_FIELD: &str = "provider_raw_detail";

/// Where a consumer of `RunFailed` sends it, for the provider raw-detail
/// policy (ruling 2). See [`RUN_FAILED_CONSUMERS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunFailedSurface {
    /// Producer or owner-local consumer (journal, TUI, CLI print, owner-UID
    /// RPC frames): `provider_raw_detail` may be present.
    OwnerLocal,
    /// Reads only codes, message or `title`/`detail` (never the raw field),
    /// including model-/peer-visible projections.
    PublicFieldsOnly,
    /// Serializes the presentation to a shareable place; it strips the raw
    /// field, proven by the named regression test.
    ShareableStripped(&'static str),
}

/// Registry of every production file that consumes or produces `RunFailed`
/// (`EventPayload::RunFailed` or a `"run_failed"` payload tag). A protocol
/// test scans the workspace and fails when a file is missing here, so a new
/// surface cannot be added without classifying it; every
/// `ShareableStripped` entry names an existing regression test.
pub const RUN_FAILED_CONSUMERS: &[(&str, RunFailedSurface)] = &[
    (
        "crates/haider-cli/src/export.rs",
        RunFailedSurface::ShareableStripped("every_export_format_strips_owner_local_provider_text"),
    ),
    (
        "crates/haider-cli/src/run.rs",
        RunFailedSurface::ShareableStripped(
            "owner_local_provider_detail_is_stripped_from_shareable_projections",
        ),
    ),
    (
        "crates/haider-client/src/headless.rs",
        RunFailedSurface::ShareableStripped("replay_ledgers_strip_owner_local_provider_detail"),
    ),
    (
        "crates/haider-core/src/actor.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-core/src/task_outcome.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-daemon/src/completion.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-daemon/src/delegation.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-daemon/src/mobile_transport/chat_bridge.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-daemon/src/pipe_native.rs",
        RunFailedSurface::ShareableStripped(
            "sidecar_error_rows_never_carry_owner_local_provider_text",
        ),
    ),
    (
        "crates/haider-daemon/src/runtime.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-daemon/src/session_hub/actor.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-daemon/src/turn_recovery.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-daemon/src/worker.rs",
        RunFailedSurface::ShareableStripped(
            "failed_manual_compaction_under_lockdown_journals_templates_only",
        ),
    ),
    (
        "crates/haider-protocol/src/completion.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-protocol/src/error.rs",
        RunFailedSurface::ShareableStripped(
            "provider_raw_detail_is_local_only_and_strippable_everywhere",
        ),
    ),
    (
        "crates/haider-protocol/src/pipe.rs",
        RunFailedSurface::ShareableStripped(
            "sidecar_error_rows_never_carry_owner_local_provider_text",
        ),
    ),
    (
        "crates/haider-protocol/src/transcript.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-store/src/event_store.rs",
        RunFailedSurface::OwnerLocal,
    ),
    (
        "crates/haider-store/src/usage_ledger.rs",
        RunFailedSurface::PublicFieldsOnly,
    ),
    (
        "crates/haider-tui/src/projection.rs",
        RunFailedSurface::OwnerLocal,
    ),
];

/// Human label every owner-local renderer (CLI print, TUI) uses for
/// [`ErrorPresentation::provider_raw_detail`].
pub const PROVIDER_RAW_DETAIL_LABEL: &str = "Provider detail (local only)";

/// Stable, bounded machine-readable reason carried to every presentation
/// surface. Values are lowercase ASCII kebab tokens; invalid producer input
/// is normalized rather than copied verbatim into a journal or renderer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ErrorSubcode(String);

impl ErrorSubcode {
    #[must_use]
    pub fn new(value: impl AsRef<str>) -> Self {
        let mut normalized = String::with_capacity(value.as_ref().len().min(SUBCODE_LIMIT));
        let mut last_was_dash = false;
        for byte in value.as_ref().bytes() {
            let next = match byte {
                b'a'..=b'z' | b'0'..=b'9' => Some(char::from(byte)),
                b'A'..=b'Z' => Some(char::from(byte.to_ascii_lowercase())),
                b'-' | b'_' | b' ' if !normalized.is_empty() && !last_was_dash => Some('-'),
                _ => None,
            };
            let Some(next) = next else { continue };
            if normalized.len() + next.len_utf8() > SUBCODE_LIMIT {
                break;
            }
            last_was_dash = next == '-';
            normalized.push(next);
        }
        while normalized.ends_with('-') {
            normalized.pop();
        }
        if normalized.is_empty() {
            normalized.push_str("unknown-error");
        }
        Self(normalized)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ErrorSubcode {
    fn default() -> Self {
        Self::new("unknown-error")
    }
}

impl Serialize for ErrorSubcode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorSubcode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Where the user-visible failure can be repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Turn,
    Session,
    Profile,
    Account,
    Tool,
}

/// Server-enumerated recovery vocabulary. Clients render only these actions;
/// they never infer a button by parsing provider prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorAction {
    Retry,
    Relogin,
    Reimport,
    EditKey,
    SwitchAccount,
    TopUp,
    Wait,
    ChooseModel,
    ContactAdmin,
    ContinuePartial,
    RetryFresh,
    Reconnect,
    None,
}

/// One safe presentation contract shared by durable run failures, failed tool
/// results, menus, RPC replay, headless output, and interactive clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorPresentation {
    pub subcode: ErrorSubcode,
    pub title: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    /// Relative delay supplied by the provider, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// Absolute Unix reset time derived from the provider delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<u64>,
    /// Elapsed wait when a local provider transport budget fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_within_ms: Option<u64>,
    /// Exact local provider transport-phase budget selected for the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,
    /// Typed loop-guard details of a `loop_limit` failure (v0.0.973).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_limit: Option<crate::loop_guard::LoopLimitV1>,
    pub scope: ErrorScope,
    pub allowed_actions: Vec<ErrorAction>,
    /// Provider's own error category, when its response supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error_type: Option<String>,
    /// OWNER-LOCAL ONLY. The provider's raw error text when it matched no
    /// known template (credentials already redacted, control and bidi
    /// characters removed, bounded). It is kept in the owner's local journal
    /// and shown by owner-local renderers (TUI, CLI print output). Every
    /// shareable surface — `haider export` (masked or not), headless
    /// `--output json|jsonl` and the SDK result, masked `session item`,
    /// recovery menus, model/provider-visible text and lockdown turns —
    /// removes it ([`Self::strip_local_only`] / [`strip_local_only_fields`])
    /// and shows `detail` (the provider-class default + "details withheld").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_raw_detail: Option<String>,
}

impl ErrorPresentation {
    #[must_use]
    pub fn new(
        subcode: impl AsRef<str>,
        title: impl AsRef<str>,
        detail: impl AsRef<str>,
        scope: ErrorScope,
        allowed_actions: impl IntoIterator<Item = ErrorAction>,
    ) -> Self {
        let mut seen_actions = 0_u16;
        let mut allowed_actions =
            allowed_actions
                .into_iter()
                .fold(Vec::new(), |mut actions, action| {
                    let bit = error_action_bit(action);
                    if actions.len() < 16 && seen_actions & bit == 0 {
                        seen_actions |= bit;
                        actions.push(action);
                    }
                    actions
                });
        if allowed_actions.len() > 1 {
            allowed_actions.retain(|action| *action != ErrorAction::None);
        }
        if allowed_actions.is_empty() {
            allowed_actions.push(ErrorAction::None);
        }
        let title = bounded_public_text(title.as_ref(), TITLE_LIMIT);
        let detail = bounded_public_text(detail.as_ref(), DETAIL_LIMIT);
        Self {
            subcode: ErrorSubcode::new(subcode),
            title: if title.trim().is_empty() {
                "Something went wrong".into()
            } else {
                title
            },
            detail: if detail.trim().is_empty() {
                "The operation failed without a typed reason.".into()
            } else {
                detail
            },
            provider_http_status: None,
            provider_request_id: None,
            retry_after_ms: None,
            reset_at_ms: None,
            opened_within_ms: None,
            budget_ms: None,
            loop_limit: None,
            scope,
            allowed_actions,
            provider_error_type: None,
            provider_raw_detail: None,
        }
    }

    #[must_use]
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.provider_http_status = Some(status);
        self
    }

    #[must_use]
    pub fn with_request_id(mut self, request_id: Option<&str>) -> Self {
        self.provider_request_id = request_id
            .map(|value| bounded_public_text(value, REQUEST_ID_LIMIT))
            .filter(|value| !value.is_empty());
        self
    }

    #[must_use]
    pub fn with_provider_error_type(mut self, error_type: Option<&str>) -> Self {
        self.provider_error_type = error_type
            .map(|value| bounded_public_text(value, PROVIDER_ERROR_TYPE_LIMIT).replace('\n', " "))
            .filter(|value| !value.trim().is_empty());
        self
    }

    /// Attaches the owner-local raw provider text. Newlines and tabs preserve
    /// stack frames; other control characters become spaces and invisible/bidi
    /// formatting characters are dropped. The result is bounded.
    #[must_use]
    pub fn with_provider_raw_detail(mut self, raw: Option<&str>) -> Self {
        self.provider_raw_detail = raw
            .map(local_raw_text)
            .filter(|value| !value.trim().is_empty());
        self
    }

    /// Removes every owner-local-only field before the presentation reaches
    /// a shareable surface (export, headless/SDK output, menus, lockdown).
    pub fn strip_local_only(&mut self) {
        self.provider_raw_detail = None;
    }

    #[must_use]
    pub fn with_retry_after(mut self, retry_after_ms: Option<u64>, now_ms: u64) -> Self {
        self.retry_after_ms = retry_after_ms;
        self.reset_at_ms = retry_after_ms.and_then(|delay| now_ms.checked_add(delay));
        self
    }

    #[must_use]
    pub fn with_timeout_budget(mut self, opened_within_ms: u64, budget_ms: u64) -> Self {
        self.opened_within_ms = Some(opened_within_ms);
        self.budget_ms = Some(budget_ms);
        self
    }

    #[must_use]
    pub fn with_loop_limit(mut self, loop_limit: crate::loop_guard::LoopLimitV1) -> Self {
        self.loop_limit = Some(loop_limit);
        self
    }
}

const fn error_action_bit(action: ErrorAction) -> u16 {
    1 << match action {
        ErrorAction::Retry => 0,
        ErrorAction::Relogin => 1,
        ErrorAction::Reimport => 2,
        ErrorAction::EditKey => 3,
        ErrorAction::SwitchAccount => 4,
        ErrorAction::TopUp => 5,
        ErrorAction::Wait => 6,
        ErrorAction::ChooseModel => 7,
        ErrorAction::ContactAdmin => 8,
        ErrorAction::ContinuePartial => 9,
        ErrorAction::RetryFresh => 10,
        ErrorAction::None => 11,
        ErrorAction::Reconnect => 12,
    }
}

#[derive(Deserialize)]
struct RawErrorPresentation {
    #[serde(default)]
    subcode: ErrorSubcode,
    #[serde(default)]
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    provider_http_status: Option<u16>,
    #[serde(default)]
    provider_request_id: Option<String>,
    #[serde(default)]
    retry_after_ms: Option<u64>,
    #[serde(default)]
    reset_at_ms: Option<u64>,
    #[serde(default)]
    opened_within_ms: Option<u64>,
    #[serde(default)]
    budget_ms: Option<u64>,
    /// Kept raw so an unknown future `loop` kind never rejects the whole
    /// presentation; it is dropped instead.
    #[serde(default)]
    loop_limit: Option<serde_json::Value>,
    #[serde(default)]
    scope: Option<ErrorScope>,
    #[serde(default)]
    allowed_actions: Vec<ErrorAction>,
    #[serde(default)]
    provider_error_type: Option<String>,
    #[serde(default)]
    provider_raw_detail: Option<String>,
}

impl<'de> Deserialize<'de> for ErrorPresentation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawErrorPresentation::deserialize(deserializer)?;
        let mut presentation = Self::new(
            raw.subcode.as_str(),
            raw.title,
            raw.detail,
            raw.scope.unwrap_or(ErrorScope::Turn),
            raw.allowed_actions,
        );
        presentation.provider_http_status = raw.provider_http_status;
        presentation.provider_request_id = raw
            .provider_request_id
            .map(|value| bounded_public_text(&value, REQUEST_ID_LIMIT))
            .filter(|value| !value.is_empty());
        presentation = presentation.with_provider_error_type(raw.provider_error_type.as_deref());
        presentation = presentation.with_provider_raw_detail(raw.provider_raw_detail.as_deref());
        presentation.retry_after_ms = raw.retry_after_ms;
        presentation.reset_at_ms = raw.reset_at_ms;
        presentation.opened_within_ms = raw.opened_within_ms;
        presentation.budget_ms = raw.budget_ms;
        presentation.loop_limit = raw
            .loop_limit
            .and_then(|value| serde_json::from_value(value).ok());
        Ok(presentation)
    }
}

impl Default for ErrorPresentation {
    fn default() -> Self {
        Self::new(
            "unknown-error",
            "Something went wrong",
            "The operation failed without a typed reason.",
            ErrorScope::Turn,
            [ErrorAction::None],
        )
    }
}

fn local_raw_text(value: &str) -> String {
    let cleaned = neutralize_local_text(value);
    cleaned
        .trim()
        .chars()
        .scan(0usize, |size, character| {
            *size = size.saturating_add(character.len_utf8());
            (*size <= PROVIDER_RAW_DETAIL_LIMIT).then_some(character)
        })
        .collect()
}

/// The character cleanup applied to owner-local raw provider text, without
/// the length bound: newline and tab are retained for stack frames, other
/// control characters become spaces, and invisible/bidi formatting characters
/// are dropped. Redactors run on this form first so
/// that a zero-width character cannot split a value past them and then be
/// removed here, rejoining it.
#[must_use]
pub fn neutralize_local_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| !invisible_format_character(*character))
        .map(|character| {
            if character.is_control() && character != '\n' && character != '\t' {
                ' '
            } else {
                character
            }
        })
        .collect()
}

const fn invisible_format_character(character: char) -> bool {
    // Unicode Default_Ignorable_Code_Point (4,174 scalars), including
    // reserved tag/variation-selector ranges. Source: DerivedCoreProperties.
    matches!(
        character,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Removes every [`PROVIDER_RAW_DETAIL_FIELD`] from a JSON value (at any
/// depth) and returns the first removed text. Shareable projections of raw
/// journal payloads (headless JSON/JSONL, SDK results, exports) call this so
/// owner-local provider text never leaves the machine through them.
pub fn strip_local_only_fields(value: &mut serde_json::Value) -> Option<String> {
    let mut first = None;
    strip_local_only_fields_into(value, &mut first);
    first
}

fn strip_local_only_fields_into(value: &mut serde_json::Value, first: &mut Option<String>) {
    match value {
        serde_json::Value::Object(fields) => {
            if let Some(removed) = fields.remove(PROVIDER_RAW_DETAIL_FIELD)
                && first.is_none()
                && let serde_json::Value::String(text) = removed
            {
                *first = Some(text);
            }
            for child in fields.values_mut() {
                strip_local_only_fields_into(child, first);
            }
        }
        serde_json::Value::Array(values) => {
            for child in values {
                strip_local_only_fields_into(child, first);
            }
        }
        _ => {}
    }
}

fn bounded_public_text(value: &str, limit: usize) -> String {
    let mut bounded = String::with_capacity(value.len().min(limit));
    for character in value.chars() {
        let sanitized = if character.is_control() && character != '\n' {
            ' '
        } else {
            character
        };
        if bounded.len().saturating_add(sanitized.len_utf8()) > limit {
            break;
        }
        bounded.push(sanitized);
    }
    bounded
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HaiderError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<ErrorPresentation>,
}

impl std::fmt::Display for HaiderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HaiderError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    // usage / client
    InvalidArgument,
    UnknownMethod,
    ProtocolMismatch,
    // auth / accounts
    Unauthorized,
    CredentialMissing,
    CredentialLimited,
    // session / run lifecycle
    SessionNotFound,
    RunNotActive,
    TooLate,
    MenuNotFound,
    MenuAlreadyAnswered,
    SingleWriterViolation,
    Busy,
    RevisionConflict,
    LoopLimit,
    /// Logical request hard cap reached; the durable budget marker supplies
    /// a same-session continuation handle instead of a fresh retry.
    RequestBudgetExceeded,
    WorkflowUnfinished,
    /// The model explicitly reported task failure through the typed tool surface.
    TaskFailed,
    GraphAlreadyActive,
    GraphNotActive,
    GraphWrongNode,
    /// A prompt-fork cut cannot yet be resolved at a stable idle boundary.
    ForkCutUnstable,
    /// The session's stored workspace root is missing or unusable.
    WorkspaceUnavailable,
    // providers
    ProviderError,
    ProviderTimeout,
    VisionUnsupported,
    // storage
    StoreCorrupt,
    StoreLocked,
    StoreFull,
    StoreReadOnly,
    StoreUnavailable,
    // effects / permissions
    PermissionDenied,
    EffectUnknownOutcome,
    // internal
    Internal,
    /// A daemon-enforced headless run budget reached its durable limit.
    BudgetExhausted,
    /// The logical provider request exhausted its last-progress idle budget.
    IdleTimeout,
    /// Forward-compat catch-all: unknown codes from newer peers land here.
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// Stable snake-case name used by protocol-facing text projections.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::UnknownMethod => "unknown_method",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::Unauthorized => "unauthorized",
            Self::CredentialMissing => "credential_missing",
            Self::CredentialLimited => "credential_limited",
            Self::SessionNotFound => "session_not_found",
            Self::RunNotActive => "run_not_active",
            Self::TooLate => "too_late",
            Self::MenuNotFound => "menu_not_found",
            Self::MenuAlreadyAnswered => "menu_already_answered",
            Self::SingleWriterViolation => "single_writer_violation",
            Self::Busy => "busy",
            Self::RevisionConflict => "revision_conflict",
            Self::LoopLimit => "loop_limit",
            Self::RequestBudgetExceeded => "request_budget_exceeded",
            Self::WorkflowUnfinished => "workflow_unfinished",
            Self::TaskFailed => "task_failed",
            Self::GraphAlreadyActive => "graph_already_active",
            Self::GraphNotActive => "graph_not_active",
            Self::GraphWrongNode => "graph_wrong_node",
            Self::ForkCutUnstable => "fork_cut_unstable",
            Self::WorkspaceUnavailable => "workspace_unavailable",
            Self::ProviderError => "provider_error",
            Self::ProviderTimeout => "provider_timeout",
            Self::IdleTimeout => "idle_timeout",
            Self::VisionUnsupported => "vision_unsupported",
            Self::StoreCorrupt => "store_corrupt",
            Self::StoreLocked => "store_locked",
            Self::StoreFull => "store_full",
            Self::StoreReadOnly => "store_read_only",
            Self::StoreUnavailable => "store_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::EffectUnknownOutcome => "effect_unknown_outcome",
            Self::Internal => "internal",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Unknown => "unknown",
        }
    }

    /// Stable kebab-case form used by [`ErrorPresentation::subcode`].
    #[must_use]
    pub const fn as_subcode(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid-argument",
            Self::UnknownMethod => "unknown-method",
            Self::ProtocolMismatch => "protocol-mismatch",
            Self::Unauthorized => "unauthorized",
            Self::CredentialMissing => "credential-missing",
            Self::CredentialLimited => "credential-limited",
            Self::SessionNotFound => "session-not-found",
            Self::RunNotActive => "run-not-active",
            Self::TooLate => "too-late",
            Self::MenuNotFound => "menu-not-found",
            Self::MenuAlreadyAnswered => "menu-already-answered",
            Self::SingleWriterViolation => "single-writer-violation",
            Self::Busy => "busy",
            Self::RevisionConflict => "revision-conflict",
            Self::LoopLimit => "loop-limit",
            Self::RequestBudgetExceeded => "request-budget-exceeded",
            Self::WorkflowUnfinished => "workflow-unfinished",
            Self::TaskFailed => "task-failed",
            Self::GraphAlreadyActive => "graph-already-active",
            Self::GraphNotActive => "graph-not-active",
            Self::GraphWrongNode => "graph-wrong-node",
            Self::ForkCutUnstable => "fork-cut-unstable",
            Self::WorkspaceUnavailable => "workspace-unavailable",
            Self::ProviderError => "provider-error",
            Self::ProviderTimeout => "provider-timeout",
            Self::IdleTimeout => "idle-timeout",
            Self::VisionUnsupported => "vision-unsupported",
            Self::StoreCorrupt => "store-corrupt",
            Self::StoreLocked => "store-locked",
            Self::StoreFull => "store-full",
            Self::StoreReadOnly => "store-read-only",
            Self::StoreUnavailable => "store-unavailable",
            Self::PermissionDenied => "permission-denied",
            Self::EffectUnknownOutcome => "effect-unknown-outcome",
            Self::Internal => "internal",
            Self::BudgetExhausted => "budget-exhausted",
            Self::Unknown => "unknown",
        }
    }
}

impl HaiderError {
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            details: None,
            presentation: None,
        }
    }

    #[must_use]
    pub fn with_presentation(mut self, presentation: ErrorPresentation) -> Self {
        self.presentation = Some(presentation);
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn error_presentation_deserialize_rebounds_utf8_and_actions() {
        let input = serde_json::json!({
            "subcode": "UPPER unsafe value",
            "title": "🦀".repeat(100),
            "detail": "secret\u{0000}".repeat(600),
            "provider_request_id": "🦀".repeat(100),
            "scope": "account",
            "allowed_actions": ["retry", "retry", "none"]
        });
        let presentation: ErrorPresentation =
            serde_json::from_value(input).expect("bounded presentation");
        assert!(presentation.title.len() <= TITLE_LIMIT);
        assert!(presentation.detail.len() <= DETAIL_LIMIT);
        assert!(presentation.provider_request_id.as_ref().unwrap().len() <= REQUEST_ID_LIMIT);
        assert_eq!(presentation.subcode.as_str(), "upper-unsafe-value");
        assert_eq!(presentation.allowed_actions, vec![ErrorAction::Retry]);
        assert!(!presentation.detail.contains('\0'));
    }

    #[test]
    fn loop_limit_details_are_typed_additive_and_tolerant() {
        use crate::loop_guard::LoopLimitV1;
        let plain = ErrorPresentation::default();
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("loop_limit")
                .is_none(),
            "absent details keep the pre-973 shape"
        );
        let details = LoopLimitV1::RepeatedActions {
            repeated_calls: 200,
            suspect_after: 100,
            stop_after_suspected: 100,
        };
        let presentation = ErrorPresentation::default().with_loop_limit(details);
        let value = serde_json::to_value(&presentation).unwrap();
        assert_eq!(value["loop_limit"]["loop"], "repeated_actions");
        assert_eq!(value["loop_limit"]["repeated_calls"], 200);
        let back: ErrorPresentation = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back.loop_limit, Some(details));
        let mut future = value;
        future["loop_limit"] = serde_json::json!({"loop": "future_guard", "n": 1});
        let tolerated: ErrorPresentation = serde_json::from_value(future).unwrap();
        assert_eq!(tolerated.loop_limit, None);
        assert_eq!(tolerated.title, presentation.title);
    }

    #[test]
    fn error_presentation_never_exposes_empty_public_copy() {
        let presentation = ErrorPresentation::new(
            "provider-error",
            "\n",
            "",
            ErrorScope::Turn,
            std::iter::empty(),
        );
        assert!(!presentation.title.trim().is_empty());
        assert!(!presentation.detail.trim().is_empty());
        assert_eq!(presentation.allowed_actions, vec![ErrorAction::None]);
    }

    #[test]
    fn provider_timeout_budget_survives_the_durable_presentation_wire() {
        let presentation = ErrorPresentation::new(
            "provider-timeout",
            "Provider request timed out",
            "The response did not open.",
            ErrorScope::Turn,
            [ErrorAction::Retry],
        )
        .with_timeout_budget(60_000, 60_000);
        let encoded = serde_json::to_value(&presentation).expect("serialize timeout telemetry");
        assert_eq!(encoded["opened_within_ms"], 60_000);
        assert_eq!(encoded["budget_ms"], 60_000);
        let decoded: ErrorPresentation =
            serde_json::from_value(encoded).expect("deserialize timeout telemetry");
        assert_eq!(decoded.opened_within_ms, Some(60_000));
        assert_eq!(decoded.budget_ms, Some(60_000));
    }

    #[test]
    fn workflow_unfinished_has_stable_typed_wire_names() {
        assert_eq!(
            ErrorCode::WorkflowUnfinished.as_str(),
            "workflow_unfinished"
        );
        assert_eq!(
            ErrorCode::WorkflowUnfinished.as_subcode(),
            "workflow-unfinished"
        );
        assert_eq!(
            serde_json::to_value(ErrorCode::WorkflowUnfinished).expect("serialize code"),
            serde_json::json!("workflow_unfinished")
        );
    }

    #[test]
    fn provider_raw_detail_is_local_only_and_strippable_everywhere() {
        let presentation = ErrorPresentation::new(
            "permission-denied",
            "Provider access denied",
            "The active account is not allowed to make this request. · details withheld",
            ErrorScope::Account,
            [ErrorAction::SwitchAccount],
        )
        .with_provider_raw_detail(Some("Denied for org quillmere\u{202e}\u{0007}\nretry"));
        let raw = presentation.provider_raw_detail.clone().expect("raw kept");
        assert_eq!(raw, "Denied for org quillmere \nretry");
        let frames = ErrorPresentation::new("x", "t", "d", ErrorScope::Turn, [ErrorAction::None])
            .with_provider_raw_detail(Some(
                "java.lang.Exception\n\tat Foo.bar(Foo.java:10)\r\0end",
            ));
        assert_eq!(
            frames.provider_raw_detail.as_deref(),
            Some("java.lang.Exception\n\tat Foo.bar(Foo.java:10)  end")
        );
        let mut payload = serde_json::json!({
            "type": "run_failed",
            "presentation": presentation,
            "nested": [{"menu": {"presentation": {"provider_raw_detail": "second"}}}],
        });
        let decoded: ErrorPresentation =
            serde_json::from_value(payload["presentation"].clone()).expect("round trip");
        assert_eq!(decoded.provider_raw_detail.as_deref(), Some(raw.as_str()));
        // Every occurrence is removed; one of them is returned.
        assert!(strip_local_only_fields(&mut payload).is_some());
        let text = payload.to_string();
        assert!(
            !text.contains("quillmere") && !text.contains("second"),
            "{text}"
        );
        let mut stripped = decoded;
        stripped.strip_local_only();
        assert!(stripped.provider_raw_detail.is_none());
        let long = ErrorPresentation::new("x", "t", "d", ErrorScope::Turn, [ErrorAction::None])
            .with_provider_raw_detail(Some(&"🦀".repeat(4096)));
        assert!(long.provider_raw_detail.expect("bounded").len() <= PROVIDER_RAW_DETAIL_LIMIT);
    }

    /// Registry guard: every production source file that references
    /// `RunFailed` is classified in [`RUN_FAILED_CONSUMERS`], and every
    /// shareable entry's regression test exists in the workspace.
    #[test]
    fn run_failed_consumer_registry_is_complete() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace root");
        let mut sources = Vec::new();
        let mut stack = vec![root.join("crates")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if path.is_dir() {
                    if name != "tests" && name != "target" {
                        stack.push(path);
                    }
                } else if name.ends_with(".rs") {
                    sources.push(path);
                }
            }
        }
        let mut found = Vec::new();
        let mut all_text = String::new();
        for path in &sources {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let relative = path
                .strip_prefix(&root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/");
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !name.ends_with("_tests.rs")
                // `::RunFailed` (not `EventPayload::RunFailed`) also catches
                // aliased imports such as `Ev::RunFailed`.
                && (text.contains("::RunFailed") || text.contains("\"run_failed\""))
            {
                found.push(relative);
            }
            all_text.push_str(&text);
        }
        for path in root.join("crates").read_dir().expect("crates").flatten() {
            let tests = path.path().join("tests");
            if let Ok(entries) = std::fs::read_dir(tests) {
                for entry in entries.flatten() {
                    all_text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
                }
            }
        }
        found.sort();
        let registered: Vec<String> = RUN_FAILED_CONSUMERS
            .iter()
            .map(|(path, _)| (*path).to_owned())
            .collect();
        let missing: Vec<_> = found
            .iter()
            .filter(|path| !registered.contains(path))
            .collect();
        assert!(
            missing.is_empty(),
            "classify these RunFailed consumers in RUN_FAILED_CONSUMERS: {missing:?}"
        );
        let stale: Vec<_> = registered
            .iter()
            .filter(|path| !found.contains(path))
            .collect();
        assert!(
            stale.is_empty(),
            "registry entries no longer reference RunFailed: {stale:?}"
        );
        for (path, surface) in RUN_FAILED_CONSUMERS {
            if let RunFailedSurface::ShareableStripped(test) = surface {
                assert!(
                    all_text.contains(&format!("fn {test}(")),
                    "{path}: regression test `{test}` not found"
                );
            }
        }
    }

    #[test]
    fn haider_error_display_uses_its_message() {
        let error = HaiderError::new(ErrorCode::Internal, "displayed failure", false);

        assert_eq!(error.to_string(), "displayed failure");
    }

    #[test]
    fn local_text_strips_the_entire_default_ignorable_property() {
        let ranges = [
            (0x00ad, 0x00ad),
            (0x034f, 0x034f),
            (0x061c, 0x061c),
            (0x115f, 0x1160),
            (0x17b4, 0x17b5),
            (0x180b, 0x180f),
            (0x200b, 0x200f),
            (0x202a, 0x202e),
            (0x2060, 0x206f),
            (0x3164, 0x3164),
            (0xfe00, 0xfe0f),
            (0xfeff, 0xfeff),
            (0xffa0, 0xffa0),
            (0xfff0, 0xfff8),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0000, 0xe0fff),
        ];
        let mut count = 0;
        for (first, last) in ranges {
            for scalar in first..=last {
                if let Some(character) = char::from_u32(scalar) {
                    assert_eq!(
                        neutralize_local_text(&format!("a{character}b")),
                        "ab",
                        "U+{scalar:04X}"
                    );
                    count += 1;
                }
            }
        }
        assert_eq!(count, 4174);
        assert_eq!(
            neutralize_local_text("cafe\u{301}\n\t日本語"),
            "cafe\u{301}\n\t日本語"
        );
    }
}
