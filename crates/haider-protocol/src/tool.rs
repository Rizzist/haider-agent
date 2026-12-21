//! Tool surface contracts (§9): manifests declare effects and a dispatch mode;
//! results are bounded previews + artifact refs — full payloads live in the CAS.

use crate::effect::EffectClass;
use crate::error::ErrorPresentation;
use crate::ids::{AgentId, ArtifactRef, RunId, SessionId};
use crate::item::ToolStatus;
use serde::{Deserialize, Serialize};

/// Maximum encoded size of one image produced by a tool.
///
/// This deliberately matches the existing composer attachment ceiling: one
/// image has one storage and provider-ingress law regardless of its origin.
pub const TOOL_RESULT_IMAGE_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum encoded bytes accepted from a native screenshot before any image
/// decoder runs. Redaction and CAS admission share this preflight ceiling.
pub const TOOL_RESULT_IMAGE_MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum decoded source pixels accepted before redaction/downscaling.
pub const TOOL_RESULT_IMAGE_MAX_SOURCE_PIXELS: u64 = 40_000_000;
/// Maximum allocation permitted to a PNG decoder at either boundary.
pub const TOOL_RESULT_IMAGE_MAX_DECODE_ALLOC: u64 = 192 * 1024 * 1024;
/// Maximum width or height retained for a tool-produced image. Larger source
/// screenshots are downscaled before they enter the CAS.
pub const TOOL_RESULT_IMAGE_MAX_DIMENSION: u32 = 2_048;
/// Compatibility envelope for screenshots returned by the computer tool,
/// narrower than the generic tool-image ceiling above. Both limits come from
/// Anthropic's computer-use tool guidance (long edge <= 1568 px, total area
/// about 1.15 megapixels); captures are downscaled to satisfy both, and the
/// stricter pixel limit is what bounds a 16:9 desktop capture.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool>
pub const COMPUTER_SCREENSHOT_MAX_DIMENSION: u32 = 1_568;
/// Pixel-area half of the computer-screenshot envelope; see
/// [`COMPUTER_SCREENSHOT_MAX_DIMENSION`].
pub const COMPUTER_SCREENSHOT_MAX_PIXELS: u64 = 1_150_000;
/// Maximum tool-result images admitted to one provider request.
pub const TOOL_RESULT_IMAGE_MAX_COUNT_PER_TURN: usize = 5;
/// Maximum encoded tool-result image bytes admitted to one provider request.
/// This matches the existing composer turn aggregate ceiling.
pub const TOOL_RESULT_IMAGE_MAX_BYTES_PER_TURN: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolManifest {
    pub name: String,
    pub description: String,
    /// Normalized effects this tool can produce — the permission key.
    #[serde(with = "crate::effect::compatible_classes")]
    pub effects: Vec<EffectClass>,
    pub dispatch: DispatchMode,
    /// JSON Schema for the input (kept opaque here).
    pub input_schema: serde_json::Value,
}

/// Dispatch is a lifecycle decision, not a handler detail (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    Await,
    FireAndForget,
    /// Returns a correlation ticket now; a later tool_result wakes the turn.
    Deferred,
}

/// Daemon policy applied when no durable session grant narrows the decision.
///
/// This is inventory data, not an approval credential. Clients may display it
/// but must never use it to authorize an effect or synthesize a menu answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermissionDefault {
    /// The tool has no brokered effect (for example `request_input`).
    NotApplicable,
    Allow,
    Ask,
    Deny,
}

/// One canonical registry entry projected for read-only clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInventoryEntry {
    pub manifest: ToolManifest,
    pub default: ToolPermissionDefault,
}

/// Durable scope of a remembered permission grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum RememberedGrantScope {
    /// All operations in the normalized effect class for this session.
    Class,
    /// Only one canonical process shape. The digest binds exact command
    /// bytes, canonical cwd, and sorted environment-name allowlist.
    CommandShape { args_digest: String },
}

/// Sanitized projection of one grant reconstructed from durable menu facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedSessionGrant {
    #[serde(with = "crate::effect::compatible_class")]
    pub class: EffectClass,
    pub scope: RememberedGrantScope,
}

/// Read-only daemon inventory for a session.
///
/// The registered tools come from the same manifests used for provider
/// advertisement. Remembered grants are reconstructed from that session's
/// effect/menu journal; this snapshot cannot answer or create a menu.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInventorySnapshot {
    #[serde(default)]
    pub tools: Vec<ToolInventoryEntry>,
    #[serde(default)]
    pub remembered_grants: Vec<RememberedSessionGrant>,
}

/// Every tool result is bounded: a preview the prompt can afford, plus refs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoundedResult {
    pub preview: String,
    pub truncated: bool,
    /// Byte provenance for the complete safe rendering before projection.
    /// With no redaction this is the original output; with redaction it is
    /// the redacted rendering so the footer cannot test secret guesses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<ToolTruncation>,
    /// Applied file mutations, in workspace-receipt order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ToolFileEffect>,
    /// Additive, tool-specific structured facts. Text previews remain stable
    /// for legacy consumers; typed clients can consume these facts directly.
    #[serde(flatten, with = "compatible_result_data")]
    pub data: Option<ToolResultData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactRef>,
    /// Bounded image artifacts produced by the tool. The journal stores only
    /// these metadata refs; provider-bound bytes are resolved from the CAS.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageBlockRef>,
    /// Opaque continuation for paging the full result on demand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Honest terminal disposition. Completed is omitted to preserve the
    /// existing success wire shape; all failure values are additive.
    #[serde(default, skip_serializing_if = "ToolResultStatus::is_completed")]
    pub status: ToolResultStatus,
    /// Bounded, sanitized human-readable reason for a non-success disposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Safe structured presentation for every non-success result. Optional
    /// only for backward-compatible decoding of pre-E2 journals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<ErrorPresentation>,
    /// Structured report-first terminal for an orchestration wrapper. The
    /// ordinary result status above remains authoritative for old readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration: Option<crate::orchestration::ScriptTerminalV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTruncation {
    pub truncated: bool,
    /// Complete source bytes for unredacted output, or complete safe-rendering
    /// bytes when a producer masked content. The field name is retained on wire.
    pub original_bytes: u64,
    pub payload_bytes: u64,
    /// Digest of the same byte stream counted by `original_bytes`.
    pub sha256: String,
}

impl ToolTruncation {
    pub fn from_bytes(original: &[u8], payload_bytes: usize) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            truncated: true,
            original_bytes: original.len() as u64,
            payload_bytes: payload_bytes as u64,
            sha256: format!("{:x}", Sha256::digest(original)),
        }
    }

    pub fn marker(&self) -> String {
        format!(
            "[haider:truncated truncated=true original_bytes={} payload_bytes={} sha256={}]",
            self.original_bytes, self.payload_bytes, self.sha256,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolFileEffectKind {
    Write,
    Create,
    Edit,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFileEffect {
    pub kind: ToolFileEffectKind,
    pub name: String,
    pub path: String,
    pub absolute_path: String,
    pub bytes: u64,
    /// Where each SINGLE-LOCATION replacement of an edit landed, measured by
    /// the tool WHILE applying it (973-tui-toolview). A `replace_all` that
    /// matched more than once records no span (repair 5): no reader numbers
    /// such an edit, and one span per occurrence grew the result with the
    /// match count. Additive and optional: omitted when empty, ignored by
    /// older readers, absent in older journals — and a reader without a span
    /// for an edit shows no line numbers rather than inferring them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edit_spans: Vec<EditSpanV1>,
}

/// One applied single-location replacement of an edit call, in application
/// order (a multi-occurrence `replace_all` has none — see
/// [`ToolFileEffect::edit_spans`]).
///
/// Line numbers are 1-based and counted in `'\n'` bytes (a CRLF file counts
/// the same lines; a final line without a newline is still a line). A side
/// is `None` exactly when its number would not be TRUE: the replaced text
/// was not one contiguous run of the pre-edit file (an earlier replacement
/// in the same call produced part of it), or the inserted text does not
/// survive intact in the post-edit file (a later replacement changed it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditSpanV1 {
    /// Index of the requested edit (`edits[i]`, or 0 for a single edit).
    pub edit_index: u32,
    /// Always 0 since repair 5 (a span is only recorded for an edit that
    /// replaced exactly once); kept for wire compatibility.
    pub occurrence: u32,
    /// First line of the replaced text in the PRE-edit file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_start_line: Option<u32>,
    /// Lines the replaced text spans (`str::lines` count).
    pub old_line_count: u32,
    /// First line of the inserted text in the POST-edit file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_start_line: Option<u32>,
    /// Lines the inserted text spans (`str::lines` count; 0 for a deletion).
    pub new_line_count: u32,
}

impl BoundedResult {
    /// Keep the existing payload bytes intact; the final line is additive.
    pub fn declare_truncation(&mut self, mut truncation: ToolTruncation) {
        if self.truncation.is_some() {
            self.preview = self.payload_text().to_owned();
        }
        truncation.payload_bytes = self.preview.len() as u64;
        if !self.preview.is_empty() && !self.preview.ends_with('\n') {
            self.preview.push('\n');
        }
        self.preview.push_str(&truncation.marker());
        self.truncated = true;
        self.truncation = Some(truncation);
    }

    /// The legacy payload without the declared final marker or its separator.
    /// Slice only when the typed byte count and exact suffix agree.
    pub fn payload_text(&self) -> &str {
        if let Some(marker) = &self.truncation
            && let Ok(len) = usize::try_from(marker.payload_bytes)
            && let Some(payload) = self.preview.get(..len)
        {
            let separator = if payload.is_empty() || payload.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            if self.preview[len..] == format!("{separator}{}", marker.marker()) {
                return payload;
            }
        }
        &self.preview
    }
}

/// Keep the legacy `result` object and expose the locked metadata pointers on
/// the durable tool-result payload itself. Direct BoundedResult users also get
/// the typed facts; both representations deserialize through the same type.
pub(crate) mod tool_result_payload {
    use super::{BoundedResult, ToolFileEffect, ToolTruncation};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        result: &BoundedResult,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Payload<'a> {
            result: &'a BoundedResult,
            #[serde(skip_serializing_if = "Option::is_none")]
            truncation: &'a Option<ToolTruncation>,
            #[serde(skip_serializing_if = "<[ToolFileEffect]>::is_empty")]
            effects: &'a [ToolFileEffect],
        }
        Payload {
            result,
            truncation: &result.truncation,
            effects: &result.effects,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BoundedResult, D::Error> {
        #[derive(Deserialize)]
        struct Payload {
            result: BoundedResult,
            #[serde(default)]
            truncation: Option<ToolTruncation>,
            #[serde(default)]
            effects: Vec<ToolFileEffect>,
        }
        let mut payload = Payload::deserialize(deserializer)?;
        if payload.truncation.is_some() {
            payload.result.truncation = payload.truncation;
        }
        if !payload.effects.is_empty() {
            payload.result.effects = payload.effects;
        }
        Ok(payload.result)
    }
}

// Keep new observation and file page metadata outside the strict legacy `data` enum. Old
// readers ignore the additive field and still decode the preview and history.
// Accept the earlier lane encoding on read so existing journals remain usable.
mod compatible_result_data {
    use super::ToolResultData;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    struct Fields {
        #[serde(default)]
        data: Option<ToolResultData>,
        #[serde(default)]
        child_observation: Option<ToolResultData>,
        #[serde(default)]
        visible_file_content: Option<bool>,
    }

    pub fn serialize<S: Serializer>(
        data: &Option<ToolResultData>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Output<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            data: Option<&'a ToolResultData>,
            #[serde(skip_serializing_if = "Option::is_none")]
            child_observation: Option<&'a ToolResultData>,
            #[serde(skip_serializing_if = "Option::is_none")]
            visible_file_content: Option<bool>,
        }
        let mut fields = Output {
            data: None,
            child_observation: None,
            visible_file_content: None,
        };
        match data {
            Some(ToolResultData::FilePage { visible_content }) => {
                fields.visible_file_content = Some(*visible_content);
            }
            Some(ToolResultData::ChildStillRunning { .. }) => {
                fields.child_observation = data.as_ref();
            }
            _ => fields.data = data.as_ref(),
        }
        fields.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ToolResultData>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(fields.child_observation.or(fields.data).or_else(|| {
            fields
                .visible_file_content
                .map(|visible_content| ToolResultData::FilePage { visible_content })
        }))
    }
}

/// Structured facts emitted by bounded tool results without replacing their
/// compact, backwards-compatible text preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolResultData {
    /// Nonblank source text survived masking and paging. Carried beside
    /// legacy data as an optional boolean so old readers can skip it.
    FilePage { visible_content: bool },
    /// Actor-authored discovery receipt. Only a successful, correlated
    /// `list_tools` result promotes these names into a session's tool view.
    ToolsDiscovered { promoted: Vec<String> },
    /// A delegated child outlived an explicit observation window. The child
    /// stays live and its durable handle remains collectable.
    ChildStillRunning {
        agent: AgentId,
        parent_session_id: SessionId,
        child_session_id: SessionId,
        child_run_id: RunId,
        progress: Option<serde_json::Value>,
        latest_progress_at_ms: u64,
        wait_limit_ms: u64,
        collect: String,
    },
    InvalidToolCall {
        tool: String,
        message: String,
        /// Whether this failure consumed the run's non-terminal repair
        /// allowance. This records permission to continue, not a successful
        /// future model response; legacy results leave it unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repaired: Option<bool>,
    },
    /// The provider stopped because the response-token limit was reached
    /// while this tool call's arguments were still open. The actor records
    /// the raw partial bytes for diagnosis but never executes the call.
    OutputLimitTruncation {
        tool: String,
        message: String,
        /// Whether the actor sent the ordinary split-write continuation.
        /// A repeated truncation reports false and remains a tool error,
        /// never a malformed-call strike or a run terminal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repaired: Option<bool>,
    },
    FsSearch {
        matches: Vec<FsSearchMatch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated_reason: Option<ToolTruncationReason>,
        binary_files_skipped: usize,
        skipped_sensitive: usize,
        files_scanned: usize,
        /// Safe-rendering bytes for a search that masked any content; otherwise
        /// the historical scanned source-byte count.
        bytes_scanned: usize,
    },
    FsGlob {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated_reason: Option<ToolTruncationReason>,
        skipped_sensitive: usize,
        files_scanned: usize,
        collapsed_directories: usize,
    },
    FsRead {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated_reason: Option<ToolTruncationReason>,
        entries_seen: usize,
        collapsed_entries: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsSearchMatch {
    pub path: String,
    /// One-based physical line. Zero withholds the coordinate after a masked
    /// secret spanning lines, whose hidden line count it would reveal.
    pub line: usize,
    /// One-based column in the redacted line, never in the source line.
    pub column: usize,
    pub text: String,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTruncationReason {
    TimeBudget,
    MatchLimit,
    BytesScanned,
    FilesScanned,
    EnumerationLimit,
    ResultBytes,
    LineTooLong,
    EntryLimit,
    PresentationReduced,
}

/// One validated, bounded image in the artifact store.
///
/// All fields describe the exact encoded CAS object. Image bytes never ride
/// this protocol value or any journal envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBlockRef {
    pub artifact: ArtifactRef,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: u64,
}

/// Terminal result status carried independently of the tool-call lifecycle.
/// New values append only: durable encodings use names, never ordinals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultStatus {
    #[default]
    Completed,
    Rejected,
    Conflict,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

impl ToolResultStatus {
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        matches!(self, Self::Completed)
    }

    #[must_use]
    pub const fn item_status(self) -> ToolStatus {
        match self {
            Self::Completed => ToolStatus::Completed,
            Self::Rejected => ToolStatus::Rejected,
            Self::Conflict => ToolStatus::Conflict,
            Self::Failed => ToolStatus::Failed,
            Self::Cancelled => ToolStatus::Cancelled,
            Self::Unknown => ToolStatus::Unknown,
        }
    }
}

/// Attachment blocks — composer paste tokens and skill inclusions (§10, §9.4).
/// The tree stores refs, never copies; the prompt compiler injects content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachmentBlock {
    Image {
        artifact: ArtifactRef,
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    PastedText {
        artifact: ArtifactRef,
        lines: u32,
    },
    /// A UTF-8 text FILE attached by path (G2). Like [`Self::PastedText`]
    /// the tree stores the CAS ref, never the bytes; the prompt compiler
    /// inlines the content with a `<file name=… lines=…>` header so the
    /// model sees the filename. `name` is the sanitized BASENAME only
    /// (never a full path — privacy), ≤ 120 chars, no control characters.
    File {
        artifact: ArtifactRef,
        name: String,
        lines: u32,
    },
    /// A first-class PDF. Bytes stay in the daemon CAS; `pages` is the
    /// daemon-verified page-tree count and `delivery` is the provider shaping
    /// mode durably selected when the turn was accepted.
    Pdf {
        artifact: ArtifactRef,
        name: String,
        pages: u32,
        #[serde(default)]
        delivery: PdfDeliveryMode,
    },
    /// Inline `/skill` reference, pinned by hash (reserved until §9.4 lands).
    Skill {
        name: String,
        version_hash: String,
    },
}

/// Durable provider shaping used for a PDF attachment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfDeliveryMode {
    NativeDocument,
    #[default]
    ExtractedText,
}

/// Receipt projection for PDFs in an accepted turn. The command receipt and
/// the journaled [`AttachmentBlock::Pdf`] agree on these facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfAttachmentReceipt {
    pub artifact: ArtifactRef,
    pub pages: u32,
    pub delivery: PdfDeliveryMode,
}
