//! Personal-data redaction for owner-local provider prose (lane
//! 973-provider-error-detail-fixes, orchestrator ruling 2026-10-04).
//!
//! Unknown provider text is withheld from every shareable surface, but it is
//! still shown to the owner (TUI, CLI print, owner-UID watch stream) and kept
//! in the local journal. Two kinds of content are removed from that text even
//! there:
//!
//! - **Email addresses** ([`redact_email_addresses`]). Ordinary and common
//!   obfuscated mailboxes are removed; remote targets and version/model IDs
//!   are exempt only under the narrow rules next to [`remote_target`].
//! - **URL capabilities** are masked per segment before the shared scanner.
//!   Only bundled dictionary words, bounded versions/IDs and documented public
//!   model/package atoms survive. Userinfo, capabilities in query values and
//!   fragments are masked; exact documented protocol/UI metadata stays public.
//! - **Echoed request data** ([`omit_structured_echo`]). A JSON-like span is
//!   omitted when a quoted or unquoted key names request content (or a Haider error-wire
//!   field), or its length reaches 256 characters. Short diagnostic objects
//!   and enum lists survive, with email and long quoted values still redacted.
//!   Provider error envelopes retain diagnostic `message`, `description` and
//!   `reason` values, with secret spans masked; request keys still take precedence over that exception.

use haider_tools::frames::{SOURCE_EXTENSIONS, source_frames};
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// Replacement for an email address.
pub(crate) const EMAIL_REDACTED: &str = "[email redacted]";
/// Replacement for an echoed JSON object/array.
pub(crate) const JSON_OMITTED: &str = "[request data omitted]";
/// Replacement for a long quoted value.
pub(crate) const QUOTED_OMITTED: &str = "\"[long quoted value omitted]\"";
/// Quoted values at least this many characters long are omitted. Single-quoted
/// values are scanned only inside kept structures, avoiding prose apostrophes.
const LONG_QUOTED_CHARS: usize = 80;
const LARGE_STRUCTURE_CHARS: usize = 256;
const REQUEST_KEYS: &[&str] = &[
    "messages",
    "input",
    "inputs",
    "contents",
    "prompt",
    "system",
    "content",
    "parts",
    "text",
    "tools",
    "instructions",
    "input_schema",
    "systeminstruction",
    "systemprompt",
    // A provider error cannot legitimately assign Haider's error-wire fields;
    // treating such an object as data prevents local wire-field injection.
    "detail",
    "provider_raw_detail",
    "local_message_detail",
    "explanation",
];

const ATOM: &str = r"[\p{L}\p{N}\p{M}!#$%&'*+/=?^_`{|}~-]+";
const OPEN: &str = r"[\[({<]";
const CLOSE: &str = r"[\])}>]";
const LABEL: &str = r"[\p{L}\p{N}\p{M}](?:[\p{L}\p{N}\p{M}-]{0,61}[\p{L}\p{N}\p{M}])?";
const TLD: &str = r"\p{L}[\p{L}\p{N}\p{M}-]{0,61}[\p{L}\p{N}\p{M}]";
// Spoken forms use unbounded label repetition: counted Unicode repetitions
// make the combined spoken pattern exceed regex's compiled-size limit.
const SPOKEN_LABEL: &str = r"[\p{L}\p{N}\p{M}](?:[\p{L}\p{N}\p{M}-]*[\p{L}\p{N}\p{M}])?";
const SPOKEN_TLD: &str = r"\p{L}[\p{L}\p{N}\p{M}-]*[\p{L}\p{N}\p{M}]";

fn dot_separator() -> String {
    // Whitespace before a real dot establishes obfuscation. Letting a plain
    // trailing period consume following spaces would eat the next sentence.
    format!(
        r"(?:[.．。]|\s+[.．。]\s*|\s*{OPEN}\s*(?i:dot)\s*{CLOSE}\s*|\s+(?i:dot)\s+|\s*-(?i:dot)-\s*)"
    )
}

#[allow(clippy::expect_used)]
static ADDRESS_DOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&dot_separator()).expect("shared address dot grammar"));

#[allow(clippy::expect_used)]
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    let dot = dot_separator();
    let at = format!(r"(?:@|﹫|(?i:%40|&#(?:0*64|x0*40);|&commat;)|{OPEN}\s*(?i:at)\s*{CLOSE})");
    let local = format!(r#"(?:{ATOM}(?:{dot}{ATOM})*|"(?:\\.|[^"\\\r\n]){{1,64}}")"#);
    let pattern = format!(r"(?P<local>{local})\s*{at}\s*(?:{LABEL}{dot})+{TLD}");
    Regex::new(&pattern).expect("static email pattern")
});

#[allow(clippy::expect_used)]
static SPOKEN_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    // Explicit mail context can introduce a spaced local part. Punctuation
    // makes a dotted local begin at its own address atom.
    let local_at = format!(
        r"(?P<local>(?:[\p{{L}}\p{{N}}\p{{M}}]+\s+){{1,2}}[\p{{L}}\p{{N}}\p{{M}}]+|{ATOM}(?:[.．。]{ATOM})*)(?:\s+(?i:at)\s+|\s*-(?i:at)-\s*)"
    );
    let dot = dot_separator();
    let pattern = format!("{local_at}(?P<domain>(?:{SPOKEN_LABEL}{dot})+{SPOKEN_TLD})\\b");
    Regex::new(&pattern).expect("static spoken email pattern")
});

const REMOTE_COMMANDS: &[&str] = &["ssh", "scp", "sftp", "mosh", "rsync"];
const MAIL_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "yahoo.com",
    "icloud.com",
    "me.com",
    "proton.me",
    "protonmail.com",
    "aol.com",
    "fastmail.com",
    "mail.ru",
    "qq.com",
    "163.com",
];

fn personal_remote_address(found: &str) -> bool {
    let Some((local, domain)) = found.split_once('@') else {
        return found.contains("%40") || found.contains("&#") || found.contains("&commat;");
    };
    let domain = domain.to_ascii_lowercase();
    (local.contains('.') || local.contains('+'))
        || local.contains("%40")
        || MAIL_DOMAINS.contains(&domain.as_str())
        || domain.starts_with("gmx.")
        || domain.starts_with("yandex.")
}

#[allow(clippy::expect_used)]
static NETWORK_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i:https?|ftps?|sftp|git|wss?|s3|gs)://[^\s<>"']+"#).expect("network URL")
});

#[allow(clippy::expect_used)]
static SCHEMELESS_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*\.[A-Za-z]{2,}(?::[0-9]+)?/[^\s<>"']+"#)
        .expect("schemeless host/path URL")
});

#[allow(clippy::expect_used)]
static ENCODED_CREDENTIAL_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[A-Za-z0-9_-]+={0,2}(?:\.[A-Za-z0-9_-]*={0,2}){2,}(?::[0-9]+)?/[^\s<>"']+"#)
        .expect("encoded credential host/path")
});

#[allow(clippy::expect_used)]
static ROUTING_ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9][A-Za-z0-9._-]*)(?::[0-9]{1,5})?")
        .expect("bare routing address")
});

static URL_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| include_str!("url_words.txt").lines().collect());

const MASKED_URL_ATOM: &str = "[REDACTED:high_entropy]";

#[allow(clippy::expect_used)]
static PROTECTED_URI_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("\u{e000}[0-9]+\u{e001}").expect("protected URI marker"));

// Both local assignment recognition and scanner-context preservation use this
// grammar. Include the shared scanner's field aliases and namespaces, with the
// local policy's plurals and spaced forms; the value still needs secret shape.
const CREDENTIAL_FIELD: &str = r"_?(?:[A-Za-z][A-Za-z0-9]*[_-])*(?:(?:(?:api|access|refresh|client|security|secret|private|x[ _-]api)[ _-]*)?(?:keys?|tokens?|secrets?|passwords?|credentials?|auth(?:orization)?s?|bearers?)|passwd|pass[ _-]?phrases?|auth[ _-]?tokens?)";

const AUTH_SCHEME_PREFIX: &str = r"(?:Token|Bearer|Basic)\s+";

#[allow(clippy::expect_used)]
static LABELED_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"(?i)\b({CREDENTIAL_FIELD}\b(?:\\*["'])?\s*(?:[:=]\s*|\s+is\s+)(?:{AUTH_SCHEME_PREFIX})?|{AUTH_SCHEME_PREFIX})"#))
        .expect("explicitly labeled credential")
});

#[allow(clippy::expect_used)]
static AUTH_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b{AUTH_SCHEME_PREFIX}")).expect("diagnostic auth scheme")
});

/// Scheme values are scanned before URI/identifier shielding. In this context
/// only credential shape can preserve a value, never a source/public exception.
pub(crate) fn redact_scheme_tokens(text: &str) -> String {
    redact_labeled_values(text, &AUTH_SCHEME)
}

fn dictionary_word(word: &str) -> bool {
    haider_tools::is_english_word(word)
}

// NFKC preserves several typographic hyphens as non-ASCII dash punctuation.
#[allow(clippy::expect_used)]
static DASH_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\p{Pd}").expect("Unicode dash punctuation"));

fn dictionary_compound(value: &str) -> bool {
    let normalized = DASH_PUNCTUATION.replace_all(value, "-");
    dictionary_word(&normalized)
        || normalized.contains('-')
            && normalized
                .split('-')
                .all(|word| !word.is_empty() && dictionary_word(word))
}

fn secret_shaped(value: &str) -> bool {
    let value = value
        .trim_matches(['\'', '"'])
        .trim_end_matches(['.', ':', ';', ',']);
    // Whitespace phrases and dictionary-word compounds have English grammar.
    // Arbitrary punctuation between dictionary words remains secret evidence.
    let dictionary = value.chars().any(char::is_alphabetic)
        && value.split_whitespace().all(|part| {
            let part = part
                .trim_start_matches(['(', '[', '{', '<', '"', '\''])
                .trim_end_matches([
                    '.', ',', ':', ';', '!', '?', '(', ')', '[', ']', '{', '}', '<', '>', '"', '\'',
                ]);
            dictionary_compound(part)
                || part.bytes().all(|byte| byte.is_ascii_digit())
                    && value.contains(char::is_whitespace)
        });
    value.chars().count() >= 8
        && !dictionary
        && !masked_credential_hint(value)
        && !matches!(value, MASKED_URL_ATOM | "[REDACTED]")
        && (value.chars().any(char::is_numeric)
            || value.bytes().all(|byte| byte.is_ascii_hexdigit())
            || value.chars().any(char::is_uppercase) && value.chars().any(char::is_lowercase)
            || value
                .chars()
                .any(|ch| !ch.is_alphanumeric() && !ch.is_whitespace()))
}

/// Provider key hints reveal at most a short suffix after a run of mask
/// characters. An arbitrary credential containing `*` receives no exemption.
pub(crate) fn masked_credential_hint(value: &str) -> bool {
    let value = value
        .trim_matches(['\'', '"'])
        .trim_end_matches(['.', ',', ';']);
    let Some((prefix, rest)) = value.split_once("****") else {
        return false;
    };
    let hint = rest.trim_start_matches('*');
    matches!(
        prefix.to_ascii_lowercase().as_str(),
        "" | "sk-" | "sk-proj-" | "sk-ant-api03-" | "xai-"
    ) && hint.len() <= 8
        && hint.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Explicit assignments and Unicode-whitespace HTTP auth schemes require a
/// credential-shaped value. Status words and ordinary auth prose carry no
/// secret evidence merely because of a label.
pub(crate) fn redact_labeled_tokens(text: &str) -> String {
    redact_labeled_values(text, &LABELED_TOKEN)
}

fn redact_labeled_values(text: &str, labels: &Regex) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(caps) = labels.captures(&text[cursor..]) {
        let Some(prefix) = caps.get(0) else { break };
        let start = cursor + prefix.end();
        let (length, quote) = labeled_value(&text[start..]);
        if length == 0 {
            output.push_str(&text[cursor..start]);
            cursor = start;
            continue;
        }
        let end = start + length;
        let value = &text[start..end];
        output.push_str(&text[cursor..start]);
        let masked = if value.contains(['\u{e000}', '\u{e001}']) {
            mask_beside_protected_uris(value)
        } else {
            let candidate = credential_value(value);
            let introducer = prefix.as_str().trim_end().as_bytes();
            let basic = introducer
                .get(introducer.len().saturating_sub(b"Basic".len())..)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"Basic"));
            let basic_value = candidate.trim_end_matches(['.', ':', ';', ',']);
            (secret_shaped(&candidate)
                || basic
                    && !dictionary_word(basic_value)
                    && haider_tools::has_basic_credential_shape(basic_value))
            .then(|| format!("{quote}{MASKED_URL_ATOM}{quote}"))
        };
        if let Some(masked) = masked {
            output.push_str(&masked);
            cursor = end;
        } else {
            // A harmless value can itself introduce a later assignment or
            // auth scheme. Resume at its start so no such label is skipped.
            cursor = start;
        }
    }
    output.push_str(&text[cursor..]);
    output
}

/// Edge punctuation of a word inside a quoted or bracketed labelled value.
const VALUE_WORD_EDGES: &[char] = &[
    '(', ')', '[', ']', '{', '}', '<', '>', '"', '\'', '\\', '`', ',', '.', ':', ';', '!', '?',
];

/// A labelled value that contains protected URI markers (sanitized URLs, IP
/// routes, Node internal paths) keeps those markers, but a URI never vouches
/// for the rest of the value. The remaining words are judged with the same
/// secret-shape rule as an ordinary value; when they carry secret evidence,
/// every remaining word other than a dictionary word is masked in place.
/// Returns `None` when nothing needs masking.
fn mask_beside_protected_uris(value: &str) -> Option<String> {
    #[allow(clippy::expect_used)]
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^\\s\u{e000}\u{e001}]+").expect("labelled value word"));
    let mut words = Vec::new();
    let mut gap_start = 0;
    let gaps = PROTECTED_URI_MARKER
        .find_iter(value)
        .map(|marker| (marker.start(), marker.end()))
        .chain(std::iter::once((value.len(), value.len())));
    for (marker_start, marker_end) in gaps {
        for found in WORD.find_iter(&value[gap_start..marker_start]) {
            let word = found.as_str();
            let core = word.trim_start_matches(VALUE_WORD_EDGES);
            let lead = word.len() - core.len();
            let core = core.trim_end_matches(VALUE_WORD_EDGES);
            // Earlier masks and provider key-suffix hints carry no evidence.
            if !core.is_empty() && !existing_mask(core) && !masked_credential_hint(core) {
                let begin = gap_start + found.start() + lead;
                words.push((begin, begin + core.len()));
            }
        }
        gap_start = marker_end;
    }
    // Line/column and other separated numbers beside a URI are diagnostics,
    // as whole-digit words are in an ordinary phrase; a value made only of
    // numbers is still judged as one value.
    if words
        .iter()
        .any(|&(begin, end)| !numeric_word(&value[begin..end]))
    {
        words.retain(|&(begin, end)| !numeric_word(&value[begin..end]));
    }
    let joined = words
        .iter()
        .map(|&(begin, end)| &value[begin..end])
        .collect::<Vec<_>>()
        .join(" ");
    if !secret_shaped(&joined) {
        return None;
    }
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    for (begin, end) in words {
        let word = &value[begin..end];
        if dictionary_word(word) {
            continue;
        }
        output.push_str(&value[cursor..begin]);
        output.push_str(MASKED_URL_ATOM);
        cursor = end;
    }
    output.push_str(&value[cursor..]);
    Some(output)
}

fn numeric_word(word: &str) -> bool {
    word.bytes().any(|byte| byte.is_ascii_digit())
        && word
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b'.' | b',' | b'-' | b'/'))
}

/// A mask emitted by an earlier pass, seen without its brackets.
fn existing_mask(word: &str) -> bool {
    word == "REDACTED"
        || word.starts_with("REDACTED:") && haider_tools::is_redaction_marker(&format!("[{word}]"))
}

/// A string may itself be JSON-escaped. Its quote delimiter has N preceding
/// backslashes; escaped value quotes have a different backslash parity.
fn labeled_value(text: &str) -> (usize, &str) {
    if text.starts_with(['[', '(', '{', '<']) {
        let mut stack = Vec::new();
        let mut quote = None;
        let mut escaped = false;
        for (offset, ch) in text.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if let Some(delimiter) = quote {
                if ch == delimiter {
                    quote = None;
                }
            } else if matches!(ch, '"' | '\'') {
                quote = Some(ch);
            } else if let Some(close) = match ch {
                '[' => Some(']'),
                '(' => Some(')'),
                '{' => Some('}'),
                '<' => Some('>'),
                _ => None,
            } {
                stack.push(close);
            } else if stack.last() == Some(&ch) {
                stack.pop();
                if stack.is_empty() {
                    let end = offset + ch.len_utf8();
                    // A marker-shaped prefix does not exempt its contiguous
                    // suffix from the labelled-value rule.
                    return (end + unquoted_value_end(&text[end..]), "");
                }
            }
        }
        return (text.len(), "");
    }
    let slashes = text.bytes().take_while(|byte| *byte == b'\\').count();
    let quote = text.as_bytes().get(slashes).copied();
    if let Some(quote @ (b'"' | b'\'')) = quote {
        let delimiter = &text[..slashes + 1];
        let mut run = 0;
        for (offset, byte) in text.bytes().enumerate().skip(slashes + 1) {
            if byte == quote && run % (2 * (slashes + 1)) == slashes {
                return (offset + 1, delimiter);
            }
            run = if byte == b'\\' { run + 1 } else { 0 };
        }
        return (text.len(), delimiter);
    }
    (unquoted_value_end(text), "")
}

fn unquoted_value_end(text: &str) -> usize {
    text.find(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>' | '}' | '{' | '(' | ')' | ',' | ';' | '\u{e000}' | '\u{e001}'
            )
    })
    .unwrap_or(text.len())
}

fn credential_value(value: &str) -> String {
    let mut value = value.to_owned();
    // Unwrap nested JSON quoting only for shape evidence. Provenance remains
    // attached to the complete original value in the canonical scanner.
    for _ in 0..8 {
        if value.starts_with('"') {
            if let Ok(decoded) = serde_json::from_str::<String>(&value) {
                return decoded;
            }
            return value
                .trim_matches('"')
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
        }
        if value.starts_with('\\') {
            let wrapped = format!("\"{value}\"");
            if let Ok(decoded) = serde_json::from_str::<String>(&wrapped)
                && decoded != value
            {
                value = decoded;
                continue;
            }
        }
        return value
            .trim_matches('\'')
            .replace("\\'", "'")
            .replace("\\\\", "\\");
    }
    value
}

#[allow(clippy::expect_used)]
static BENIGN_STACK_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"node:internal/[A-Za-z0-9._/-]+(?::[0-9]+){0,2}")
        .expect("static Node internal stack path")
});

#[allow(clippy::expect_used)]
static PUBLIC_MODEL_ATOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9][A-Za-z0-9_.-]*").expect("public model atom"));

#[allow(clippy::expect_used)]
static SCANNER_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    // req_ is a public troubleshooting ID documented by Anthropic's Errors
    // reference:
    // https://platform.claude.com/docs/en/api/errors
    // No sess_ or msg_ exemption: neither is a public request/trace ID there.
    Regex::new(&format!(
        r"\breq_[A-Za-z0-9_-]+|(?i:\b(?:{CREDENTIAL_FIELD}|basic)\b)"
    ))
    .expect("public request IDs and credential labels")
});

#[allow(clippy::expect_used)]
static SCANNER_FIELD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\A(?:{})", LABELED_TOKEN.as_str()))
        .expect("declared credential-field prefix")
});

/// The local assignment policy above owns label evidence. Shield label words
/// from the shared scanner's stricter process-output assignment policy, while
/// continuing to scan every value for known credentials and entropy.
pub(crate) fn shield_scanner_context(text: &str) -> (String, Vec<String>) {
    let clean = text.replace(['\u{e002}', '\u{e003}'], MASKED_URL_ATOM);
    let mut values = Vec::new();
    let clean = PUBLIC_MODEL_ATOM
        .replace_all(&clean, |caps: &regex::Captures<'_>| {
            let found = &caps[0];
            let start = caps.get(0).map_or(0, |found| found.start());
            let end = caps.get(0).map_or(0, |found| found.end());
            if !context_atom_starts(&clean[..start])
                || !crate::local_diagnostics::public_model(found)
                || context_atom_continues(&clean[end..])
            {
                return found.to_owned();
            }
            let marker = format!("\u{e002}{}\u{e003}", values.len());
            values.push(found.to_owned());
            marker
        })
        .into_owned();
    let shielded = SCANNER_CONTEXT
        .replace_all(&clean, |caps: &regex::Captures<'_>| {
            let found = caps.get(0).map_or("", |found| found.as_str());
            let start = caps.get(0).map_or(0, |found| found.start());
            let end = caps.get(0).map_or(0, |found| found.end());
            let request_id =
                found.starts_with("req_") && !SCANNER_FIELD_PREFIX.is_match(&clean[start..]);
            let continues = if request_id {
                request_id_continues(&clean[end..])
            } else {
                !SCANNER_FIELD_PREFIX.is_match(&clean[start..])
                    && context_atom_continues(&clean[end..])
            };
            if continues {
                return found.to_owned();
            }
            if request_id
                && (!context_atom_starts(&clean[..start])
                    || crate::error_detail::safe_request_id(found).is_none())
            {
                return found.to_owned();
            }
            if crate::error_detail::contains_credential_format(found) {
                return "[REDACTED]".to_owned();
            }
            if !request_id {
                // A namespace is arbitrary input. Preserving a declared field
                // must not exempt its contents from the ordinary prose rules.
                let atoms = redact_diagnostic_atoms(found);
                let redacted = haider_tools::redact_output_text(&atoms);
                let redacted = redact_prose_digits(&redacted);
                if redacted != found {
                    return redacted;
                }
            }
            let marker = format!("\u{e002}{}\u{e003}", values.len());
            values.push(found.to_owned());
            marker
        })
        .into_owned();
    (shielded, values)
}

// A request-ID exemption owns a complete atom, including at the length bound.
// A dotted credential or another opaque continuation must remain visible to
// the normal whole-word credential consumer. Sentence punctuation still ends
// the public ID.
fn request_id_continues(suffix: &str) -> bool {
    context_atom_continues(suffix)
        || suffix.starts_with('=')
        || suffix
            .strip_prefix(':')
            .is_some_and(|tail| tail.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_'))
}

fn context_atom_starts(before: &str) -> bool {
    // Assignment punctuation starts a value; an opaque suffix still has to
    // satisfy the complete-atom continuation check below.
    before
        .chars()
        .next_back()
        .is_none_or(|ch| atom_separator(ch) || matches!(ch, ':' | '='))
}

fn context_atom_continues(suffix: &str) -> bool {
    // Sentence punctuation ends an ID only when it ends the entire atom.
    // A protected URI is still a continuation, even while represented by an
    // internal marker; replacing it must not create a new public-ID boundary.
    suffix
        .split(atom_separator)
        .next()
        .is_some_and(|atom| !atom.trim_end_matches(['.', ':']).is_empty())
}

fn atom_separator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '\'' | '"' | '`'
        )
}

pub(crate) fn restore_scanner_context(mut text: String, values: &[String]) -> String {
    for (index, value) in values.iter().enumerate() {
        text = text.replace(&format!("\u{e002}{index}\u{e003}"), value);
    }
    text
}

/// Scan opaque identifier components before a composite source path can
/// receive the shared scanner's filename exemption. The shared classifier
/// still owns entropy and conventional identifier recognition.
pub(crate) fn redact_diagnostic_atoms(text: &str) -> String {
    #[allow(clippy::expect_used)]
    static ATOMS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[A-Za-z0-9]{16,}={0,2}").expect("diagnostic identifier atoms")
    });
    let frames: Vec<_> = source_frames(text).collect();
    ATOMS
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let atom = &caps[0];
            let start = caps.get(0).map_or(0, |found| found.start());
            let end = start + atom.len();
            // A standalone scan has lost the context of a verified class.
            // Only keep the exact dictionary component in a complete frame.
            if frames
                .iter()
                .any(|frame| frame.dictionary_component(text, start..end))
            {
                return atom.to_owned();
            }
            // Short lowercase prose retains the existing scheme/value rule.
            // A joined source segment must also pass the standalone scanner.
            if secret_shaped(atom)
                || atom.len() >= 26
                || joined_source_segment(&text[..start], &text[end..])
            {
                haider_tools::redact_output_text(atom)
            } else {
                atom.to_owned()
            }
        })
        .into_owned()
}

fn source_word_joiner(ch: char) -> bool {
    if ch.is_ascii() {
        return matches!(
            ch,
            '.' | '_' | '$' | '#' | '/' | '+' | '-' | '@' | '~' | '\\'
        );
    }
    #[allow(clippy::expect_used)]
    static MARK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A\p{M}\z").expect("Unicode mark"));
    unicode_ident::is_xid_continue(ch)
        && !unicode_ident::is_xid_start(ch)
        && decimal_digit(ch).is_none()
        && !MARK.is_match(ch.encode_utf8(&mut [0; 4]))
}

fn joined_source_segment(before: &str, after: &str) -> bool {
    let head = before.trim_end_matches(source_word_joiner);
    let tail = after.trim_start_matches(source_word_joiner);
    (head.len() < before.len() && head.ends_with(unicode_ident::is_xid_continue))
        || (tail.len() < after.len() && tail.starts_with(unicode_ident::is_xid_continue))
        || before.ends_with("::")
        || after.starts_with("::")
}

#[allow(clippy::expect_used)]
static PROSE_DIGITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\p{Nd}+(?:[\s.,:/_+~\p{Pd}]+\p{Nd}+)*").expect("prose numeric run")
});

#[allow(clippy::expect_used)]
static FORMATTED_PHONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<prefix>\+\s*)(?P<number>\p{Nd}[\p{Nd}\s.()/:~\p{Pd}]*\p{Nd})|(?P<parenthesized>\(\s*\p{Nd}[\p{Nd}\s.\p{Pd}]*\)[\s.\p{Pd}]*\p{Nd}[\p{Nd}\s.\p{Pd}]*\p{Nd})")
        .expect("explicitly formatted phone number")
});

/// URL hosts/ports have already been shielded. Long digit atoms in prose
/// are masked values; validated dates/times retain their diagnostics.
pub(crate) fn redact_prose_digits(text: &str) -> String {
    let phone = FORMATTED_PHONE.replace_all(text, |caps: &regex::Captures<'_>| {
        let start = caps.get(0).map_or(0, |found| found.start());
        if !numeric_boundary(text[..start].chars().next_back()) {
            return caps[0].to_owned();
        }
        let Some(number) = caps.name("number").or_else(|| caps.name("parenthesized")) else {
            return caps[0].to_owned();
        };
        let long_phone = number.as_str().chars().filter(|ch| ch.is_numeric()).count() >= 9;
        if long_phone && !prose_numeric_metadata(text, number.start(), number.end()) {
            format!(
                "{}{MASKED_URL_ATOM}",
                caps.name("prefix").map_or("", |prefix| prefix.as_str())
            )
        } else {
            caps[0].to_owned()
        }
    });
    let text = phone.as_ref();
    PROSE_DIGITS
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let value = &caps[0];
            let start = caps.get(0).map_or(0, |found| found.start());
            let end = start + value.len();
            if value.chars().filter(|ch| ch.is_numeric()).count() >= 7
                && !prose_numeric_metadata(text, start, end)
            {
                mask_numeric_atoms(text, start, end, number_context(&text[..start]))
            } else {
                value.to_owned()
            }
        })
        .into_owned()
}

/// Size/count diagnostics carry typed integers, rather than personal numbers.
/// Keep the inherited handling of short counts when applying the new atom limit.
fn short_count_metadata(before: &str, after: &str) -> bool {
    let context = number_context(before);
    if context.phone || context.personal_id {
        return false;
    }
    let before = before.trim_end_matches(|ch: char| !ch.is_alphabetic());
    let field = before
        .rsplit(|ch: char| !ch.is_alphabetic())
        .next()
        .unwrap_or_default();
    let after = after.trim_start_matches(|ch: char| !ch.is_alphabetic());
    let unit = after
        .split(|ch: char| !ch.is_alphabetic())
        .next()
        .unwrap_or_default();
    field.eq_ignore_ascii_case("length")
        || [
            "byte",
            "bytes",
            "token",
            "tokens",
            "character",
            "characters",
            "char",
            "chars",
        ]
        .iter()
        .any(|known| unit.eq_ignore_ascii_case(known))
}

fn prose_numeric_metadata(text: &str, start: usize, end: usize) -> bool {
    let value = &text[start..end];
    let before = &text[..start];
    let after = &text[end..];
    let duration = prose_duration(value)
        && numeric_boundary(before.chars().next_back())
        && after
            .strip_prefix('s')
            .is_some_and(|tail| numeric_boundary(tail.chars().next()));
    let timestamp = prose_timestamp(value)
        && timestamp_start(before)
        && timestamp_terminator(after.strip_prefix(['Z', 'z']).unwrap_or(after));
    duration || timestamp
}

/// Field names identify explicit phone/ID context. All other labels ending
/// in `:` or `=` introduce a number list, regardless of singular/plural form.
struct NumberContext {
    list: bool,
    phone: bool,
    personal_id: bool,
}

const PHONE_FIELDS: &[&str] = &[
    "phone",
    "phones",
    "telephone",
    "telephones",
    "mobile",
    "mobiles",
    "contact",
    "contacts",
    "sms",
    "msisdn",
    "msisdns",
];
const ID_FIELDS: &[&str] = &[
    "id",
    "ids",
    "identifier",
    "identifiers",
    "ssn",
    "ssns",
    "personalid",
    "personalids",
    "social_security",
    "socialsecurity",
    "social_security_number",
    "social_security_numbers",
    "socialsecuritynumber",
    "socialsecuritynumbers",
];

/// Field names require whole words or an explicit namespace boundary.
/// An ordinary word ending in a field name is still a list label.
fn numbered_field(label: &str, fields: &[&str]) -> bool {
    let matches = |stem: &str| {
        let lower = stem.to_ascii_lowercase();
        fields.iter().any(|field| {
            let Some(prefix) = lower.strip_suffix(*field) else {
                return false;
            };
            let start = prefix.len();
            if prefix.is_empty() {
                return true;
            }
            #[allow(clippy::expect_used)]
            static WORD_BOUNDARY: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"\b").expect("Unicode field word boundary"));
            // Namespace separators were canonicalized to underscores above.
            // Use spaces in this word view without changing byte offsets.
            let words = stem.replace('_', " ");
            WORD_BOUNDARY
                .find_at(&words, start)
                .is_some_and(|boundary| boundary.start() == start)
        })
    };
    if matches(label) {
        return true;
    }
    let lower = label.to_ascii_lowercase();
    for suffix in [
        "numbers", "number", "fields", "field", "values", "value", "columns", "column",
    ] {
        if let Some(prefix) = lower.strip_suffix(suffix) {
            let stem = label[..prefix.len()].trim_end_matches('_');
            return matches(stem);
        }
    }
    false
}

fn number_context(before: &str) -> NumberContext {
    let mut label = before.trim_end_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, ':' | '=' | '(' | '[' | '"' | '\'' | '\\')
    });
    if let Some((head, verb)) = label.rsplit_once(char::is_whitespace)
        && (verb.eq_ignore_ascii_case("is") || verb.eq_ignore_ascii_case("are"))
    {
        label = head.trim_end();
    }
    let label: String = label
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || source_word_joiner(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let label = label.trim_end_matches('_');
    let delimiter = before.trim_end_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '(' | '[' | '"' | '\'' | '\\')
    });
    NumberContext {
        list: delimiter.ends_with([':', '=']),
        phone: numbered_field(label, PHONE_FIELDS),
        personal_id: numbered_field(label, ID_FIELDS),
    }
}

fn mask_numeric_atoms(text: &str, start: usize, end: usize, context: NumberContext) -> String {
    let value = &text[start..end];
    if (context.phone || context.personal_id)
        && value.chars().filter(|ch| ch.is_numeric()).count() >= 9
    {
        return MASKED_URL_ATOM.to_owned();
    }
    let mut output = String::with_capacity(value.len());
    let mut offset = start;
    for part in value.split_inclusive([',', ';']) {
        let group = part.strip_suffix([',', ';']).unwrap_or(part);
        let number = group.trim();
        let start = group.len() - group.trim_start().len();
        let end = start + number.len();
        output.push_str(&group[..start]);
        let digit_count = number.chars().count();
        if (7..9).contains(&digit_count) && number.chars().all(char::is_numeric) {
            let before = &text[..offset + start];
            let after = &text[offset + end..];
            if context_atom_starts(before.strip_suffix(['+', '-']).unwrap_or(before))
                && !context_atom_continues(after)
                && !short_count_metadata(before, after)
            {
                output.push_str(MASKED_URL_ATOM);
            } else {
                output.push_str(number);
            }
        } else {
            let timestamp_context =
                text[..offset + start].ends_with(['T', 't']) && number.contains(':');
            output.push_str(&mask_numeric_group(number, context.list, timestamp_context));
        }
        output.push_str(&group[end..]);
        output.push_str(&part[group.len()..]);
        offset += part.len();
    }
    output
}

/// Nd alphabets are ordered decimal sets. A merged Unicode range can contain
/// adjacent alphabets, so its offset modulo ten is the digit's value.
fn decimal_digit(ch: char) -> Option<u32> {
    if ch.is_ascii() {
        return ch.to_digit(10);
    }
    #[allow(clippy::expect_used)]
    static DIGITS: LazyLock<Vec<(u32, u32)>> = LazyLock::new(|| {
        let hir = regex_syntax::Parser::new()
            .parse(r"\p{Nd}")
            .expect("Unicode decimal digits");
        let regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(class)) =
            hir.kind()
        else {
            return Vec::new();
        };
        class
            .ranges()
            .iter()
            .map(|range| (u32::from(range.start()), u32::from(range.end())))
            .collect()
    });
    let scalar = u32::from(ch);
    DIGITS
        .iter()
        .find(|&&(start, end)| (start..=end).contains(&scalar))
        .map(|&(start, _)| (scalar - start) % 10)
}

fn luhn_valid(number: &str) -> bool {
    let digits: Vec<_> = number.chars().filter_map(decimal_digit).collect();
    (13..=19).contains(&digits.len())
        && digits
            .iter()
            .rev()
            .enumerate()
            .map(|(index, digit)| {
                let digit = *digit;
                if index % 2 == 1 {
                    let doubled = digit * 2;
                    doubled - if doubled > 9 { 9 } else { 0 }
                } else {
                    digit
                }
            })
            .sum::<u32>()
            .is_multiple_of(10)
}

fn mask_numeric_group(value: &str, list_context: bool, timestamp_context: bool) -> String {
    #[allow(clippy::expect_used)]
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\p{Nd}+(?:\s*[.:_+~\p{Pd}]+\s*\p{Nd}+)*").expect("numeric atom")
    });
    let number = value.trim_start_matches(['+', '-']);
    let sign = &value[..value.len() - number.len()];
    let groups: Vec<_> = number
        .split(|ch: char| !ch.is_numeric())
        .filter(|part| !part.is_empty())
        .map(|part| part.chars().count())
        .collect();
    let digits = groups.iter().sum::<usize>();
    let all_short = groups.iter().all(|width| *width <= 6);
    let normalized = DASH_PUNCTUATION.replace_all(number, "-");
    let timestamp_context = timestamp_context
        || TIMESTAMP_METADATA.is_match(&normalized)
        || CLOCK_METADATA.is_match(&normalized);
    let personal_id = normalized
        .split('-')
        .map(|part| {
            let part = part.trim();
            part.chars()
                .all(|ch| decimal_digit(ch).is_some())
                .then_some(part.chars().count())
        })
        .eq([Some(3), Some(2), Some(4)]);
    let card = luhn_valid(number);
    if personal_id || card {
        return format!("{sign}{MASKED_URL_ATOM}");
    }
    // Parsed timestamps were already preserved. Invalid timestamps cannot
    // borrow the checksum-invalid card exception merely through their length.
    if all_short && (list_context || !timestamp_context && (13..=19).contains(&digits)) {
        return value.to_owned();
    }
    // Apply the bound to each number, preserving intervening list separators.
    // The inherited nine-digit rule covers unlabelled, punctuated groups.
    let limit = if all_short { 9 } else { 7 };
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    for atom in NUMBER.find_iter(value) {
        if atom.as_str().chars().filter(|ch| ch.is_numeric()).count() >= limit {
            push_short_numbers(&mut output, &value[cursor..atom.start()]);
            output.push_str(MASKED_URL_ATOM);
            cursor = atom.end();
        }
    }
    push_short_numbers(&mut output, &value[cursor..]);
    output
}

/// A sequence of short groups beside a long value may itself be a card.
/// Leave the list separators outside the mask.
fn push_short_numbers(output: &mut String, group: &str) {
    if luhn_valid(group) {
        let digits = group.trim_matches(|ch: char| !ch.is_numeric());
        let start = group.len() - group.trim_start_matches(|ch: char| !ch.is_numeric()).len();
        output.push_str(&group[..start]);
        output.push_str(MASKED_URL_ATOM);
        output.push_str(&group[start + digits.len()..]);
    } else {
        output.push_str(group);
    }
}

fn timestamp_terminator(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some('.' | ':') => chars
            .next()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, ')' | ']' | '}' | '"' | '\'')),
        Some(ch) => {
            ch.is_whitespace() || matches!(ch, ')' | ']' | '}' | '"' | '\'' | ',' | ';' | '<' | '>')
        }
    }
}

fn timestamp_metadata_context(before: &str) -> bool {
    if assignment_field(before).is_some_and(|field| {
        matches!(
            normalized_field_name(field).as_str(),
            "timestamp"
                | "time"
                | "datetime"
                | "date"
                | "retryat"
                | "retryafter"
                | "resetat"
                | "expiresat"
        )
    }) {
        return true;
    }
    let mut words = before.split_whitespace().rev();
    words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("at") || word.eq_ignore_ascii_case("after"))
        && words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("retry"))
}

fn numeric_boundary(next: Option<char>) -> bool {
    next.is_none_or(|ch| {
        !ch.is_alphanumeric() && ch != '_' && !unicode_normalization::char::is_combining_mark(ch)
    })
}

fn prose_duration(value: &str) -> bool {
    value.split_once('.').is_some_and(|(whole, fraction)| {
        !whole.is_empty()
            && !fraction.is_empty()
            && whole.chars().all(char::is_numeric)
            && fraction.chars().all(char::is_numeric)
    })
}

fn timestamp_start(before: &str) -> bool {
    if let Some(prefix) = before.strip_suffix(['T', 't']) {
        let date_start = prefix.len().saturating_sub(10);
        numeric_boundary(prefix.chars().next_back())
            || prefix.get(date_start..).is_some_and(|date| {
                url_date(date) && numeric_boundary(prefix[..date_start].chars().next_back())
            })
    } else {
        numeric_boundary(before.chars().next_back())
    }
}

fn clock_component(value: &str, limit: u8) -> bool {
    value.len() == 2
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u8>().is_ok_and(|number| number < limit)
}

fn prose_clock(value: &str) -> bool {
    let clock = if let Some((clock, offset)) = value.rsplit_once(['+', '-']) {
        let Some((hour, minute)) = offset.split_once(':') else {
            return false;
        };
        if !clock_component(hour, 24) || !clock_component(minute, 60) {
            return false;
        }
        clock
    } else {
        value
    };
    let mut components = clock.split(':');
    let (Some(hour), Some(minute), Some(second)) =
        (components.next(), components.next(), components.next())
    else {
        return false;
    };
    let second = if let Some((second, fraction)) = second.split_once('.') {
        if fraction.is_empty()
            || fraction.len() > 9
            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return false;
        }
        second
    } else {
        second
    };
    components.next().is_none()
        && clock_component(hour, 24)
        && clock_component(minute, 60)
        && clock_component(second, 60)
}

// Calendar and clock candidates share syntax; the existing parsers validate
// their numeric ranges before they can be retained as public metadata.
const CLOCK_PATTERN: &str =
    r"[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,9})?(?:[Zz]|[+-][0-9]{2}:[0-9]{2})?";

#[allow(clippy::expect_used)]
static CLOCK_METADATA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\A{CLOCK_PATTERN}\z")).expect("clock metadata"));

#[allow(clippy::expect_used)]
static TIMESTAMP_METADATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}(?:[Tt]|\s+){CLOCK_PATTERN}"
    ))
    .expect("calendar timestamp metadata")
});

/// Recognized retry/time fields carry parsed numeric metadata. Credential
/// checks precede shielding; restored values still undergo content checks.
pub(crate) fn shield_timestamp_metadata(text: &str, values: &mut Vec<String>) -> String {
    TIMESTAMP_METADATA
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let Some(found) = caps.get(0) else {
                return caps[0].to_owned();
            };
            let value = found.as_str().trim_end_matches(['Z', 'z']);
            let valid = if let Some((date, time)) = value.split_once(['T', 't']) {
                url_date(date) && prose_clock(time)
            } else {
                prose_timestamp(value)
            };
            if !valid
                || !timestamp_metadata_context(&text[..found.start()])
                || !numeric_boundary(text[..found.start()].chars().next_back())
                || !timestamp_terminator(&text[found.end()..])
            {
                return found.as_str().to_owned();
            }
            let marker = format!("\u{e002}{}\u{e003}", values.len());
            values.push(found.as_str().to_owned());
            marker
        })
        .into_owned()
}

fn prose_timestamp(value: &str) -> bool {
    let mut fields = value.split_whitespace();
    let Some(first) = fields.next() else {
        return false;
    };
    if let Some(time) = fields.next() {
        url_date(first) && prose_clock(time) && fields.next().is_none()
    } else {
        prose_clock(first)
    }
}

/// Only dictionary words and narrowly specified public identifiers can be
/// restored after the generic scanner. Unknown URL atoms are masked even when
/// their letter frequency resembles English.
fn url_atom(value: &str, public: bool, host: &str) -> bool {
    if value.is_empty() || value.len() > 80 || !value.is_ascii() {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if URL_WORDS.contains(lower.as_str()) {
        return true;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.len() <= 3;
    }
    if let Some(rest) = lower.strip_prefix('v')
        && url_version(rest)
    {
        return true;
    }
    if url_version(value) {
        return true;
    }
    // Model sizes and model-family release suffixes are only public metadata
    // on documented model registries, never on arbitrary provider URLs.
    if public && host == "huggingface.co" {
        if lower.len() <= 4
            && lower.ends_with('b')
            && lower[..lower.len() - 1].bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        if let Some(rest) = lower.strip_prefix("qwen") {
            return url_version(rest);
        }
    }
    if public
        && (host == "platform.openai.com" || host.ends_with(".openai.azure.com"))
        && lower == "4o"
    {
        return true;
    }
    if public && host.ends_with(".googleapis.com") && matches!(lower.as_str(), "1beta" | "v1beta") {
        return true;
    }
    if public && host == "files.pythonhosted.org" && lower == "py3" {
        return true;
    }
    false
}

fn version_atom(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 24
        && value.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 10
                && part.bytes().all(|b| b.is_ascii_alphanumeric())
                && part.bytes().filter(|b| b.is_ascii_alphabetic()).count() <= 1
        })
}

/// URL version exceptions must not turn long numeric capability atoms into
/// versions merely because a provider inserted dots between their chunks.
fn url_version(value: &str) -> bool {
    let parts: Vec<_> = value.split('.').collect();
    (1..=3).contains(&parts.len())
        && parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

fn public_host(host: &str) -> bool {
    matches!(
        host,
        "github.com"
            | "gitlab.com"
            | "pypi.org"
            | "files.pythonhosted.org"
            | "npmjs.com"
            | "www.npmjs.com"
            | "registry.npmjs.org"
            | "crates.io"
            | "docs.rs"
            | "huggingface.co"
            | "platform.openai.com"
            | "docs.anthropic.com"
    ) || host.starts_with("status.")
        || host.starts_with("docs.")
        || host.ends_with(".googleapis.com")
}

fn url_segment(segment: &str, public: bool, host: &str) -> bool {
    if segment.is_empty() {
        return true;
    }
    if host == "files.pythonhosted.org"
        && segment.len() == 1
        && segment.bytes().all(|b| b.is_ascii_lowercase())
    {
        return true;
    }
    if url_date(segment) {
        return true;
    }
    if public && host.ends_with(".googleapis.com") && public_region(segment) {
        return true;
    }
    if segment
        .bytes()
        .all(|b| b.is_ascii_digit() || b"-_".contains(&b))
        && segment.bytes().filter(u8::is_ascii_digit).count() > 3
    {
        return false;
    }
    // Preserve only the ordinary separators used by public package, model,
    // documentation and version paths. A revision after .git@ is checked too.
    let segment = segment.strip_prefix('@').unwrap_or(segment);
    if segment.is_empty()
        || segment
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && !b"-_.:@".contains(&b))
    {
        return false;
    }
    segment.split(['-', '_', ':', '@']).all(|part| {
        if part.is_empty() {
            return public && segment == "-";
        }
        if url_atom(part, public, host) {
            return true;
        }
        // A malformed dotted version cannot fall back to independent numeric
        // atoms (including v-prefixed atoms).
        let numeric = part.strip_prefix(['v', 'V']).unwrap_or(part);
        if numeric.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return false;
        }
        // A dotted file or model atom needs positive proof for every part.
        part.split('.').all(|atom| url_atom(atom, public, host))
    })
}

fn public_region(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some((continent, location)) = lower.split_once('-') else {
        return false;
    };
    let direction = location.trim_end_matches(|c: char| c.is_ascii_digit());
    matches!(
        continent,
        "us" | "europe" | "asia" | "australia" | "africa" | "me" | "southamerica" | "northamerica"
    ) && matches!(
        direction,
        "central"
            | "east"
            | "west"
            | "north"
            | "south"
            | "northeast"
            | "northwest"
            | "southeast"
            | "southwest"
    ) && (1..=2).contains(&(location.len() - direction.len()))
}

/// A calendar date is a single keep atom, never a partial YYYY-MM chain.
fn url_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    let year = value[..4].parse::<u16>().unwrap_or(0);
    let month = value[5..7].parse::<u8>().unwrap_or(0);
    let day = value[8..].parse::<u8>().unwrap_or(0);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    year != 0 && day != 0 && day <= days
}

/// Count digits before splitting: separators, words and version prefixes must
/// never reset the capability budget. A lone real date gets its eight digits;
/// versions, dates in chains, query keys/values and fragments share the budget.
fn url_digit_budget_exceeded(suffix: &str) -> bool {
    let digits = suffix.bytes().filter(u8::is_ascii_digit).count();
    if digits <= 6 {
        return false;
    }
    let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
    let lone_date = digits == 8 && suffix[..path_end].split('/').any(url_date);
    !lone_date
}

/// Number of complete fixed path segments, including an optional API root.
/// Keep counting the version digits in the budget for variable suffixes.
fn api_route_segments(path: &str) -> usize {
    let lower = path.to_ascii_lowercase();
    let (route, root) = lower
        .strip_prefix("/api")
        .map_or((lower.as_str(), 0), |route| (route, 1));
    [
        "/v1/responses",
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/messages",
        "/v1/models",
        "/v1/embeddings",
        "/v1/audio/transcriptions",
        "/v1/audio/translations",
        "/v1/audio/speech",
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/images/variations",
        "/v1/moderations",
        "/v2/rerank",
        "/v1beta/models",
        "/v1/projects",
    ]
    .into_iter()
    .find(|&prefix| {
        route
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
    .map_or(0, |prefix| root + prefix.matches('/').count())
}

/// DNS labels may contain a conventional credential, while a JWT spans labels.
/// A parsed JWT header distinguishes that form from ordinary dotted hosts.
fn credential_hostname(host: &str) -> bool {
    if host.split('.').any(|label| {
        crate::error_detail::contains_credential_format(label)
            || haider_tools::redact_known_credentials(label) != label
    }) {
        return true;
    }
    crate::error_detail::contains_jwt_credential(host)
}

fn sanitize_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return sanitize_url(&format!("https://{url}"))
            .trim_start_matches("https://")
            .to_owned();
    };
    let boundary = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..boundary];
    let suffix = &rest[boundary..];
    let (userinfo, host) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(user, host)| (Some(user), host));
    let (name, port) = if host.starts_with('[') {
        host.split_once(']')
            .map_or((host, None), |(address, rest)| {
                (&host[..address.len() + 1], rest.strip_prefix(':'))
            })
    } else {
        host.split_once(':')
            .map_or((host, None), |(name, port)| (name, Some(port)))
    };
    let host_lower = name.to_ascii_lowercase();
    // Encoded whitespace/quotes can belong to the original URI token. Keep a
    // fixed public endpoint even in that case, while masking its owned tail.
    // Otherwise an unknown continuation makes every public path part fail
    // the complete-route check. Reuse the ordinary head sanitizer so userinfo,
    // ports, query values and fragments retain their existing policy.
    if let Some(end) =
        suffix.find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\''))
        && fixed_endpoint_route(
            &host_lower,
            suffix[..end].split(['?', '#']).next().unwrap_or_default(),
        )
    {
        let head_end = url.len() - suffix.len() + end;
        return format!("{}{MASKED_URL_ATOM}", sanitize_url(&url[..head_end]));
    }
    let public = (public_host(&host_lower)
        || host_lower.ends_with(".openai.azure.com") && suffix.starts_with("/openai/deployments/"))
        && (host_lower != "platform.openai.com"
            || suffix
                .strip_prefix("/docs")
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#'])));
    let mut result = format!("{scheme}://");
    if userinfo.is_some() {
        result.push_str(MASKED_URL_ATOM);
        result.push('@');
    }
    // Preserve routing information only after checking its complete labels.
    result.push_str(if credential_hostname(name) {
        MASKED_URL_ATOM
    } else {
        name
    });
    if let Some(port) = port {
        result.push(':');
        result.push_str(
            if port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()) {
                port
            } else {
                MASKED_URL_ATOM
            },
        );
    }
    let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
    let path = &suffix[..path_end];
    // Only actual query pairs can receive the public metadata exemption.
    let (before_fragment, fragment) = suffix.split_at(suffix.find('#').unwrap_or(suffix.len()));
    let mut budget_suffix =
        before_fragment
            .split_once('?')
            .map_or(before_fragment.to_owned(), |(path, query)| {
                let query = query
                    .split('&')
                    .filter(|pair| {
                        !pair.split_once('=').is_some_and(|(key, value)| {
                            public_query_value(&host_lower, path, key, value)
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                format!("{path}?{query}")
            });
    budget_suffix.push_str(fragment);
    let budget = format!("{}{budget_suffix}", port.unwrap_or_default());
    let excessive_digits = url_digit_budget_exceeded(&budget);
    let fixed_segments = api_route_segments(path);
    for (index, segment) in path.split('/').enumerate() {
        if index > 0 {
            result.push('/');
        }
        if index <= fixed_segments
            || public_diagnostic_route(&host_lower, path)
            || host_lower == "golang.org" && index == 1 && segment == "x"
            || !(excessive_digits && segment.bytes().any(|b| b.is_ascii_digit()))
                && url_segment(segment, public, &host_lower)
        {
            result.push_str(segment);
        } else {
            result.push_str(MASKED_URL_ATOM);
        }
    }
    let tail = &suffix[path_end..];
    if let Some(query) = tail.strip_prefix('?') {
        let end = query.find('#').unwrap_or(query.len());
        result.push('?');
        for (index, pair) in query[..end].split('&').enumerate() {
            if index > 0 {
                result.push('&');
            }
            let Some((key, value)) = pair.split_once('=') else {
                result.push_str(MASKED_URL_ATOM);
                continue;
            };
            if public_query_value(&host_lower, path, key, value) {
                result.push_str(pair);
                continue;
            }
            if !(excessive_digits && key.bytes().any(|b| b.is_ascii_digit()))
                && url_segment(key, public, &host_lower)
            {
                result.push_str(key);
            } else {
                result.push_str(MASKED_URL_ATOM);
            }
            result.push('=');
            result.push_str(MASKED_URL_ATOM);
        }
        if end < query.len() {
            result.push('#');
            result.push_str(MASKED_URL_ATOM);
        }
    } else if tail.starts_with('#') {
        result.push('#');
        result.push_str(MASKED_URL_ATOM);
    }
    result
}

const FIXED_PUBLIC_ENDPOINTS: &[&str] = &[
    crate::usage::OPENAI_OAUTH_USAGE_URL,
    crate::usage::OPENAI_OAUTH_RESET_CREDITS_URL,
    crate::usage::OPENAI_OAUTH_RESET_CONSUME_URL,
    crate::usage::ANTHROPIC_OAUTH_USAGE_URL,
    crate::usage::KIMI_OAUTH_USAGE_URL,
    crate::usage::GROK_OAUTH_USAGE_URL,
    crate::oauth_identity::ANTHROPIC_OAUTH_PROFILE_URL,
];

fn fixed_endpoint_route(host: &str, path: &str) -> bool {
    FIXED_PUBLIC_ENDPOINTS.iter().any(|url| {
        url.strip_prefix("https://")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(authority, suffix)| {
                authority == host && format!("/{suffix}").split('?').next() == Some(path)
            })
    })
}

fn fixed_endpoint_query(host: &str, path: &str, key: &str, value: &str) -> bool {
    FIXED_PUBLIC_ENDPOINTS.iter().any(|url| {
        let Some((route, query)) = url.split_once('?') else {
            return false;
        };
        route == format!("https://{host}{path}")
            && query
                .split('&')
                .any(|pair| pair.split_once('=') == Some((key, value)))
    })
}

/// Exact public diagnostic routes contain no caller-selected capability.
/// Keep the complete route, without granting any variable path extension.
fn public_diagnostic_route(host: &str, path: &str) -> bool {
    [
        ("www.anthropic.com", "/contact-sales"),
        (
            "developers.google.com",
            "/identity/sign-in/web/devconsole-project",
        ),
        ("developers.google.com", "/identity/protocols/oauth2"),
        ("ai.google.dev", "/gemini-api/docs/rate-limits"),
        ("openrouter.ai", "/docs/provider-routing"),
        ("platform.openai.com", "/account/api-keys"),
        ("platform.openai.com", "/account/rate-limits"),
        ("console.groq.com", "/settings/billing"),
    ]
    .contains(&(host, path))
        || crate::local_diagnostics::public_route(host, path)
        || fixed_endpoint_route(host, path)
}

/// Only documented protocol/UI metadata is public; every other query value
/// still receives a mask. Fixed metadata contributes no capability digits.
fn public_query_value(host: &str, path: &str, key: &str, value: &str) -> bool {
    fixed_endpoint_query(host, path, key, value)
        || host == "ai.dev" && path == "/usage" && key == "tab" && value == "rate-limit"
        || host.ends_with(".googleapis.com")
            && path.starts_with("/v1beta/models/")
            && key == "alt"
            && value == "sse"
        || host.ends_with(".openai.azure.com")
            && path.starts_with("/openai/deployments/")
            && key == "api-version"
            && url_date(value)
}

fn benign_stack_path(text: &str, start: usize, end: usize) -> Option<usize> {
    if text[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '?' | '#' | ':' | '@' | '%'))
    {
        return None;
    }
    let mut path = text[start..end].strip_prefix("node:")?;
    for _ in 0..2 {
        let Some((rest, number)) = path.rsplit_once(':') else {
            break;
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        path = rest;
    }
    let known = crate::local_diagnostics::node_internal(path);
    // The module constant is public. Line/column numbers still pass through
    // the prose digit rule, so a numeric suffix cannot acquire this exemption.
    known.then_some(start + "node:".len() + path.len())
}

/// Peeling only matched prose delimiters leaves punctuation in the original
/// text. An attached continuation still belongs to the URL and must be scanned.
fn unquote_uri<'a>(mut before: &str, mut uri: &'a str) -> &'a str {
    while let Some(open) = before.chars().next_back() {
        let close = match open {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            '<' => '>',
            '“' => '”',
            '‘' => '’',
            '«' => '»',
            '`' | '\'' | '"' => open,
            _ => break,
        };
        let Some(inner) = uri.strip_suffix(close) else {
            break;
        };
        before = &before[..before.len() - open.len_utf8()];
        uri = inner;
    }
    uri
}

/// Sanitize each network URL before the generic scanner sees it. The sentinel
/// protects only the sanitized rendering; input copies of either sentinel
/// are removed before placeholders are generated.
pub(crate) fn shield_benign_uris(
    text: &str,
    canonical: Option<&crate::local_canonical::CanonicalText<'_>>,
) -> (String, Vec<String>) {
    const OPEN: char = '\u{e000}';
    const CLOSE: char = '\u{e001}';
    // Keep input offsets until the spans are collected: canonical provenance
    // refers to this spelling. Remove untrusted sentinel copies only while
    // constructing the output and each sanitized URL value.
    let mut spans = Vec::new();
    // Keep complete mailbox spans visible to the first personal-data pass.
    // Otherwise a protected domain can hide an address from that pass while
    // a credential-shaped local part consumes adjacent diagnostic punctuation.
    let frames: Vec<_> = source_frames(text).collect();
    let mailboxes = mailbox_spans(text);
    let scheme_values: Vec<_> = AUTH_SCHEME
        .find_iter(text)
        .map(|prefix| {
            let (length, _) = labeled_value(&text[prefix.end()..]);
            prefix.end()..prefix.end() + length
        })
        .collect();
    for (found, schemeless) in NETWORK_URL
        .find_iter(text)
        .map(|found| (found, false))
        .chain(ENCODED_CREDENTIAL_URL.find_iter(text).filter_map(|found| {
            let authority = found.as_str().split('/').next()?;
            let host = authority.split(':').next()?;
            // Empty or padded tuple components need not look like DNS labels.
            // Broaden URI matching only when the shared consumer recognizes it.
            crate::error_detail::contains_jwt_credential(host).then_some((found, true))
        }))
        .chain(SCHEMELESS_URL.find_iter(text).map(|found| (found, true)))
    {
        if scheme_values
            .iter()
            .any(|span| span.contains(&found.start()))
        {
            continue;
        }
        if schemeless && mailboxes.iter().any(|span| span.contains(&found.start())) {
            continue;
        }
        let end = canonical.map_or(found.end(), |view| {
            view.original_token_end(found.start(), found.end())
        });
        if schemeless
            && (frames.iter().any(|frame| frame.contains(found.start()))
                || haider_tools::frames::inside_source_path(text, found.start()..end))
        {
            continue;
        }
        let url = &text[found.start()..end];
        let punctuation_start = unquote_uri(
            &text[..found.start()],
            url.trim_end_matches(['.', ',', ';', ':']),
        )
        .trim_end_matches(')')
        .len();
        let trimmed_end = crate::error_detail::trailing_jwt_credential_end(url, punctuation_start)
            .unwrap_or(punctuation_start);
        let trimmed = &url[..trimmed_end];
        let bare_ipv6 = trimmed
            .split_once("://")
            .and_then(|(_, rest)| rest.strip_prefix('[')?.strip_suffix(']'))
            .is_some_and(|address| address.parse::<std::net::Ipv6Addr>().is_ok());
        let trimmed = if bare_ipv6 {
            trimmed
        } else {
            trimmed.trim_end_matches(']')
        };
        if !trimmed.is_empty() {
            spans.push((
                found.start(),
                found.start() + trimmed.len(),
                sanitize_url(&trimmed.replace([OPEN, CLOSE], "[REDACTED]")),
            ));
        }
    }
    for found in BENIGN_STACK_PATH.find_iter(text) {
        if scheme_values
            .iter()
            .any(|span| span.contains(&found.start()))
        {
            continue;
        }
        if let Some(end) = benign_stack_path(text, found.start(), found.end()) {
            spans.push((found.start(), end, text[found.start()..end].to_owned()));
        }
    }
    for found in ROUTING_ADDRESS.find_iter(text) {
        if scheme_values
            .iter()
            .any(|span| span.contains(&found.start()))
        {
            continue;
        }
        let value = found.as_str().trim_end_matches('.');
        if text[found.end()..].starts_with(|ch: char| ch.is_alphanumeric() || ch == ':') {
            continue;
        }
        let host = if value.starts_with('[') {
            value.split_once(']').map_or(value, |(host, _)| &host[1..])
        } else {
            value.rsplit_once(':').map_or(value, |(host, _)| host)
        };
        // A parsed IP is unambiguous routing information. Do not grant a DNS
        // exemption here: file:line syntax could otherwise restore a secret
        // in a filename. DNS authorities are protected by the URL parser.
        if host.parse::<std::net::IpAddr>().is_ok() {
            spans.push((found.start(), found.start() + value.len(), value.to_owned()));
        }
    }
    // Normalization may turn a compatibility character into a capital or a
    // word joiner. That cannot create a readable-source exception. Public
    // routes and other independently validated URI spans retain precedence.
    if let Some(view) = canonical {
        for range in view.unstable_identifier_spans() {
            if spans
                .iter()
                .any(|(start, end, _)| range.start < *end && *start < range.end)
                || mailboxes
                    .iter()
                    .chain(&scheme_values)
                    .any(|span| range.start < span.end && span.start < range.end)
            {
                continue;
            }
            // Keep every independent exception and stronger scanner. Only a
            // value allowed specifically as source text needs this restriction.
            let atom = diagnostic_atom_span(text, range.start, range.end);
            // The field's spelling cannot change the status of the value
            // after '='. That value is considered at its own canonical offset.
            if range.start < diagnostic_value_start(text, &atom) {
                continue;
            }
            let value = &text[atom.clone()];
            let identifier = value.trim_end_matches(['.', ':']);
            let after_identifier = &text[atom.start + identifier.len()..];
            let public_identifier = context_atom_starts(&text[..atom.start])
                && ((crate::error_detail::safe_request_id(identifier).is_some()
                    && !request_id_continues(after_identifier))
                    || (crate::local_diagnostics::public_model(identifier)
                        && !context_atom_continues(after_identifier)));
            if public_identifier
                || crate::error_detail::contains_jwt_credential(value)
                || redact_labeled_tokens(value) != value
                || (!frames.iter().any(|frame| frame.symbol == atom)
                    && haider_tools::redact_output_text(value) != value)
            {
                continue;
            }
            let before = text[..atom.start].trim_end_matches([' ', '\t']);
            let after = text[atom.end..].trim_start_matches([' ', '\t']);
            let standalone = (before.is_empty() || before.ends_with('\n'))
                && (after.is_empty() || after.starts_with('\n'));
            let masked = haider_tools::redact_unstable_identifier(value, standalone);
            if masked != value {
                spans.push((atom.start, atom.end, masked));
            }
        }
    }
    spans.sort_unstable();
    let mut output = String::with_capacity(text.len());
    let mut values = Vec::new();
    let mut cursor = 0;
    for (start, end, sanitized) in spans {
        if start < cursor {
            continue;
        }
        output.push_str(&text[cursor..start].replace([OPEN, CLOSE], "[REDACTED]"));
        output.push(OPEN);
        output.push_str(&values.len().to_string());
        output.push(CLOSE);
        values.push(sanitized);
        cursor = end;
    }
    output.push_str(&text[cursor..].replace([OPEN, CLOSE], "[REDACTED]"));
    (output, values)
}

/// Restore only the identifiers produced by [`shield_benign_uris`], after the
/// shared and provider credential scanners have processed the other text.
pub(crate) fn restore_benign_uris(mut text: String, values: &[String]) -> String {
    for (index, value) in values.iter().enumerate() {
        text = text.replace(&format!("\u{e000}{index}\u{e001}"), value);
    }
    text
}

fn version_or_model_id(found: &str) -> bool {
    let Some((local, domain)) = found.split_once('@') else {
        return false;
    };
    // Semver/prerelease domains start with numeric release components. Model
    // IDs have a version after the family name; provider namespaces such as
    // .openai are not plausible mail domains. A dotted personal local wins.
    if local.contains('.') || local.contains('+') {
        return false;
    }
    let mut labels = domain.split('.');
    let numeric_release = domain.is_ascii()
        && labels
            .next()
            .is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()))
        && labels
            .next()
            .is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()))
        && labels.next().is_some_and(|s| {
            s.split_once('-').is_some_and(|(number, prerelease)| {
                !number.is_empty()
                    && number.chars().all(|c| c.is_ascii_digit())
                    && !prerelease.is_empty()
            })
        })
        && labels.next().is_some();
    let model_version = local
        .split('-')
        .skip(1)
        .any(|s| s.chars().next().is_some_and(|c| c.is_ascii_digit()));
    numeric_release || (model_version && domain.ends_with(".openai"))
}

fn diagnostic_atom_span(text: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    let atom_start = text[..start]
        .char_indices()
        .rev()
        .find(|(_, ch)| atom_separator(*ch) || *ch == '=')
        .map_or(0, |(offset, ch)| offset + ch.len_utf8());
    let atom_end = end + text[end..].find(atom_separator).unwrap_or(text.len() - end);
    atom_start..atom_end
}

fn diagnostic_value_start(text: &str, atom: &std::ops::Range<usize>) -> usize {
    let value = &text[atom.clone()];
    value
        .find('=')
        .filter(|&offset| {
            let field = &value[..offset];
            !field.is_empty()
                && field
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
        })
        .map_or(atom.start, |offset| atom.start + offset + 1)
}

fn versioned_path_target(text: &str, start: usize, end: usize) -> bool {
    let span = diagnostic_atom_span(text, start, end);
    let value_start = diagnostic_value_start(text, &span);
    let atom = &text[value_start..span.end];
    let component = atom.rsplit(['/', '\\']).next().unwrap_or(atom);
    // Field context still identifies a mailbox when its value resembles a
    // package path. A path prefix cannot hide the field from that decision.
    !personal_remote_address(component)
        && !explicit_mailbox_field(&text[..value_start])
        && !atom
            .split_once(':')
            .is_some_and(|(field, _)| mailbox_field(field))
        && haider_tools::is_public_versioned_path(atom)
}

/// Whether a matched token is a version/model identifier or a nonpersonal
/// URL/remote target rather than a mailbox.
fn remote_target(text: &str, start: usize, end: usize) -> bool {
    let before = &text[..start];
    let found = &text[start..end];
    if version_or_model_id(found)
        && context_atom_starts(before)
        && !context_atom_continues(&text[end..])
    {
        return true;
    }
    if versioned_path_target(text, start, end) {
        return true;
    }
    // A domain ending at `_` is a prefix of an identifier such as a Python
    // decorator, not a complete DNS mail domain (`@functools.lru_cache`).
    if text[end..].starts_with('_') {
        return true;
    }
    if before.ends_with("//") {
        // Bare service userinfo is kept; personal-looking or encoded email
        // userinfo is still a mailbox even in a URL.
        return !personal_remote_address(found) && !text[end..].starts_with('@');
    }
    if let Some(rest) = text[end..].strip_prefix(':') {
        // scp syntax needs either the conventional git user or a path after
        // the colon; arbitrary role suffixes such as :admin are not paths.
        let path = matches!(rest.chars().next(), Some('/' | '~' | '.'))
            || rest
                .split_whitespace()
                .next()
                .is_some_and(|token| token.contains('/') || token.ends_with(".git"));
        if found.split('@').next() == Some("git") || path {
            return true;
        }
    }
    if found.starts_with("git@")
        && ["github.com", "gitlab.com", "bitbucket.org"]
            .iter()
            .any(|host| found.ends_with(host))
    {
        return true;
    }
    if before
        .strip_suffix(|c: char| c.is_whitespace())
        .and_then(|rest| rest.split_whitespace().next_back())
        .is_some_and(|word| {
            REMOTE_COMMANDS
                .iter()
                .any(|command| word.eq_ignore_ascii_case(command))
        })
    {
        // Keep automation account targets, but personal-looking local parts
        // and familiar mailbox hosts are redacted even after ssh/scp/etc.
        return !personal_remote_address(found);
    }
    false
}

/// Recognize semantic field names across case and identifier separators,
/// without changing their original spelling or matching unknown suffixes.
fn normalized_field_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn mailbox_field(value: &str) -> bool {
    matches!(
        normalized_field_name(value).as_str(),
        "email" | "mail" | "mailbox" | "emailaddress" | "useremail" | "contactemail" | "contact"
    )
}

fn assignment_field(before: &str) -> Option<&str> {
    let (prefix, suffix) = before
        .trim_end()
        .trim_end_matches(['"', '\''])
        .trim_end()
        .rsplit_once(['=', ':'])?;
    if !suffix.is_empty() {
        return None;
    }
    prefix
        .trim_end()
        .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, '{' | '[' | ','))
        .next()
        .map(|field| field.trim_matches(['"', '\'']))
}

fn explicit_mailbox_field(before: &str) -> bool {
    assignment_field(before)
        .is_some_and(|field| field.rsplit(['.', ':']).next().is_some_and(mailbox_field))
}

/// RFC atext also contains field and locator punctuation. Preserve those
/// delimiters when the enclosing syntax identifies the mailbox value.
fn mailbox_value_start(text: &str, local: regex::Match<'_>) -> usize {
    let mut start = local.start();
    let value = local.as_str();
    let scheme = text[..start].strip_suffix(':').and_then(|before| {
        before
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '+' | '-' | '.'))
            .next()
    });
    if value.starts_with("//")
        && scheme.is_some_and(|scheme| {
            scheme
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic())
        })
    {
        start += 2;
    } else if text[..start].ends_with('@')
        && let Some((scope, package)) = value.split_once('/')
        && !scope.is_empty()
        && !package.is_empty()
        && [scope, package].into_iter().all(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        })
    {
        start += scope.len() + 1;
    }
    if let Some((field, _)) = text[start..local.end()].split_once('=')
        && field
            .split_whitespace()
            .next_back()
            .is_some_and(mailbox_field)
    {
        start += field.len() + 1;
        start += text[start..local.end()].len() - text[start..local.end()].trim_start().len();
    }
    start
}

fn literal_mailbox_span(text: &str, caps: &regex::Captures<'_>) -> Option<std::ops::Range<usize>> {
    let found = caps.get(0)?;
    let local = caps.name("local")?;
    let mut start = mailbox_value_start(text, local);
    if !explicit_mailbox_field(&text[..start]) && remote_target(text, start, found.end()) {
        return None;
    }
    let mut end = found.end();
    let atom = diagnostic_atom_span(text, start, end);
    let value_start = diagnostic_value_start(text, &atom);
    let prefix_start = start.max(value_start);
    let version_prefix =
        version_or_model_id(&text[prefix_start..end]) && context_atom_starts(&text[..prefix_start]);
    let path_prefix = haider_tools::is_public_versioned_path(&text[value_start..end]);
    if (version_prefix || path_prefix) && context_atom_continues(&text[end..]) {
        // An invalid continuation of a release/model prefix is still one atom.
        // Removing just the address-shaped prefix would leave a short opaque
        // tail that the later whole-atom scanner could no longer recognize.
        start = prefix_start;
        end = atom.start + text[atom].trim_end_matches(['.', ':']).len();
    }
    Some(start..end)
}

fn replace_mailbox_spans(text: &str, mut spans: Vec<std::ops::Range<usize>>) -> String {
    spans.sort_unstable_by_key(|span| (span.start, span.end));
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for span in spans {
        if let Some(previous) = merged.last_mut()
            && span.start <= previous.end
        {
            previous.end = previous.end.max(span.end);
        } else {
            merged.push(span);
        }
    }
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for span in merged {
        output.push_str(&text[last..span.start]);
        push_masked_mailbox_span(&mut output, &text[span.clone()]);
        last = span.end;
    }
    output.push_str(&text[last..]);
    output
}

/// Owned markers contain sanitized URIs. Redacting an enclosing atom must
/// retain those markers so fixed public routes can be restored afterwards.
fn push_masked_mailbox_span(output: &mut String, value: &str) {
    let mut cursor = 0;
    for marker in PROTECTED_URI_MARKER.find_iter(value) {
        if cursor < marker.start() {
            output.push_str(EMAIL_REDACTED);
        }
        output.push_str(marker.as_str());
        cursor = marker.end();
    }
    if cursor < value.len() {
        output.push_str(EMAIL_REDACTED);
    }
}

/// Grammar words and diagnostic verbs do not establish a spoken mailbox.
/// Match address syntax or explicit mail context, rather than personal names.
const SPOKEN_STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "and",
    "or",
    "to",
    "for",
    "from",
    "by",
    "with",
    "in",
    "on",
    "of",
    "as",
    "out",
    "failed",
    "refused",
    "raised",
    "deployed",
    "thrown",
    "called",
    "located",
    "hosted",
    "running",
    "stopped",
    "error",
    "exception",
    "request",
    "quota",
    "connection",
    "is",
    "was",
    "were",
    "not",
    "function",
    "defined",
    "occurred",
    "timeout",
    "listening",
    "served",
    "available",
    "found",
    "timed",
    "returned",
    "reported",
    "sent",
    "received",
    "loaded",
    "created",
    "opened",
    "closed",
    "started",
    "ended",
    "retry",
    "invalid",
    "parse",
    "model",
    "service",
    "server",
    "client",
    "file",
    // Instructions and field labels commonly precede a person's spoken
    // address. They belong to the diagnostic, not the mailbox.
    "contact",
    "owner",
    "seat",
    "user",
    "account",
    "customer",
    "person",
    "admin",
    "please",
    "look",
    "check",
    "bad",
    "payment",
    "unprocessable",
    "circuit",
    "claude",
    "http",
    "https",
    "tls",
    "ssl",
    "smtp",
    "ssh",
    "grpc",
    "rpc",
    "dns",
    "tcp",
    "udp",
];

fn host_identifier(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "worker", "node", "server", "pod", "replica", "host", "proxy", "instance", "db",
    ]
    .iter()
    .any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|tail| {
            !tail.is_empty() && (tail.starts_with('-') || tail.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

fn spoken_mailbox_start(text: &str, caps: &regex::Captures<'_>) -> Option<usize> {
    let found = caps.get(0)?;
    let local = caps.name("local")?;
    let start = mailbox_value_start(text, local);
    let local_text = &text[start..local.end()];
    let domain = caps.name("domain")?.as_str();
    let spelled = ADDRESS_DOT
        .find_iter(domain)
        .any(|dot| dot.as_str().to_ascii_lowercase().contains("dot"));
    let tail = &text[found.end()..];
    let known_mail_host = MAIL_DOMAINS.contains(&domain.to_ascii_lowercase().as_str());
    // A weak contact instruction can name a service code or source file.
    // Explicit mail fields and spelled domains still establish a mailbox.
    let service_endpoint = domain.split('.').next().is_some_and(|label| {
        [
            "api", "db", "files", "node", "server", "worker", "proxy", "help", "support", "status",
            "docs",
        ]
        .iter()
        .any(|prefix| label.eq_ignore_ascii_case(prefix))
    });
    let mail_label = text[..start]
        .split_whitespace()
        .rev()
        .take(3)
        .chain(local_text.split_whitespace().take(1))
        .any(|word| {
            let word = word.trim_end_matches([':', '=']);
            mailbox_field(word) && normalized_field_name(word) != "contact"
        });
    let contact_label = text[..start]
        .split_whitespace()
        .rev()
        .take(3)
        .chain(local_text.split_whitespace().take(1))
        .any(|word| normalized_field_name(word.trim_end_matches([':', '='])) == "contact");
    let explicit_field = explicit_mailbox_field(&text[..start]);
    let dotted_local = local_text.contains('.') && !local_text.contains(char::is_whitespace);
    let inline_local = !text[local.end()..caps.name("domain")?.start()].contains('\n');
    let digit_mail_local = inline_local
        && local_text.split_whitespace().any(|word| {
            word.chars().next().is_some_and(char::is_lowercase)
                && word.chars().any(|ch| ch.is_ascii_digit())
        });
    if !(known_mail_host
        || spelled
        || mail_label
        || contact_label
        || explicit_field
        || dotted_local
        || digit_mail_local
        || local_text.contains('+'))
        && let Some(arguments) = tail
            .trim_start()
            .strip_prefix('(')
            .and_then(|rest| rest.split_once(')').map(|(arguments, _)| arguments))
        && source_frame(domain, arguments, tail.starts_with('('))
    {
        return None;
    }
    let tld = domain
        .rsplit(['.', '．', '。', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // A complete English clause about dot notation is a locator diagnostic.
    // Explicit mail/contact fields still establish an address in that clause.
    let mut predicate = tail.split_whitespace();
    let locative_predicate = predicate.next().is_some_and(|word| {
        matches!(
            word.to_ascii_lowercase().as_str(),
            "is" | "are" | "was" | "were"
        )
    }) && predicate
        .next()
        .is_some_and(|word| dictionary_word(word.trim_matches(|ch: char| !ch.is_alphanumeric())));
    if !mail_label
        && !contact_label
        && !explicit_field
        && !known_mail_host
        && spelled
        && locative_predicate
        && local_text.split_whitespace().all(dictionary_word)
        && domain.split_whitespace().all(dictionary_word)
        && domain
            .split_whitespace()
            .next_back()
            .is_some_and(|word| word.eq_ignore_ascii_case("notation"))
    {
        return None;
    }
    // An ordinary phrase before "at" remains diagnostic prose. A spelled
    // domain supplies address evidence for a single local atom; a mail field
    // or contact cue can also establish a multiword local.
    let contact_mail = contact_label && (!service_endpoint || spelled);
    let spelled_mail = spelled && local_text.split_whitespace().count() == 1;
    if !(mail_label
        || explicit_field
        || known_mail_host
        || contact_mail
        || spelled_mail
        || local_text.contains(['.', '+']))
        && local_text.split_whitespace().all(dictionary_word)
    {
        return None;
    }
    let starts = std::iter::once(0).chain(
        local_text
            .char_indices()
            .filter(|(_, ch)| ch.is_whitespace())
            .map(|(index, ch)| index + ch.len_utf8()),
    );
    starts
        .filter(|offset| *offset < local_text.len())
        .find_map(|offset| {
            let candidate = &local_text[offset..];
            let words: Vec<_> = candidate.split_whitespace().collect();
            let before = &text[..start + offset];
            let cue = before.split_whitespace().rev().take(3).find_map(|word| {
                let lower = normalized_field_name(word.trim_end_matches([':', '=']));
                mailbox_field(&lower).then_some(lower)
            });
            let lead = before
                .split_whitespace()
                .next_back()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let lower = candidate.to_ascii_lowercase();
            let plus_tag = candidate
                .split_once('+')
                .is_some_and(|(name, tag)| !name.is_empty() && !tag.is_empty());
            let strong_mail = cue.as_deref().is_some_and(|cue| {
                cue != "contact"
                    || spelled
                    || !service_endpoint && !SOURCE_EXTENSIONS.contains(&tld.as_str())
            }) || known_mail_host
                || explicit_field
                || plus_tag;
            let first_word = words.first()?.to_ascii_lowercase();
            if !explicit_field
                && (words.len() > 1 && matches!(first_word.as_str(), "email" | "mail")
                    || SPOKEN_STOPWORDS.contains(&first_word.as_str())
                        && (words.len() > 1 || !strong_mail))
            {
                return None;
            }
            // An opaque digit-bearing code after an English diagnostic phrase
            // is not mailbox evidence by itself. Explicit mail cues/domains,
            // tags and spelled dots still take precedence.
            let preceding_words = before.split_whitespace().rev().take(2).collect::<Vec<_>>();
            let diagnostic_phrase = preceding_words.len() == 2
                && preceding_words.iter().all(|word| {
                    let word = word.trim_matches(|ch: char| !ch.is_alphanumeric());
                    word.chars().next().is_some_and(char::is_uppercase) && dictionary_word(word)
                });
            let model = [
                "gpt", "claude", "gemini", "llama", "qwen", "mistral", "http", "status",
            ]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
                && candidate.chars().any(char::is_numeric);
            let version = version_atom(candidate)
                || lower.starts_with('v') && candidate.contains('.')
                || candidate
                    .split('-')
                    .skip(1)
                    .any(|part| part.bytes().next().is_some_and(|b| b.is_ascii_digit()));
            let snake_code = candidate.contains('_')
                && candidate
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || candidate.contains('_')
                    && candidate
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'_');
            let file_local = candidate.rsplit_once('.').is_some_and(|(_, extension)| {
                SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
            });
            let (namespace, type_name) = candidate.rsplit_once('.').unwrap_or(("", candidate));
            let exception = (type_name.ends_with("Exception") || type_name.ends_with("Error"))
                && !(cue.is_some()
                    && matches!(type_name, "Exception" | "Error")
                    && namespace.chars().all(char::is_alphabetic)
                    && namespace.chars().next().is_some_and(char::is_lowercase));
            if !strong_mail
                && (model
                    || version
                    || snake_code && !spelled && (cue.is_none() || service_endpoint)
                    || file_local
                    || exception
                    || host_identifier(candidate)
                    || matches!(
                        lead.as_str(),
                        "model" | "models" | "version" | "release" | "http" | "status" | "code"
                    ))
            {
                return None;
            }
            let digit_local = words.len() == 1
                && !diagnostic_phrase
                && candidate.chars().any(|ch| ch.is_ascii_digit())
                && candidate.chars().next().is_some_and(char::is_lowercase)
                && words
                    .iter()
                    .all(|word| word.chars().next().is_some_and(char::is_lowercase));
            // A source suffix needs explicit mail evidence: a spelled domain,
            // email/mail cue, or contact plus an alphabetic/dotted/tagged local.
            if SOURCE_EXTENSIONS.contains(&tld.as_str())
                && !spelled
                && !(strong_mail
                    || cue.as_deref().is_some_and(|cue| cue != "contact")
                    || cue.is_some()
                        && (candidate.chars().all(char::is_alphabetic)
                            || candidate.contains('.')
                            || plus_tag
                            || words.len() > 1))
            {
                return None;
            }
            let dotted_local = words.len() == 1
                && candidate.contains('.')
                && candidate.split('.').all(|part| {
                    !part.is_empty() && part.chars().all(|ch| ch.is_lowercase() || ch.is_numeric())
                });
            (explicit_field
                || cue.is_some()
                || known_mail_host
                || spelled
                || digit_local
                || dotted_local
                || plus_tag)
                .then_some(start + offset)
        })
}

fn source_frame(domain: &str, arguments: &str, touching_call: bool) -> bool {
    if !touching_call
        || domain.split('.').count() < 3
        || !domain
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '$'))
    {
        return false;
    }
    if arguments.is_empty() {
        return true;
    }
    haider_tools::frames::source_location(arguments).is_some()
}

fn mailbox_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut literal_cores = Vec::new();
    for caps in EMAIL.captures_iter(text) {
        if let Some(span) = literal_mailbox_span(text, &caps)
            && let Some(found) = caps.get(0)
        {
            literal_cores.push(span.start..found.end());
            spans.push(span);
        }
    }
    for caps in SPOKEN_EMAIL.captures_iter(text) {
        let Some(found) = caps.get(0) else {
            continue;
        };
        let Some(start) = spoken_mailbox_start(text, &caps) else {
            continue;
        };
        let Some(local) = caps.name("local") else {
            continue;
        };
        // A domain inside an existing literal address cannot become the
        // local part of a second spoken address. Its opaque continuation can.
        if !literal_cores.iter().any(|core| {
            core.contains(&start)
                && (local.end() <= core.end || !context_atom_continues(&text[core.end..]))
        }) {
            spans.push(start..found.end());
        }
    }
    spans
}

/// Replaces every email address (including the common obfuscations) with
/// [`EMAIL_REDACTED`]. Production callers scan the canonical view; NFKC
/// has already converted fullwidth at-signs to ASCII. See the module docs.
pub(crate) fn redact_email_addresses(text: &str) -> String {
    replace_mailbox_spans(text, mailbox_spans(text))
}

/// Whether the bracket at `open` starts a JSON-like structure.
fn opens_structure(text: &str, open: usize) -> bool {
    let rest = text[open + 1..].trim_start();
    let rest = rest.trim_start_matches('\\');
    rest.starts_with(['"', '\'', '{', '['])
        || rest.starts_with(':') && contains_request_key(&text[open..])
        || rest.split_once(':').is_some_and(|(key, _)| {
            let key = key.trim();
            !key.is_empty()
                && key
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// End (exclusive) of the structure opened at `open`, or the end of `text`
/// when it is truncated or unbalanced.
fn structure_end(text: &str, open: usize) -> usize {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, character) in text[open..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        match quote {
            Some(q) if character == q => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return open + offset + character.len_utf8();
                    }
                }
                _ => {}
            },
        }
    }
    text.len()
}

#[derive(Default)]
struct StructureKeys {
    request: bool,
    // Quote offsets in the current text, never offsets into a decoded copy.
    diagnostics: Vec<usize>,
}

/// Read keys once for both the object and quoted-value limits. An error
/// envelope can contain nested descriptions. Its closing brace ends that
/// exception, and a request key at any depth still wins.
fn structure_keys(text: &str) -> StructureKeys {
    let mut keys = StructureKeys::default();
    let mut chars = text.char_indices();
    let mut after_delimiter = false;
    let mut error_end = 0;
    while let Some((index, ch)) = chars.next() {
        if matches!(ch, '{' | '[' | '(' | ',') || ch.is_whitespace() {
            after_delimiter = true;
            continue;
        }
        // Ruby symbol keys use `:content => value`.
        if ch == ':' && after_delimiter {
            continue;
        }
        let can_start = std::mem::take(&mut after_delimiter);
        let (key, end) = if matches!(ch, '\'' | '"') {
            if ch == '\'' && text[..index].ends_with(char::is_alphanumeric) {
                continue;
            }
            let mut escaped = false;
            let Some((end, _)) = chars.by_ref().find(|&(_, c)| {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == ch {
                    return true;
                }
                false
            }) else {
                break;
            };
            (&text[index + 1..end], end + 1)
        } else if can_start {
            let tail = &text[index..];
            let length = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
                .unwrap_or(tail.len());
            if length == 0 {
                continue;
            }
            (&tail[..length], index + length)
        } else {
            continue;
        };
        let rest = text[end..].trim_start();
        let Some(value) = rest
            .strip_prefix("=>")
            .or_else(|| rest.strip_prefix([':', '=']))
        else {
            continue;
        };
        keys.request |= request_key(key);
        let value = value.trim_start();
        let start = text.len() - value.len();
        if key == "error" && start >= error_end && value.starts_with('{') {
            error_end = structure_end(text, start);
        } else if start < error_end
            && matches!(key, "message" | "description" | "reason")
            && value.starts_with(['"', '\''])
        {
            keys.diagnostics.push(start);
        }
    }
    keys
}

fn contains_request_key(span: &str) -> bool {
    structure_keys(&crate::local_canonical::CanonicalText::new(span).text).request
}

fn request_key(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect();
    REQUEST_KEYS.iter().any(|key| {
        key.chars()
            .filter(char::is_ascii_alphanumeric)
            .eq(normalized.chars())
    })
}

/// Short enum choices have no request body and remain useful diagnostics even
/// when a large list crosses the ordinary length threshold.
fn short_identifier_list(span: &str) -> bool {
    let Some(inner) = span.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let mut any = false;
    for item in inner.split(',') {
        let item = item.trim();
        let Some(value) = item
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| item.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        else {
            return false;
        };
        if value.is_empty()
            || value.chars().count() > 32
            || !value
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return false;
        }
        any = true;
    }
    any
}

fn omit_json_spans(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find(['{', '[']) {
        let open = cursor + relative;
        if opens_structure(text, open) {
            output.push_str(&text[cursor..open]);
            let end = structure_end(text, open);
            let span = &text[open..end];
            let keys = structure_keys(span);
            let canonical = crate::local_canonical::CanonicalText::new(span);
            if keys.request
                || (canonical.text != span && structure_keys(&canonical.text).request)
                || (span.chars().count() >= LARGE_STRUCTURE_CHARS
                    && !short_identifier_list(span)
                    && keys.diagnostics.is_empty())
            {
                output.push_str(JSON_OMITTED);
            } else {
                output.push_str(&omit_long_quoted_values(span, true, &keys.diagnostics));
            }
            cursor = end;
        } else {
            output.push_str(&text[cursor..=open]);
            cursor = open + 1;
        }
    }
    output.push_str(&text[cursor..]);
    output
}

#[allow(clippy::expect_used)]
static REQUEST_REPR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\(").expect("request repr"));

fn omit_request_repr(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    let frames: Vec<_> = source_frames(text)
        .filter(|frame| frame.swift_labels)
        .collect();
    for found in REQUEST_REPR.find_iter(text) {
        if found.start() < cursor
            || frames
                .iter()
                .any(|frame| frame.symbol.start == found.start())
        {
            continue;
        }
        let mut depth = 1usize;
        let mut quote = None;
        let mut escaped = false;
        let mut end = None;
        for (offset, ch) in text[found.end()..].char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if let Some(q) = quote {
                if ch == q {
                    quote = None;
                }
                continue;
            }
            if ch == '\'' || ch == '"' {
                quote = Some(ch);
                continue;
            }
            if ch == '(' {
                depth += 1;
            }
            if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    end = Some(found.end() + offset + 1);
                    break;
                }
            }
        }
        let end = end.unwrap_or(text.len());
        let span = &text[found.start()..end];
        if contains_request_key(span) {
            output.push_str(&text[cursor..found.start()]);
            output.push_str(JSON_OMITTED);
            cursor = end;
        }
    }
    output.push_str(&text[cursor..]);
    output
}

/// Keep fixed routes even inside a long quote. Surrounding request text still
/// receives the long-value omission; punctuation-only wrappers remain intact.
fn public_routes_in_long_quote(body: &str) -> Option<String> {
    let mut routes = Vec::new();
    let mut outside = String::new();
    let mut cursor = 0;
    let mut matches: Vec<_> = NETWORK_URL
        .find_iter(body)
        .chain(SCHEMELESS_URL.find_iter(body))
        .collect();
    matches.sort_by_key(|found| (found.start(), std::cmp::Reverse(found.end())));
    for found in matches {
        if found.start() < cursor {
            continue;
        }
        let route = unquote_uri(&body[..found.start()], found.as_str());
        let authority = route.split_once("://").map_or(route, |(_, rest)| rest);
        let Some((host, suffix)) = authority.split_once('/') else {
            continue;
        };
        // Sanitization has already masked userinfo and unsafe ports. DNS host
        // and public-path matching are independent of that routing metadata.
        let host = host
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default();
        let path = format!("/{suffix}");
        let path = path
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches(['.', ',', ';', ')', ':', ']', '}']);
        if !fixed_endpoint_route(&host.to_ascii_lowercase(), path) {
            continue;
        }
        outside.push_str(&body[cursor..found.start()]);
        routes.push(route);
        cursor = found.end();
    }
    if routes.is_empty() {
        return None;
    }
    outside.push_str(&body[cursor..]);
    if outside
        .chars()
        .all(|ch| ch.is_whitespace() || "()[]{}<>`“”‘’«»".contains(ch))
    {
        Some(body.to_owned())
    } else {
        Some(format!("[long quoted value omitted] {}", routes.join(" ")))
    }
}

fn omit_long_quoted_values(text: &str, single_quoted: bool, diagnostics: &[usize]) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find(|c| c == '"' || (single_quoted && c == '\'')) {
        let open = cursor + relative;
        let delimiter = text[open..].chars().next().unwrap_or('"');
        // An apostrophe in ordinary prose is not the start of a quoted value.
        if delimiter == '\''
            && text[..open]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric())
        {
            output.push_str(&text[cursor..=open]);
            cursor = open + 1;
            continue;
        }
        let body = &text[open + 1..];
        let mut escaped = false;
        let close = body.char_indices().find_map(|(offset, character)| {
            if escaped {
                escaped = false;
                None
            } else if character == '\\' {
                escaped = true;
                None
            } else {
                (character == delimiter).then_some(offset)
            }
        });
        let Some(close) = close else {
            break;
        };
        let end = open + 1 + close + 1;
        output.push_str(&text[cursor..open]);
        let error_message = diagnostics.binary_search(&open).is_ok();
        if body[..close].chars().count() >= LONG_QUOTED_CHARS && !error_message {
            if let Some(public) = public_routes_in_long_quote(&body[..close]) {
                output.push(delimiter);
                output.push_str(&public);
                output.push(delimiter);
            } else if delimiter == '"' {
                output.push_str(QUOTED_OMITTED);
            } else {
                output.push_str("'[long quoted value omitted]'");
            }
        } else {
            output.push_str(&text[open..end]);
        }
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

/// Removes echoed request data (JSON structures and long quoted values)
/// from provider prose. See the module documentation for the rule.
pub(crate) fn omit_structured_echo(text: &str) -> String {
    let prose = omit_request_repr(&omit_json_spans(text));
    omit_long_quoted_values(&prose, false, &structure_keys(&prose).diagnostics)
}

/// The personal-data pass of the owner-local boundary: omits echoed request
/// data, then redacts email addresses. The caller neutralizes invisible text
/// before running any secret or personal-data scanner.
pub(crate) fn redact_local_personal_data(text: &str) -> String {
    redact_email_addresses(&omit_structured_echo(text))
}
