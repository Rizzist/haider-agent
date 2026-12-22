//! Shared secret-path filtering and deterministic content redaction.
//!
//! Preview consumers never receive recognized credentials. Callers retain raw
//! bytes only through owner-authorized CAS artifacts; this module produces the
//! first-send preview and never rewrites durable history.

pub mod frames;

use base64::Engine as _;
use regex::Regex;
use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::{LazyLock, OnceLock};
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedText {
    pub text: String,
    pub replacements: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedRedactedText {
    pub text: String,
    pub replacements: usize,
    pub full_len: usize,
}

pub(crate) fn redact_private_key_lines(input: &str) -> RedactedText {
    redact_lines(input, RedactionPolicy::Standard)
}

fn redact_lines(input: &str, policy: RedactionPolicy) -> RedactedText {
    redact_lines_with_spans(input, policy, None)
}

fn redact_lines_with_spans(
    input: &str,
    policy: RedactionPolicy,
    mut raw_spans: Option<&mut Vec<RawRedaction>>,
) -> RedactedText {
    let mut state = RedactionState::default();
    let mut output = String::with_capacity(input.len());
    let mut replacements = 0usize;
    let mut line_start = 0usize;
    let mut line_spans = Vec::new();
    for line in input.split_inclusive('\n') {
        line_spans.clear();
        let redacted = redact_line_spans(
            line,
            &mut state,
            policy,
            raw_spans.is_some().then_some(&mut line_spans),
        );
        if let Some(raw_spans) = raw_spans.as_deref_mut() {
            raw_spans.extend(line_spans.iter().map(|span| RawRedaction {
                raw: line_start + span.raw.start..line_start + span.raw.end,
                marker: span.marker,
            }));
        }
        output.push_str(&redacted.text);
        replacements = replacements.saturating_add(redacted.replacements);
        line_start += line.len();
    }
    RedactedText {
        text: output,
        replacements,
    }
}

/// Raw byte ranges of `input` that `fs_read` of `path` replaces with a
/// marker: the explicit-path rendering, or the whole file for a path whose
/// read is one `sensitive_file` marker. Ranges are ordered and disjoint; the
/// bytes between them are exactly the visible text of the rendering.
pub(crate) fn explicit_read_redacted_spans(path: &Path, input: &str) -> ExplicitReadSpans {
    if is_sensitive_path(path)
        || (is_token_config_path(path) && token_config_contains_secret(input.as_bytes()))
    {
        return ExplicitReadSpans {
            spans: if input.is_empty() {
                Vec::new()
            } else {
                vec![RawRedaction {
                    raw: 0..input.len(),
                    marker: SENSITIVE_FILE_MARKER,
                }]
            },
            whole_file: true,
        };
    }
    let mut spans = Vec::new();
    let _ = redact_lines_with_spans(input, RedactionPolicy::ExplicitPath, Some(&mut spans));
    ExplicitReadSpans {
        spans,
        whole_file: false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExplicitReadSpans {
    pub spans: Vec<RawRedaction>,
    pub whole_file: bool,
}

/// One replaced span: the `raw` bytes of the input render as `marker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawRedaction {
    pub raw: Range<usize>,
    pub marker: &'static str,
}

/// The rendering of `text` with every (ordered, disjoint) span replaced by
/// its marker: for spans from [`explicit_read_redacted_spans`], exactly the
/// text `fs_read` presents.
#[cfg(test)]
pub(crate) fn render_raw_redactions(text: &str, spans: &[RawRedaction]) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for span in spans {
        output.push_str(&text[cursor..span.raw.start]);
        output.push_str(span.marker);
        cursor = span.raw.end;
    }
    output.push_str(&text[cursor..]);
    output
}

/// Forced secret redaction for the provider-lockdown sandbox. The returned
/// text is the only form the restricted provider receives.
pub fn redact_lockdown_text(input: &str) -> String {
    redact_lines(input, RedactionPolicy::Lockdown).text
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RedactionPolicy {
    Standard,
    ProviderDiagnostic,
    KnownCredentials,
    UnstableIdentifier,
    ExplicitPath,
    Lockdown,
}

/// A call-local allow-list: only the exact named path receives identifier
/// exemptions. It grants no filesystem authority and cannot disable secret
/// patterns, PEM state, or the entropy check for unrecognized random values.
pub(crate) struct ExplicitReadPaths<'a>(&'a Path);

impl<'a> ExplicitReadPaths<'a> {
    pub(crate) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    fn policy(&self, path: &Path) -> RedactionPolicy {
        if self.0 == path {
            RedactionPolicy::ExplicitPath
        } else {
            RedactionPolicy::Standard
        }
    }

    pub(crate) fn redact(&self, path: &Path, input: &str) -> RedactedText {
        redact_lines(input, self.policy(path))
    }

    /// Convert source spans to byte ranges in the very same rendering
    /// that will be paged. Literal marker text has no replacement span.
    pub(crate) fn redact_for_page(
        &self,
        path: &Path,
        input: &str,
    ) -> (RedactedText, Vec<Range<usize>>) {
        redact_for_page(input, self.policy(path))
    }
}

fn redact_for_page(input: &str, policy: RedactionPolicy) -> (RedactedText, Vec<Range<usize>>) {
    let mut spans = Vec::new();
    let text = redact_lines_with_spans(input, policy, Some(&mut spans));
    let mut source = 0;
    let mut rendered = 0;
    let markers = spans
        .into_iter()
        .map(|span| {
            let start = rendered + (span.raw.start - source);
            source = span.raw.end;
            rendered = start + span.marker.len();
            start..rendered
        })
        .collect();
    (text, markers)
}

/// Intersect the actual page slice with the gaps between substitutions.
/// Neither a clipped marker nor its surrounding whitespace is file text.
pub(crate) fn visible_text(text: &str, slice: Range<usize>, markers: &[Range<usize>]) -> bool {
    let mut start = slice.start;
    let first = markers.partition_point(|marker| marker.end <= start);
    for marker in &markers[first..] {
        if marker.start >= slice.end {
            break;
        }
        if marker.start > start && !text[start..marker.start].trim().is_empty() {
            return true;
        }
        start = marker.end;
    }
    start < slice.end && !text[start..slice.end].trim().is_empty()
}

/// The sandbox reader selects whole lines after forced redaction. Measure
/// the same zero-based range before it receives labels or elision markers.
pub fn redact_lockdown_read(input: &str, lines: Range<usize>) -> (String, bool) {
    let (rendered, markers) = redact_for_page(input, RedactionPolicy::Lockdown);
    let mut rows = rendered.text.split_inclusive('\n');
    let start = rows.by_ref().take(lines.start).map(str::len).sum::<usize>();
    let end = start + rows.take(lines.len()).map(str::len).sum::<usize>();
    let visible = visible_text(&rendered.text, start..end, &markers);
    (rendered.text, visible)
}

/// Secret-safe process/capture text. Redact the complete text before slicing;
/// page and chunk boundaries must never split a secret before classification.
pub fn redact_output_text(input: &str) -> String {
    redact_private_key_lines(input).text
}

/// Keep complete source frames eligible for dictionary-based class names.
/// Other tool output and explicit reads retain their own identifier rules.
pub fn redact_provider_diagnostic(input: &str) -> String {
    redact_lines(input, RedactionPolicy::ProviderDiagnostic).text
}

/// Judge a normalization-changed atom without a source exception. The
/// shorter whole-line rule applies only when the atom really owns the line.
pub fn redact_unstable_identifier(input: &str, standalone: bool) -> String {
    if !standalone && !identifier_candidate_regex().is_some_and(|regex| regex.is_match(input)) {
        return input.to_owned();
    }
    redact_lines(input, RedactionPolicy::UnstableIdentifier).text
}

/// Recognized credential formats, without assignment or entropy rules. Run this
/// before preserving diagnostic context so that labels and public request IDs
/// cannot hide a private-key block or a vendor credential from later scans.
/// This is a preliminary pass; callers still need their normal output redactor.
pub fn redact_known_credentials(input: &str) -> String {
    redact_with_state(
        input,
        RedactionPolicy::KnownCredentials,
        &mut QuotedValue::default(),
    )
    .text
}

/// A durable workspace receipt must not publish a raw path or a digest of a
/// file that an explicit read would hide. The caller can report an incomplete
/// receipt instead of exporting a guessable identity for that entry.
pub fn workspace_receipt_path_sensitive(path: &Path) -> bool {
    is_sensitive_path(path)
        || path
            .to_str()
            .is_some_and(|text| redact_output_text(text) != text)
}

/// Marker that replaces a path the agent must not learn verbatim.
pub(crate) const SENSITIVE_PATH_MARKER: &str = "[REDACTED:sensitive_path]";
const SENSITIVE_FILE_MARKER: &str = "[REDACTED:sensitive_file]";

/// Whether a path returned to an agent must be replaced by the marker. The
/// receipt detector also catches credential assignments embedded in
/// otherwise ordinary names (`password=<value>.txt`).
pub(crate) fn model_path_masked(path: &Path) -> bool {
    workspace_receipt_path_sensitive(path) || is_token_config_path(path)
}

/// One presentation rule for every path listing, summary, and error returned
/// to an agent.
pub(crate) fn model_visible_path(path: &Path) -> String {
    if model_path_masked(path) {
        SENSITIVE_PATH_MARKER.to_owned()
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// Whether the output redactor would change any part of `bytes`. Mutation
/// producers use this to keep exact integrity facts (content digests, byte
/// counts) in the owner-local journal instead of agent-visible results.
pub fn content_redaction_affected(bytes: &[u8]) -> bool {
    let mut detector = crate::OutputRedactor::default();
    let _ = detector.push_bytes(bytes);
    let _ = detector.finish_bytes();
    detector.redactions_applied()
}

/// The quote window shares the process-output ceiling. Once exhausted without
/// a closing quote, fail closed for the rest of this input/stream; do not scan
/// for a later delimiter or retain the discarded bytes.
const QUOTED_SECRET_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct RedactionState {
    private_key: bool,
    quoted: QuotedValue,
}

impl RedactionState {
    /// A secret (open quote or PEM block) continues past the last line fed
    /// in. The redactor keeps its physical line breaks, so later line
    /// coordinates would count the hidden value's lines.
    pub(crate) fn spans_lines(&self) -> bool {
        self.private_key || self.quoted.active()
    }

    pub(crate) fn discard_oversized_line(&mut self) {
        if self.quoted.active() {
            self.quoted.exhausted = true;
            self.private_key = false;
        } else {
            // Preserve the existing conservative PEM recovery policy.
            self.private_key = true;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct QuotedValue {
    quote: Option<u8>,
    /// Class of the assignment that opened the quote; continuation lines keep it.
    kind: Option<SecretKind>,
    escaped: bool,
    remaining: usize,
    exhausted: bool,
}

impl QuotedValue {
    fn start(&mut self, quote: u8, kind: SecretKind) {
        self.quote = Some(quote);
        self.kind = Some(kind);
        self.escaped = false;
        self.remaining = QUOTED_SECRET_MAX_BYTES - 1;
    }

    fn active(&self) -> bool {
        self.quote.is_some() || self.exhausted
    }

    /// Consume bytes after the opening quote, including CR/LF and escapes.
    /// The same consumer handles complete text and streaming continuations.
    fn consume(&mut self, input: &str) -> usize {
        if self.exhausted {
            return input.len();
        }
        let Some(quote) = self.quote else {
            return 0;
        };
        for (index, byte) in input.bytes().take(self.remaining).enumerate() {
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == quote {
                self.quote = None;
                return index + 1;
            }
        }
        self.remaining = self.remaining.saturating_sub(input.len());
        self.exhausted = self.remaining == 0;
        input.len()
    }
}

pub(crate) fn redact_line_with_state(line: &str, state: &mut RedactionState) -> RedactedText {
    redact_line(line, state, RedactionPolicy::Standard)
}

fn redact_line(line: &str, state: &mut RedactionState, policy: RedactionPolicy) -> RedactedText {
    redact_line_spans(line, state, policy, None)
}

/// `redact_line`, optionally recording the raw byte range of every replaced
/// span (relative to `line`).
fn redact_line_spans(
    line: &str,
    state: &mut RedactionState,
    policy: RedactionPolicy,
    mut raw_spans: Option<&mut Vec<RawRedaction>>,
) -> RedactedText {
    let begins = line.contains("-----BEGIN") && line.contains("PRIVATE KEY-----");
    let ends = line.contains("-----END") && line.contains("PRIVATE KEY-----");
    let was_quoted = state.quoted.active();
    // Even a line replaced by a PEM marker must advance quote/escape state:
    // a same-line BEGIN/END pair cannot expose the password's next line.
    let redacted =
        redact_with_state_spans(line, policy, &mut state.quoted, raw_spans.as_deref_mut());
    if state.private_key || (begins && !(was_quoted && state.quoted.active())) {
        state.private_key = !ends;
        if let Some(raw_spans) = raw_spans {
            // The whole line (a CR included) becomes one marker; only the LF
            // survives.
            raw_spans.clear();
            raw_spans.push(RawRedaction {
                raw: 0..line.strip_suffix('\n').unwrap_or(line).len(),
                marker: SecretKind::PrivateKey.marker(),
            });
        }
        let mut text = SecretKind::PrivateKey.marker().to_owned();
        if line.ends_with('\n') {
            text.push('\n');
        }
        return RedactedText {
            text,
            replacements: 1,
        };
    }
    redacted
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
    kind: SecretKind,
}

/// Every class a redaction marker can name. Detection decides the class;
/// `marker` is the single authoritative table of the bytes a class renders
/// as. Every marker is pinned by `marker_table_bytes_are_pinned` (plus
/// `redaction_labels_v1.golden`), and the subset lockdown can emit is frozen
/// by its byte contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretKind {
    /// A PEM private-key block, in every policy.
    PrivateKey,
    /// Lockdown only: a bare base64 line. Default mode reports `HighEntropy`,
    /// since it cannot claim key material without PEM context.
    PrivateKeyMaterial,
    AwsAccessKey,
    /// A vendor `sk-` key or an explicit API-key assignment.
    ApiKey,
    GithubToken,
    SlackToken,
    GitlabToken,
    NpmToken,
    StripeApiKey,
    GoogleApiKey,
    /// Default mode: a parsed JWT shape (see `is_jwt`). Lockdown: any value
    /// its legacy known-secret regex matched without a vendor prefix.
    Jwt,
    BearerToken,
    BasicAuth,
    /// An explicit password/passphrase assignment or URL userinfo password.
    Password,
    /// Any other explicit credential assignment.
    SecretValue,
    /// Text accepted by the entropy detector, including qualifying invalid
    /// JWT lookalikes.
    HighEntropy,
}

impl SecretKind {
    const fn marker(self) -> &'static str {
        match self {
            Self::PrivateKey => "[REDACTED:private_key]",
            Self::PrivateKeyMaterial => "[REDACTED:private_key_material]",
            Self::AwsAccessKey => "[REDACTED:aws_access_key]",
            Self::ApiKey => "[REDACTED:api_key]",
            Self::GithubToken => "[REDACTED:github_token]",
            Self::SlackToken => "[REDACTED:slack_token]",
            Self::GitlabToken => "[REDACTED:gitlab_token]",
            Self::NpmToken => "[REDACTED:npm_token]",
            Self::StripeApiKey => "[REDACTED:stripe_api_key]",
            Self::GoogleApiKey => "[REDACTED:google_api_key]",
            Self::Jwt => "[REDACTED:jwt]",
            Self::BearerToken => "[REDACTED:bearer_token]",
            Self::BasicAuth => "[REDACTED:basic_auth]",
            Self::Password => "[REDACTED:password]",
            Self::SecretValue => "[REDACTED:secret_value]",
            Self::HighEntropy => "[REDACTED:high_entropy]",
        }
    }

    /// Classes produced by credential context. Such a value may continue
    /// across lines inside a quote, so it is replaced once per physical line.
    /// (A known-format `sk-` key is also `ApiKey`; it cannot contain a
    /// newline, so the per-line split leaves it a single span.)
    const fn is_per_line(self) -> bool {
        matches!(
            self,
            Self::SecretValue | Self::Password | Self::ApiKey | Self::BearerToken | Self::BasicAuth
        )
    }
}

/// Paths search/glob never reveal, even when hidden-file traversal is enabled.
pub(crate) fn is_sensitive_path(path: &Path) -> bool {
    if cfg!(feature = "android-standalone")
        && path
            .components()
            .any(|c| c.as_os_str() == ".haider-lockdown")
    {
        return true;
    }
    let components = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    if components.iter().any(|component| {
        matches!(
            component.as_str(),
            ".aws" | ".ssh" | ".gnupg" | ".kube" | ".azure"
        )
    }) || components
        .windows(2)
        .any(|pair| pair == [".config", "gcloud"])
    {
        return true;
    }
    let Some(name) = components.last() else {
        return false;
    };
    name == ".env"
        || name.starts_with(".env.")
        || name == ".netrc"
        || matches!(name.as_str(), ".npmrc" | ".pypirc")
        || name.starts_with("id_rsa")
        || name.starts_with("credentials")
        || ["pem", "key", "p12", "jks", "keystore", "tfstate"]
            .iter()
            .any(|extension| name.ends_with(&format!(".{extension}")))
}

pub(crate) fn is_token_config_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name.to_ascii_lowercase().as_str(), ".npmrc" | ".pypirc"))
}

pub(crate) fn token_config_contains_secret(bytes: &[u8]) -> bool {
    let sniff = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    sniff.lines().any(|line| {
        let compact = line.trim();
        !compact.starts_with('#')
            && [
                "token", "password", "passwd", "secret", "auth", "apikey", "api_key",
            ]
            .iter()
            .any(|name| compact.contains(name))
            && (compact.contains('=') || compact.contains(':'))
    })
}

pub(crate) fn redact_text(input: &str) -> RedactedText {
    if has_pem_assignment_overlap(input) {
        // A quoted assignment may begin on an earlier physical line than the
        // PEM header. Use the stateful line path for that exceptional overlap
        // so the header, body, and line breaks agree with process output.
        redact_lines(input, RedactionPolicy::Standard)
    } else {
        redact_with_state(
            input,
            RedactionPolicy::Standard,
            &mut QuotedValue::default(),
        )
    }
}

fn has_pem_assignment_overlap(input: &str) -> bool {
    if !input.contains("PRIVATE KEY-----") {
        return false;
    }
    let Some(pem) = private_key_regex() else {
        return false;
    };
    let assignments = secret_assignment_spans(input, &mut QuotedValue::default());
    pem.find_iter(input).any(|key| {
        assignments
            .iter()
            .any(|value| value.start < key.end() && key.start() < value.end)
    })
}

fn redact_with_state(
    input: &str,
    policy: RedactionPolicy,
    quoted: &mut QuotedValue,
) -> RedactedText {
    redact_with_state_spans(input, policy, quoted, None)
}

fn redact_with_state_spans(
    input: &str,
    policy: RedactionPolicy,
    quoted: &mut QuotedValue,
    mut raw_spans: Option<&mut Vec<RawRedaction>>,
) -> RedactedText {
    let spans = redaction_spans(input, policy, quoted);
    if spans.is_empty() {
        return RedactedText {
            text: input.to_owned(),
            replacements: 0,
        };
    }
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut replacements = 0usize;
    for span in spans {
        debug_assert!(cursor <= span.start);
        output.push_str(&input[cursor..span.start]);
        output.push_str(span.kind.marker());
        if let Some(raw_spans) = raw_spans.as_deref_mut() {
            raw_spans.push(RawRedaction {
                raw: span.start..span.end,
                marker: span.kind.marker(),
            });
        }
        cursor = span.end;
        replacements = replacements.saturating_add(1);
    }
    output.push_str(&input[cursor..]);
    RedactedText {
        text: output,
        replacements,
    }
}

/// Produces the exact UTF-8 byte prefix of standard redaction. The usual path
/// avoids allocating the complete rendering; a PEM/assignment overlap uses the
/// stateful line rendering so it cannot expose the body or drop line breaks.
/// `full_len` is the complete rendered byte length.
pub(crate) fn redact_text_bounded(input: &str, max_bytes: usize) -> BoundedRedactedText {
    if has_pem_assignment_overlap(input) {
        let redacted = redact_lines(input, RedactionPolicy::Standard);
        return BoundedRedactedText {
            text: utf8_prefix(&redacted.text, max_bytes).to_owned(),
            replacements: redacted.replacements,
            full_len: redacted.text.len(),
        };
    }
    let spans = redaction_spans(
        input,
        RedactionPolicy::Standard,
        &mut QuotedValue::default(),
    );
    if spans.is_empty() {
        return BoundedRedactedText {
            text: utf8_prefix(input, max_bytes).to_owned(),
            replacements: 0,
            full_len: input.len(),
        };
    }
    let mut output = String::with_capacity(max_bytes.min(input.len()));
    let mut cursor = 0;
    let mut replacements = 0usize;
    let mut full_len = 0usize;
    let mut prefix_complete = true;
    for span in spans {
        debug_assert!(cursor <= span.start);
        let plain = &input[cursor..span.start];
        if prefix_complete {
            prefix_complete = push_bounded(&mut output, plain, max_bytes);
        }
        full_len = full_len.saturating_add(plain.len());
        let marker = span.kind.marker();
        if prefix_complete {
            prefix_complete = push_bounded(&mut output, marker, max_bytes);
        }
        full_len = full_len.saturating_add(marker.len());
        cursor = span.end;
        replacements = replacements.saturating_add(1);
    }
    let tail = &input[cursor..];
    if prefix_complete {
        let _ = push_bounded(&mut output, tail, max_bytes);
    }
    full_len = full_len.saturating_add(tail.len());
    BoundedRedactedText {
        text: output,
        replacements,
        full_len,
    }
}

/// Keep masks disjoint and ordered by byte offset. More specific classifiers
/// run first. A later match can straddle several of their masks, so insert
/// every gap, including the suffix after the last intersection.
fn mask_uncovered(spans: &mut Vec<Span>, mut value: Span, policy: RedactionPolicy) {
    let mut index = spans.partition_point(|span| span.end <= value.start);
    while let Some(&next) = spans.get(index)
        && next.start < value.end
    {
        // Lockdown's frozen classifier discards an intersecting match.
        if policy == RedactionPolicy::Lockdown {
            return;
        }
        if value.start < next.start {
            spans.insert(
                index,
                Span {
                    end: next.start,
                    ..value
                },
            );
            index += 1;
        }
        value.start = next.end;
        index += 1;
    }
    if value.start < value.end {
        spans.insert(index, value);
    }
}

fn redaction_spans(input: &str, policy: RedactionPolicy, quoted: &mut QuotedValue) -> Vec<Span> {
    let continuing_quote = quoted.active();
    let mut spans = Vec::new();
    if let Some(regex) = private_key_regex() {
        for found in regex.find_iter(input) {
            spans.push(Span {
                start: found.start(),
                end: found.end(),
                kind: SecretKind::PrivateKey,
            });
        }
    }
    // A concrete vendor format outranks the containing field, but an
    // unparsed JWT lookalike carries less information than that field.
    let mut generic = Vec::new();
    if let Some(regex) = if policy == RedactionPolicy::Lockdown {
        known_secret_regex()
    } else {
        extended_secret_regex()
    } {
        for found in regex.find_iter(input) {
            let span = Span {
                start: found.start(),
                end: found.end(),
                kind: if policy == RedactionPolicy::Lockdown {
                    lockdown_known_kind(found.as_str())
                } else {
                    default_known_kind(found.as_str())
                },
            };
            if matches!(span.kind, SecretKind::HighEntropy | SecretKind::SecretValue) {
                generic.push(span);
            } else {
                mask_uncovered(&mut spans, span, policy);
            }
        }
    }
    let mut userinfo = Vec::new();
    if !matches!(
        policy,
        RedactionPolicy::Lockdown | RedactionPolicy::KnownCredentials
    ) {
        if let Some(regex) = url_userinfo_regex() {
            for captures in regex.captures_iter(input) {
                if let (Some(url), Some(password)) = (captures.get(0), captures.get(1)) {
                    userinfo.push(url.start()..password.start());
                    mask_uncovered(
                        &mut spans,
                        Span {
                            start: password.start(),
                            end: password.end(),
                            kind: SecretKind::Password,
                        },
                        policy,
                    );
                }
            }
        }
        for span in secret_assignment_spans(input, quoted) {
            mask_uncovered(&mut spans, span, policy);
        }
    }
    for span in generic {
        mask_uncovered(&mut spans, span, policy);
    }
    if policy == RedactionPolicy::KnownCredentials {
        return spans;
    }
    let candidates = if policy == RedactionPolicy::Lockdown {
        entropy_candidate_regex()
    } else {
        identifier_candidate_regex()
    };
    if let Some(regex) = candidates {
        let frames: Vec<_> = if policy == RedactionPolicy::ProviderDiagnostic {
            frames::source_frames(input).collect()
        } else {
            Vec::new()
        };
        for found in regex.find_iter(input) {
            // Lockdown has always masked the regex match itself. Expanding
            // it through punctuation also hides surrounding labels and lines.
            let (atom_start, atom_end) = if policy == RedactionPolicy::Lockdown {
                (found.start(), found.end())
            } else {
                whole_identifier_atom(input, found.start(), found.end())
            };
            // The URL and the lint name are distinct parts of a compiler
            // help line. Keep the link subject to the ordinary entropy scan.
            let lint_link = policy == RedactionPolicy::Standard
                && clippy_lint_link(&input[atom_start..atom_end]);
            // An escaped line break can push the lint over the regex length
            // threshold. The complete link grammar validates the lint itself.
            if lint_link && input[atom_start..found.start()].ends_with('#') {
                continue;
            }
            let atom_end = if lint_link && input[found.end()..atom_end].starts_with('#') {
                found.end()
            } else {
                atom_end
            };
            let atom = &input[atom_start..atom_end];
            // Preserve a complete emitted marker through another entropy scan.
            // Unknown kinds and opaque continuations fail this exact check.
            let existing_marker = input
                .get(atom_start.saturating_sub(1)..atom_end.saturating_add(1))
                .is_some_and(is_redaction_marker);
            // Protected spans do not establish exception boundaries. Keep
            // their markers intact when masking the adjacent opaque text.
            let protected = |ch| matches!(ch, '\u{e000}'..='\u{e003}');
            let start = input[atom_start..found.start()]
                .char_indices()
                .rev()
                .find(|(_, ch)| protected(*ch))
                .map_or(atom_start, |(offset, ch)| {
                    atom_start + offset + ch.len_utf8()
                });
            let end = found.end()
                + input[found.end()..atom_end]
                    .find(protected)
                    .unwrap_or(atom_end - found.end());
            if !looks_high_entropy(found.as_str())
                || (policy != RedactionPolicy::Lockdown
                    && (existing_marker
                        || is_non_secret_carrier(&input[..atom_start], atom, policy)
                        || is_public_run_id(&input[..atom_start], atom)
                        || frames
                            .iter()
                            .any(|frame| frame.symbol == (atom_start..atom_end))
                            && source_identifier(atom, true)))
            {
                continue;
            }

            // Widen isolated opaque identifiers as before. If that would
            // swallow a neighbouring field, keep the match's own bounds.
            // Only actual masked bytes can cover any part of that match.
            let index = spans.partition_point(|span| span.end <= start);
            let mut range = if spans.get(index).is_some_and(|span| span.start < end) {
                found.range()
            } else {
                start..end
            };
            // The entropy alphabet includes "://". When the match starts
            // at a parsed URL and runs into its password, the scheme and
            // username remain public. Never extend this to a path after @.
            let url_index = userinfo.partition_point(|prefix| prefix.start < found.start());
            if let Some(prefix) = userinfo.get(url_index)
                && prefix.start == found.start()
                && prefix.end < found.end()
                && !regex.is_match(&input[prefix.clone()])
            {
                range.start = prefix.end;
            }
            mask_uncovered(
                &mut spans,
                Span {
                    start: range.start,
                    end: range.end,
                    kind: SecretKind::HighEntropy,
                },
                policy,
            );
        }
    }
    if let Some(regex) = private_key_material_regex() {
        for found in regex.find_iter(input) {
            if !looks_high_entropy(found.as_str().trim())
                || (policy != RedactionPolicy::Lockdown
                    && is_non_secret_carrier(
                        &input[..found.start()],
                        found.as_str().trim(),
                        policy,
                    ))
            {
                continue;
            }
            mask_uncovered(
                &mut spans,
                Span {
                    start: found.start(),
                    end: found.end(),
                    kind: if policy == RedactionPolicy::Lockdown {
                        SecretKind::PrivateKeyMaterial
                    } else {
                        SecretKind::HighEntropy
                    },
                },
                policy,
            );
        }
    }
    let mut output = Vec::with_capacity(spans.len());
    for span in spans {
        // An unterminated PEM header inside a quoted continuation can
        // include the LF. Keep the quote's physical line boundary even
        // when the more specific PEM mask covers the entire line.
        if span.kind.is_per_line() || (continuing_quote && span.kind == SecretKind::PrivateKey) {
            push_secret_lines(&mut output, input, span.start, span.end, span.kind);
        } else {
            output.push(span);
        }
    }
    output
}

fn push_bounded(output: &mut String, value: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(output.len());
    let prefix = utf8_prefix(value, remaining);
    output.push_str(prefix);
    prefix.len() == value.len()
}

fn utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn private_key_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| {
            Regex::new(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
            )
            .ok()
        })
        .as_ref()
}

fn known_secret_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| {
            Regex::new(
                r"AKIA[0-9A-Z]{16}|sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|xoxb-[A-Za-z0-9-]{10,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            )
            .ok()
        })
        .as_ref()
}

fn entropy_candidate_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| Regex::new(r"[A-Za-z0-9_+/=-]{32,}").ok())
        .as_ref()
}

fn private_key_material_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| Regex::new(r"(?m)^[ \t]*[A-Za-z0-9+/]{16,}={0,2}[ \t]*$").ok())
        .as_ref()
}

/// Vendor prefixes both classifiers recognize. The prefix sets are
/// disjoint, so table order does not change the result.
const COMMON_KNOWN_PREFIXES: &[(&[&str], SecretKind)] = &[
    (&["AKIA", "ASIA"], SecretKind::AwsAccessKey),
    (&["sk-"], SecretKind::ApiKey),
    (&["ghp_", "github_pat_"], SecretKind::GithubToken),
    (&["xox"], SecretKind::SlackToken),
];

/// Vendor prefixes only `extended_secret_regex` matches. Among that regex's
/// alternatives, only the GitLab token families begin with `gl`.
const EXTENDED_KNOWN_PREFIXES: &[(&[&str], SecretKind)] = &[
    (&["gl"], SecretKind::GitlabToken),
    (&["npm_"], SecretKind::NpmToken),
    (
        &["sk_live_", "pk_live_", "sk_test_", "rk_live_"],
        SecretKind::StripeApiKey,
    ),
    (&["AIza"], SecretKind::GoogleApiKey),
];

/// Upper bound on each JWT segment decoded while classifying process output.
const JWT_PART_MAX_BYTES: usize = 16 * 1024;

fn prefix_kind(value: &str, table: &[(&[&str], SecretKind)]) -> Option<SecretKind> {
    table
        .iter()
        .find(|(prefixes, _)| prefixes.iter().any(|prefix| value.starts_with(prefix)))
        .map(|(_, kind)| *kind)
}

// The restricted provider has an established byte contract. Keep its original
// classifier independent of the more precise labels used by ordinary previews.
fn lockdown_known_kind(value: &str) -> SecretKind {
    prefix_kind(value, COMMON_KNOWN_PREFIXES).unwrap_or(SecretKind::Jwt)
}

fn default_known_kind(value: &str) -> SecretKind {
    prefix_kind(value, COMMON_KNOWN_PREFIXES)
        .or_else(|| prefix_kind(value, EXTENDED_KNOWN_PREFIXES))
        .unwrap_or_else(|| {
            if is_jwt(value) {
                SecretKind::Jwt
            } else {
                if looks_high_entropy(value) {
                    SecretKind::HighEntropy
                } else {
                    SecretKind::SecretValue
                }
            }
        })
}

fn is_jwt(value: &str) -> bool {
    let mut parts = value.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    // The marker describes a parsed JWT shape, not a verified signature.
    // Bound decoding and JSON parsing for attacker-controlled process output.
    if [header, payload, signature]
        .iter()
        .any(|part| part.len() > JWT_PART_MAX_BYTES)
    {
        return false;
    }
    let decoder = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let Ok(header) = decoder.decode(header) else {
        return false;
    };
    let Ok(payload) = decoder.decode(payload) else {
        return false;
    };
    decoder
        .decode(signature)
        .is_ok_and(|bytes| !bytes.is_empty())
        && serde_json::from_slice::<serde_json::Value>(&header)
            .ok()
            .is_some_and(|json| json.get("alg").is_some_and(serde_json::Value::is_string))
        && serde_json::from_slice::<serde_json::Value>(&payload)
            .ok()
            .is_some_and(|json| json.is_object())
}

fn extended_secret_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(
        r"(?:AKIA|ASIA)[0-9A-Z]{16}|sk-[A-Za-z0-9_-]{16,}|(?:ghp_|github_pat_)[A-Za-z0-9_]{20,}|xox[a-z]+-[A-Za-z0-9-]{10,}|(?:glpat|gloas|gldt|glrt|glrtr|glcbt|glptt|glft|glimt|glagent|glwt|glsoat|glffct)-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{36}|(?:sk_live_|pk_live_|sk_test_|rk_live_)[A-Za-z0-9]{16,}|AIza[A-Za-z0-9_-]{35}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"
    ).ok()).as_ref()
}

/// Encoded Basic user/password shape. The caller applies its prose/word policy.
/// Oversized opaque values in this auth-scheme position are masked without
/// decoding, keeping work and allocations bounded.
pub fn has_basic_credential_shape(value: &str) -> bool {
    const DECODE_MAX_BYTES: usize = 16 * 1024;
    if value.len() < 8
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        return false;
    }
    if value.len() > DECODE_MAX_BYTES {
        return true;
    }
    [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
    ]
    .iter()
    .any(|engine| {
        engine
            .decode(value)
            .ok()
            .is_some_and(|decoded| decoded.contains(&b':'))
    })
}

fn secret_assignment_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(
        r#"(?i)(?:\b(?:[A-Za-z][A-Za-z0-9]*[_-])*(?P<field>password|passwd|pass[_-]?phrase|secret|client[_-]?secret|private[_-]?key|credentials|_?auth(?:[_-]?token)?|api[_-]?key|access[_-]?key|access[_-]?token|refresh[_-]?token|token|authorization)\b["']?\s*[:=]\s*|\b(?P<scheme>Bearer|Basic)\s+)(?P<value>["']|(?:Bearer|Basic)\s+[^\s"',;]+|[^\s"',;]+)"#
    ).ok()).as_ref()
}

fn secret_assignment_spans(input: &str, quoted: &mut QuotedValue) -> Vec<Span> {
    let mut spans = Vec::new();
    let continuation_kind = quoted.kind.unwrap_or(SecretKind::SecretValue);
    let mut cursor = quoted.consume(input);
    if cursor > 0 {
        spans.push(Span {
            start: 0,
            end: cursor,
            kind: continuation_kind,
        });
    }
    if quoted.active() {
        return spans;
    }
    if let Some(regex) = secret_assignment_regex() {
        for captures in regex.captures_iter(input) {
            let Some(value) = captures.name("value") else {
                continue;
            };
            if value.start() < cursor {
                continue;
            }
            if is_existing_redaction_marker(value.as_str()) {
                cursor = value.end();
                continue;
            }
            let kind = assignment_kind(
                captures.name("field").map(|field| field.as_str()),
                captures.name("scheme").map(|scheme| scheme.as_str()),
                value.as_str(),
            );
            let end = if matches!(value.as_str(), "\"" | "'") {
                quoted.start(input.as_bytes()[value.start()], kind);
                value.end() + quoted.consume(&input[value.end()..])
            } else {
                value.end()
            };
            spans.push(Span {
                start: value.start(),
                end,
                kind,
            });
            cursor = end;
            if quoted.active() {
                break;
            }
        }
    }
    spans
}

/// Whether the complete value is a marker emitted by this redactor.
/// Unknown kinds and appended text cannot exempt a credential from scanning.
pub fn is_redaction_marker(value: &str) -> bool {
    value == SENSITIVE_FILE_MARKER
        || value == SENSITIVE_PATH_MARKER
        || is_existing_redaction_marker(value)
}

fn is_existing_redaction_marker(value: &str) -> bool {
    redaction_markers().any(|marker| value == marker)
}

/// Earliest one-based column at which this entire line could be made of
/// placeholders and whitespace. The first and last may both be clipped.
/// Markers are ASCII. The column of a suffix cannot be smaller than its
/// offset in the marker, even if other file text preceded that marker.
pub fn legacy_marker_column(mut body: &str) -> Option<usize> {
    let mut column = 1;
    let mut first = true;
    while !body.is_empty() {
        let text = body.trim_start();
        if text.is_empty() {
            break;
        }
        let end = text.find(']').map_or(text.len(), |i| i + 1);
        let fragment = &text[..end];
        if first && text == body {
            column = redaction_markers()
                .filter_map(|marker| marker.find(fragment))
                .min()?
                + 1;
        } else if !redaction_markers().any(|marker| marker.starts_with(fragment)) {
            return None;
        }
        first = false;
        body = &text[end..];
    }
    Some(column)
}

/// Exact replacement strings, including those used by older numbered
/// file pages. Only legacy consumers need to recognize these on wire.
fn redaction_markers() -> impl Iterator<Item = &'static str> {
    use SecretKind::*;
    [
        PrivateKey,
        PrivateKeyMaterial,
        AwsAccessKey,
        ApiKey,
        GithubToken,
        SlackToken,
        GitlabToken,
        NpmToken,
        StripeApiKey,
        GoogleApiKey,
        Jwt,
        BearerToken,
        BasicAuth,
        Password,
        SecretValue,
        HighEntropy,
    ]
    .into_iter()
    .map(SecretKind::marker)
}

/// Classify the terminal field captured by the winning assignment rule. A
/// namespace prefix such as PASSWORD_RESET_ has no authority over TOKEN.
fn assignment_kind(field: Option<&str>, scheme: Option<&str>, value: &str) -> SecretKind {
    if scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"))
        || starts_with_auth_scheme(value, "bearer")
    {
        SecretKind::BearerToken
    } else if scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("basic"))
        || starts_with_auth_scheme(value, "basic")
    {
        SecretKind::BasicAuth
    } else {
        match field.map(str::to_ascii_lowercase).as_deref() {
            Some("api_key" | "api-key" | "apikey") => SecretKind::ApiKey,
            Some("password" | "passwd" | "passphrase" | "pass_phrase" | "pass-phrase") => {
                SecretKind::Password
            }
            _ => SecretKind::SecretValue,
        }
    }
}

fn starts_with_auth_scheme(value: &str, scheme: &str) -> bool {
    let Some(head) = value.get(..scheme.len()) else {
        return false;
    };
    head.eq_ignore_ascii_case(scheme)
        && value[scheme.len()..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
}

fn push_secret_lines(
    spans: &mut Vec<Span>,
    input: &str,
    start: usize,
    end: usize,
    kind: SecretKind,
) {
    // Preserve physical line numbering for fs_read, including empty lines.
    // Newlines count toward the quote window even though they remain visible.
    // Every line of the value renders its marker, an empty one included (a
    // zero-length span): otherwise an empty interior line would stay a blank
    // visible line and reveal where the value contains `\n\n`.
    let mut cursor = start;
    for line in input[start..end].split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        spans.push(Span {
            start: cursor,
            end: cursor + content.len(),
            kind,
        });
        cursor += line.len();
    }
}

/// Match the authority before path/query delimiters. Percent escapes remain
/// encoded; only the password capture is removed, preserving the username.
fn url_userinfo_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| {
            Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s:/?#@"<>]+:([^\s/?#@"<>]*)@"#).ok()
        })
        .as_ref()
}

/// Exceptions own the whole atom, including combining marks and punctuation
/// inside it. A regex's ASCII prefix cannot vouch for an opaque continuation.
fn whole_identifier_atom(input: &str, start: usize, end: usize) -> (usize, usize) {
    let separator = |ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
            )
    };
    let start = input[..start]
        .char_indices()
        .rev()
        .find(|(_, ch)| separator(*ch) || *ch == '=')
        .map_or(0, |(offset, ch)| offset + ch.len_utf8());
    let end = end + input[end..].find(separator).unwrap_or(input.len() - end);
    (start, end)
}

/// Only a complete Clippy index link can end its mask at a lint anchor.
/// Rust's JSON output also represents a following line break as an escape.
/// A query, another fragment or opaque continuation invalidates the match.
fn clippy_lint_link(atom: &str) -> bool {
    static LINK: OnceLock<Option<Regex>> = OnceLock::new();
    LINK.get_or_init(|| {
        Regex::new(concat!(
            r"\Ahttps://rust-lang\.github\.io/rust-clippy/",
            r"(?:master|rust-[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3})/index\.html#",
            r"([a-z]+(?:_[a-z]+)*)(?:\\(?:r\\)?n=?)?\z"
        ))
        .ok()
    })
    .as_ref()
    .and_then(|link| link.captures(atom))
    .is_some_and(|captures| {
        let lint = &captures[1];
        // Never shorten the span of a second entropy candidate.
        lint.len() < 26 && is_code_identifier(lint)
    })
}

fn identifier_candidate_regex() -> Option<&'static Regex> {
    static REGEX: OnceLock<Option<Regex>> = OnceLock::new();
    REGEX
        .get_or_init(|| Regex::new(r"[A-Za-z0-9_+/.\\:~-]{26,}={0,2}").ok())
        .as_ref()
}

// Source punctuation also occurs in labeled credentials and compact
// addresses. Neither is evidence for a readable source name. This guard
// only applies to values that already passed the entropy threshold.
fn private_source_context(prefix: &str, value: &str) -> bool {
    static LABEL: OnceLock<Option<Regex>> = OnceLock::new();
    static ADDRESS: OnceLock<Option<Regex>> = OnceLock::new();
    let label = LABEL.get_or_init(|| {
        let pattern = crate::credential_context::LABELED_TOKEN.as_str();
        Regex::new(&format!(r"(?:{pattern})\z")).ok()
    });
    let address = ADDRESS.get_or_init(|| {
        Regex::new(r"(?i).+(?:@|-at-)[\p{L}\p{M}\p{N}-]+(?:\.|-dot-)\p{L}[\p{L}\p{M}\p{N}-]+").ok()
    });
    label
        .as_ref()
        .is_some_and(|re| re.is_match(prefix.trim_end_matches(['\'', '"', '`'])))
        || address.as_ref().is_some_and(|re| re.is_match(value))
}

fn is_non_secret_carrier(prefix: &str, value: &str, policy: RedactionPolicy) -> bool {
    let value = value.trim_end_matches(['.', ':']);
    if is_identifier(value)
        || (policy != RedactionPolicy::UnstableIdentifier
            && is_code_identifier(value)
            && !private_source_context(prefix, value))
        || is_file_path(value)
    {
        return true;
    }
    // The exact explicit pointer additionally permits conventional tagged
    // identifiers. Never exempt an arbitrary labelled random token.
    if policy == RedactionPolicy::ExplicitPath
        && ["thread-", "run-", "session-", "thread_", "run_", "session_"]
            .iter()
            .any(|prefix| value.strip_prefix(prefix).is_some_and(is_identifier))
    {
        return true;
    }
    // One decoding layer, bounded to a small carrier. This is deliberately
    // not a general "printable base64" exemption (credentials are printable).
    if value.len() > 4096 {
        return false;
    }
    [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .any(|engine| {
        engine
            .decode(value)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .is_some_and(|decoded| {
                (is_identifier(&decoded) || is_file_path(&decoded))
                    && !extended_secret_regex().is_some_and(|regex| regex.is_match(&decoded))
                    && !secret_assignment_regex().is_some_and(|regex| regex.is_match(&decoded))
                    && !is_sensitive_path(Path::new(&decoded))
            })
    })
}

fn is_identifier(value: &str) -> bool {
    if let Some(digest) = value.strip_prefix("HEAD:") {
        return digest.len() == 40 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(uuid) = value
        .strip_prefix("urn:uuid:")
        .or_else(|| value.strip_prefix("thread-"))
    {
        return is_uuid(uuid);
    }
    let value = value
        .strip_prefix("sha256:")
        .or_else(|| value.strip_prefix("blake3:"))
        .unwrap_or(value);
    if matches!(value.len(), 32 | 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return true;
    }
    if is_uuid(value) || is_cid_v0(value) {
        return true;
    }
    value.len() == 26
        && value.as_bytes()[0] <= b'7'
        && value
            .bytes()
            .all(|byte| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&byte.to_ascii_uppercase()))
}

// Public-domain Webster's Second word list shipped by BSD/macOS, lowercased
// and sorted. Shared by provider prose and source-word judgment.
static ENGLISH_WORDS: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| include_str!("english_words.txt").lines().collect());

/// Whether a word belongs to the bundled English vocabulary, including ordinary inflections.
pub fn is_english_word(word: &str) -> bool {
    let lower = word.replace('\u{2019}', "'").to_ascii_lowercase();
    ENGLISH_WORDS.binary_search(&lower.as_str()).is_ok()
        || ["n't", "'t", "'s", "'re", "'ve", "'d", "'ll", "'m"]
            .iter()
            .any(|suffix| lower.strip_suffix(suffix).is_some_and(is_english_word))
        || ["ies", "ied"].iter().any(|suffix| {
            lower.strip_suffix(suffix).is_some_and(|stem| {
                ENGLISH_WORDS
                    .binary_search(&format!("{stem}y").as_str())
                    .is_ok()
            })
        })
        || ["s", "es", "ed", "ing"].iter().any(|suffix| {
            lower.strip_suffix(suffix).is_some_and(|stem| {
                ENGLISH_WORDS.binary_search(&stem).is_ok()
                    || ENGLISH_WORDS
                        .binary_search(&format!("{stem}e").as_str())
                        .is_ok()
                    || matches!(*suffix, "ed" | "ing")
                        && stem.as_bytes().split_last().is_some_and(|(last, rest)| {
                            rest.last() == Some(last)
                                && last.is_ascii_alphabetic()
                                && !b"aeiou".contains(last)
                                && stem
                                    .get(..stem.len() - 1)
                                    .is_some_and(|base| ENGLISH_WORDS.binary_search(&base).is_ok())
                        })
            })
        })
}

/// Dictionary words supply independent evidence for readable source
/// components, including compounds without CamelCase separators.
fn is_dictionary_source_component(value: &str) -> bool {
    if !value.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return false;
    }
    let mut reachable = vec![false; value.len() + 1];
    reachable[0] = true;
    for start in 0..value.len() {
        if !reachable[start] {
            continue;
        }
        for end in start + 3..=value.len() {
            if is_english_word(&value[start..end]) {
                reachable[end] = true;
            }
        }
    }
    reachable[value.len()]
}

/// Ordinary source-code identifiers — snake_case, CamelCase, SCREAMING_CASE,
/// kebab-case, and dotted/`::`-joined paths of those — are not secrets even at
/// high entropy (972 precision fix: `unittest -v` names such as
/// `test_unreadable_file_exit_code (test_wordfreq.OrderingTests)`).
/// Word shape and the bundled dictionary distinguish readable components.
/// Separated words or independent dictionary evidence keep opaque blobs
/// (hex, base58, base64 and lowercase noise) redacted,
/// and credential context, known secret patterns, PEM state, and the lockdown
/// classifier all still win before this exemption is consulted.
fn is_code_identifier(value: &str) -> bool {
    source_identifier(value, false)
}

fn source_identifier(value: &str, in_frame: bool) -> bool {
    // Borrow/dereference operators belong to a complete source expression.
    // Only leading operators are grammar; an opaque continuation still makes
    // the whole atom ineligible. Bound the original atom before stripping.
    if value.len() > 128 {
        return false;
    }
    let value = value.trim_start_matches(['&', '*']);
    let value = value.strip_prefix(['@', '#']).unwrap_or(value);
    let value = value.trim_start_matches('$');
    let value = value.strip_suffix(['!', '?']).unwrap_or(value);
    if !value.nfkc().eq(value.chars()) || value.contains("://") {
        return false;
    }
    let mut words = 0usize;
    for segment in value.split(['.', ':', '$', '#', '/', '+', '-', '@']) {
        // Repeated language joiners and generated lambda/line indices are
        // syntax outside identifiers. They never contribute word evidence.
        if segment.is_empty()
            || (segment.len() <= 5 && segment.bytes().all(|byte| byte.is_ascii_digit()))
        {
            continue;
        }
        let Some(segment_words) = source_segment_words(segment, in_frame) else {
            return false;
        };
        words = words.saturating_add(segment_words);
    }
    words >= 2
}

/// A capital is part of the dictionary spelling only for a complete word.
/// Do not lowercase arbitrary CamelCase, acronyms or opaque neighbours.
fn frame_dictionary_word(word: &str) -> bool {
    word.as_bytes().split_first().is_some_and(|(first, tail)| {
        first.is_ascii_uppercase()
            && !tail.is_empty()
            && tail.iter().all(u8::is_ascii_lowercase)
            && is_english_word(word)
    })
}

fn source_segment_words(segment: &str, in_frame: bool) -> Option<usize> {
    let shape = code_identifier_shape(segment)?;
    if !source_letter_runs_are_readable(segment, in_frame) {
        return None;
    }
    let mut segment_words = 0usize;
    for word in shape.split('_').filter(|word| !word.is_empty()) {
        let bytes = word.as_bytes();
        if bytes.len() <= 1
            || (bytes.len() <= 5
                && bytes[0].is_ascii_alphanumeric()
                && bytes[1..].iter().all(u8::is_ascii_digit))
        {
            continue;
        }
        let mut count = segment_camel_words(word)?;
        if word.len() >= 16 && count < 2 && looks_high_entropy(word) {
            if !(is_dictionary_source_component(word) || in_frame && frame_dictionary_word(word)) {
                return None;
            }
            count = 2;
        }
        segment_words = segment_words.saturating_add(count);
    }
    // A word-shaped neighbour cannot vouch for a long opaque segment.
    if segment.len() >= 16 && segment_words < 2 && looks_high_entropy(segment) {
        return None;
    }
    Some(segment_words)
}

/// UAX #31 defines identifier membership. Source exceptions require one
/// script, plus Common/Inherited characters. The ASCII shape supplies only
/// word evidence; it never determines Unicode validity or script membership.
fn code_identifier_shape(segment: &str) -> Option<Cow<'_, str>> {
    let mut chars = segment.chars();
    let first = chars.next()?;
    if !(first == '_' || unicode_ident::is_xid_start(first))
        || !chars.all(unicode_ident::is_xid_continue)
    {
        return None;
    }
    let mut script = None;
    for ch in segment.chars() {
        let current = ch.script();
        if matches!(current, Script::Common | Script::Inherited) {
            continue;
        }
        if script.is_some_and(|previous| previous != current) {
            return None;
        }
        script = Some(current);
    }
    if segment.is_ascii() {
        return Some(Cow::Borrowed(segment));
    }
    Some(Cow::Owned(
        segment
            .chars()
            .filter(|ch| !is_source_mark(*ch))
            .map(|ch| {
                if ch.is_ascii() {
                    ch
                } else if ch.is_uppercase() {
                    'Z'
                } else if ch.is_alphabetic() || unicode_ident::is_xid_start(ch) {
                    'a'
                } else if is_source_decimal_digit(ch) {
                    '0'
                } else {
                    // Other valid continuations separate identifier words;
                    // a neighbour cannot hide an opaque word behind one.
                    '_'
                }
            })
            .collect(),
    ))
}

/// Check each maximal letter run before combining source-word evidence.
/// A case or script change ends a run, as does a non-letter continuation.
fn source_letter_runs_are_readable(segment: &str, in_frame: bool) -> bool {
    let mut run_start = 0;
    let mut previous = None;
    let readable = |start: usize, end: usize| {
        let run = &segment[start..end];
        if !looks_high_entropy(run) || is_dictionary_source_component(run) {
            return true;
        }
        // Only a single preceding initial may join this exact lowercase run.
        in_frame
            && start > 0
            && segment.as_bytes()[start - 1].is_ascii_uppercase()
            && (start == 1 || !segment.as_bytes()[start - 2].is_ascii_uppercase())
            && frame_dictionary_word(&segment[start - 1..end])
    };
    for (offset, ch) in segment.char_indices() {
        let letter = ch.is_alphabetic() && !is_source_mark(ch);
        let kind = (ch.script(), ch.is_uppercase(), ch.is_lowercase());
        if !letter || previous.is_some_and(|previous| previous != kind) {
            if !readable(run_start, offset) {
                return false;
            }
            run_start = offset;
        }
        if letter {
            previous = Some(kind);
        } else {
            run_start = offset + ch.len_utf8();
            previous = None;
        }
    }
    readable(run_start, segment.len())
}

fn is_source_decimal_digit(ch: char) -> bool {
    static DIGIT: OnceLock<Option<Regex>> = OnceLock::new();
    DIGIT
        .get_or_init(|| Regex::new(r"\A\p{Nd}\z").ok())
        .as_ref()
        .is_some_and(|regex| regex.is_match(ch.encode_utf8(&mut [0; 4])))
}

fn is_source_mark(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    static MARK: OnceLock<Option<Regex>> = OnceLock::new();
    MARK.get_or_init(|| Regex::new(r"\A\p{M}\z").ok())
        .as_ref()
        .is_some_and(|regex| regex.is_match(ch.encode_utf8(&mut [0; 4])))
}

/// One separator-free identifier segment. Camel humps need a real lowercase
/// tail after a single capital (or a familiar two-letter source word),
/// acronym runs need two capitals, and digits
/// may appear only as one short trailing run ("Tests", "wordfreq",
/// "HTTPServer", "URLs", "sha256"). Returns the number of words spelled, or
/// `None` when the segment does not scan as words.
fn segment_camel_words(segment: &str) -> Option<usize> {
    // Uppercase words in the regression corpus top out at seven bytes
    // (`PROCESS`). Runs of twelve or more are much more likely to be opaque
    // payloads than source-code acronyms, including when followed by digits.
    const MAX_ACRONYM_WORD_BYTES: usize = 11;

    let bytes = segment.as_bytes();
    let mut words = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let trailing =
                bytes[index..].iter().all(u8::is_ascii_digit) && bytes.len() - index <= 4;
            return (index > 0 && trailing).then_some(words);
        }
        let upper = bytes[index..]
            .iter()
            .take_while(|byte| byte.is_ascii_uppercase())
            .count();
        let lower = bytes[index + upper..]
            .iter()
            .take_while(|byte| byte.is_ascii_lowercase())
            .count();
        let digits = bytes[index + upper + lower..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if lower == 0 && upper.saturating_add(digits) > MAX_ACRONYM_WORD_BYTES {
            return None;
        }
        words = words.saturating_add(match (upper, lower) {
            (2..=MAX_ACRONYM_WORD_BYTES, tail) if tail >= 2 => 2,
            (2..=MAX_ACRONYM_WORD_BYTES, _) => 1,
            (0 | 1, tail) if tail >= 2 => 1,
            // Familiar words and source abbreviations can have a one-letter
            // lowercase tail.
            // Arbitrary alternating-case pairs remain opaque token evidence.
            (1, 1)
                if matches!(
                    &bytes[index..index + 2],
                    b"Am"
                        | b"An"
                        | b"As"
                        | b"At"
                        | b"Be"
                        | b"By"
                        | b"Db"
                        | b"Do"
                        | b"Fn"
                        | b"Go"
                        | b"He"
                        | b"Id"
                        | b"If"
                        | b"In"
                        | b"Io"
                        | b"Ip"
                        | b"Is"
                        | b"It"
                        | b"Me"
                        | b"My"
                        | b"No"
                        | b"Of"
                        | b"Ok"
                        | b"On"
                        | b"Or"
                        | b"Os"
                        | b"Rx"
                        | b"So"
                        | b"To"
                        | b"Tv"
                        | b"Tx"
                        | b"Ui"
                        | b"Up"
                        | b"Us"
                        | b"We"
                ) =>
            {
                1
            }
            // A single trailing capital ("optionA"), never a leading one.
            (1, 0) if index > 0 && index + 1 == bytes.len() => 1,
            _ => return None,
        });
        index += upper + lower;
    }
    Some(words)
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// CIDv0 is base58btc of a 34-byte SHA-256 multihash (0x12, 0x20, digest).
/// An arbitrary base58/random token is not an identifier exemption.
fn is_cid_v0(value: &str) -> bool {
    if value.len() != 46 || !value.starts_with("Qm") {
        return false;
    }
    let mut decoded = [0u8; 34];
    for byte in value.bytes() {
        let Some(digit) = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
            .iter()
            .position(|candidate| *candidate == byte)
        else {
            return false;
        };
        let mut carry = digit as u16;
        for place in decoded.iter_mut().rev() {
            carry += u16::from(*place) * 58;
            *place = carry as u8;
            carry >>= 8;
        }
        if carry != 0 {
            return false;
        }
    }
    decoded[..2] == [0x12, 0x20]
}

/// The public run_id field supplies context that a bare random value lacks.
/// Run IDs may use mixed-case alphanumerics, including non-base58 letters.
fn is_public_run_id(prefix: &str, value: &str) -> bool {
    prefix.strip_suffix("run_id=").is_some_and(|before| {
        !before.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    }) && (26..=64).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Scoped packages are complete path components, never arbitrary userinfo or
/// an opaque continuation of an otherwise public source identifier.
fn path_scopes_are_valid(value: &str) -> bool {
    let package_name = |name: &str| {
        name.bytes().any(|byte| byte.is_ascii_lowercase())
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
            })
    };
    let mut components = value.split(['/', '\\']).peekable();
    while let Some(component) = components.next() {
        if component.contains('@') {
            if let Some(scope) = component.strip_prefix('@') {
                if !package_name(scope)
                    || !components.peek().is_some_and(|name| {
                        package_name(name.split('@').next().unwrap_or_default())
                    })
                {
                    return false;
                }
            } else {
                let Some((name, version)) = component.split_once('@') else {
                    return false;
                };
                if components.peek().is_some()
                    || !package_name(name)
                    || !public_path_version(version)
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Complete release metadata on the final path component, not an arbitrary
/// account or opaque suffix. Numeric releases share the prose digit bound.
fn public_path_version(value: &str) -> bool {
    if value.is_empty() || value.len() > 32 {
        return false;
    }
    let tag = |part| {
        matches!(
            part,
            "latest" | "next" | "canary" | "stable" | "dev" | "alpha" | "beta" | "rc" | "preview"
        )
    };
    if value.split('.').all(tag) {
        return true;
    }
    let value = value.strip_prefix('v').unwrap_or(value);
    let (numeric, release) = value
        .split_once('-')
        .map_or((value, None), |(n, r)| (n, Some(r)));
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    (1..=8).contains(&digits)
        && numeric
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && release.is_none_or(|release| {
            release.split('.').all(|part| {
                tag(part)
                    || !part.is_empty()
                        && part.len() <= 4
                        && part.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
}

/// A complete path ending in public package/model release metadata. For an
/// exception, pass the whole canonical atom, including opaque continuations.
pub fn is_public_versioned_path(value: &str) -> bool {
    let value = value.trim_end_matches(['.', ':']);
    value.contains(['/', '\\'])
        && value
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|component| component.contains('@') && !component.starts_with('@'))
        && is_file_path(value)
}

fn is_file_path(value: &str) -> bool {
    let value = value.trim_end_matches(['.', ':']);
    if value.contains('=')
        || value.contains("://")
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/\\._-~:@".contains(c))
        || !path_scopes_are_valid(value)
    {
        return false;
    }
    let qualified = value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with("~/")
        || value.contains('\\')
        || (value.len() > 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && value.as_bytes()[2] == b'/');
    if qualified {
        return true;
    }
    // A directory-free UUID filename needs a conventional extension, not just
    // a dot appended to random bytes. Credential-shaped suffixes still win.
    if let Some((stem, extensions)) = value.split_once('.')
        && is_uuid(stem)
        && extensions.split('.').all(|extension| {
            (1..=10).contains(&extension.len())
                && extension.bytes().all(|byte| byte.is_ascii_lowercase())
        })
    {
        return true;
    }
    let mut components = value.trim_start_matches('/').split('/');
    let first = components.next().unwrap_or_default();
    let has_directory = components.next().is_some();
    let has_extension = Path::new(value).extension().is_some();
    // The complete version was validated above; it supplies the same path
    // evidence as a conventional filename extension, including dotted roots.
    let has_version = value
        .rsplit(['/', '\\'])
        .next()
        .is_some_and(|component| component.contains('@') && !component.starts_with('@'));
    // A slash alone is also legal in random base64. Require a filename
    // extension or a conventional directory root (workspace, Users, etc.).
    // Digest/UUID directory roots are already recognized non-secret carriers.
    let named_directory = first.len() >= 3
        && first.as_bytes()[0].is_ascii_alphabetic()
        && first.as_bytes()[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || matches!(*byte, b'_' | b'-'));
    ((has_extension || has_version) && (has_directory || value.starts_with('/')))
        || (has_directory && (named_directory || is_identifier(first)))
}

fn looks_high_entropy(value: &str) -> bool {
    let mut counts = [0usize; 256];
    for byte in value.bytes() {
        counts[usize::from(byte)] = counts[usize::from(byte)].saturating_add(1);
    }
    if counts.iter().filter(|count| **count > 0).count() < 8 {
        return false;
    }
    let length = value.len() as f64;
    let entropy = counts
        .iter()
        .filter(|count| **count > 0)
        .fold(0.0, |entropy, count| {
            let probability = *count as f64 / length;
            entropy - probability * probability.log2()
        });
    entropy >= 3.5
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod redact_tests;

#[cfg(test)]
#[path = "redact_lockdown_tests.rs"]
mod lockdown_tests;
