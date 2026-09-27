//! Personal-data redaction for owner-local provider prose (lane
//! 973-provider-error-detail-fixes, orchestrator ruling 2026-09-26 17:44).
//!
//! Unknown provider text is withheld from every shareable surface, but it is
//! still shown to the owner (TUI, CLI print, owner-UID watch stream) and kept
//! in the local journal. Two kinds of content are removed from that text even
//! there:
//!
//! - **Email addresses** ([`redact_email_addresses`]). Ordinary and common
//!   obfuscated mailboxes are removed; remote targets and version/model IDs
//!   are exempt only under the narrow rules next to [`remote_target`].
//! - **Echoed request data** ([`omit_structured_echo`]). A JSON-like span is
//!   omitted when a quoted key names request content (or a Haider error-wire
//!   field), or its length reaches 256 characters. Short diagnostic objects
//!   and enum lists survive, with email and long quoted values still redacted.

use regex::Regex;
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
    "contents",
    "prompt",
    "system",
    "content",
    "parts",
    "text",
    "tools",
    "instructions",
    "input_schema",
    // A provider error cannot legitimately assign Haider's error-wire fields;
    // treating such an object as data prevents local wire-field injection.
    "detail",
    "provider_raw_detail",
    "local_message_detail",
    "explanation",
];

const ATOM: &str = r"[\p{L}\p{N}!#$%*+^_~-]+";
const OPEN: &str = r"[\[({<]";
const CLOSE: &str = r"[\])}>]";
const LABEL: &str = r"[\p{L}\p{N}](?:[\p{L}\p{N}-]{0,61}[\p{L}\p{N}])?";
const TLD: &str = r"\p{L}[\p{L}\p{N}-]{0,61}[\p{L}\p{N}]";
// Spoken forms use unbounded label repetition: counted Unicode repetitions
// make the combined spoken pattern exceed regex's compiled-size limit.
const SPOKEN_LABEL: &str = r"[\p{L}\p{N}](?:[\p{L}\p{N}-]*[\p{L}\p{N}])?";
const SPOKEN_TLD: &str = r"\p{L}[\p{L}\p{N}-]*[\p{L}\p{N}]";

fn dot_separator() -> String {
    format!(r"(?:[.．。]|[ \t]*{OPEN}[ \t]*(?i:dot)[ \t]*{CLOSE}[ \t]*)")
}

#[allow(clippy::expect_used)]
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    let dot = dot_separator();
    let at = format!(
        r"(?:@|＠|﹫|(?i:%40|&#(?:0*64|x0*40);|&commat;)|{OPEN}[ \t]*(?i:at)[ \t]*{CLOSE})"
    );
    let local = format!(r#"(?:{ATOM}(?:{dot}{ATOM})*|"[^"\r\n]{{1,64}}")"#);
    let pattern = format!(r"{local}[ \t]*{at}[ \t]*(?:{LABEL}{dot})+{TLD}");
    Regex::new(&pattern).expect("static email pattern")
});

#[allow(clippy::expect_used)]
static SPOKEN_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    // A spaced personal name is also a common spoken local part. The
    // two-word arm excludes punctuation so `for robin.quill at ...` starts at
    // `robin.quill`, rather than swallowing the preceding diagnostic word.
    let local_at = r"(?:[\p{L}\p{N}]+[ \t]+[\p{L}\p{N}]+|[\p{L}\p{N}._%+-]+)[ \t]+(?i:at)[ \t]+";
    let real_dot = format!(r"(?:{SPOKEN_LABEL}[.．。])+{SPOKEN_TLD}\b");
    // A spelled-out dot needs a plausible TLD to avoid ordinary diagnostics
    // such as "at position dot notation" and "at line dot py".
    let spoken_dot = format!(
        r"{SPOKEN_LABEL}(?:[ \t]+(?i:dot)[ \t]+{SPOKEN_LABEL})*[ \t]+(?i:dot)[ \t]+(?i:com|org|net|edu|gov|io|ai|dev|example|test|invalid|co|uk|de)\b"
    );
    let pattern = format!("{local_at}(?:{real_dot}|{spoken_dot})");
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
static BENIGN_URI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i:https?)://(?:[A-Za-z][A-Za-z0-9_-]{0,15}@)?(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}/[A-Za-z0-9._/-]+(?:@[A-Za-z0-9._-]+)?",
    )
    .expect("static benign URI pattern")
});

fn benign_uri_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 16
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && haider_tools::redact_output_text(value) == value
}

/// A short public URL or package artifact reference can look high-entropy as
/// one token even when every component is ordinary. Shield only URLs with a
/// plain host, short individually safe components, no password, port, query,
/// or fragment, and nonpersonal service userinfo. The ordinary scanners still
/// see everything else, including `https://user:password@host`.
fn benign_uri(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '/'))
        || after.is_some_and(|c| {
            c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '?' | '#' | ':' | '@' | '%')
        })
    {
        return false;
    }
    let found = &text[start..end];
    if found.len() > 128 {
        return false;
    }
    let Some((_, rest)) = found.split_once("://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let (user, host) = authority
        .split_once('@')
        .map_or((None, authority), |(user, host)| (Some(user), host));
    if user.is_some_and(|user| {
        !benign_uri_component(user) || personal_remote_address(&format!("{user}@{host}"))
    }) {
        return false;
    }
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    if !prefix.split('.').all(benign_uri_component) {
        return false;
    }
    let (path, revision) = path
        .rsplit_once('@')
        .map_or((path, None), |(path, revision)| (path, Some(revision)));
    path.split('/').all(benign_uri_component) && revision.is_none_or(benign_uri_component)
}

/// Hide narrowly validated public URI identifiers from the generic entropy
/// scanner; a private-use sentinel cannot collide with input because the
/// shielding pass is disabled when either sentinel already appears in it.
pub(crate) fn shield_benign_uris(text: &str) -> (String, Vec<String>) {
    const OPEN: char = '\u{e000}';
    const CLOSE: char = '\u{e001}';
    if text.contains(OPEN) || text.contains(CLOSE) {
        return (text.to_owned(), Vec::new());
    }
    let mut output = String::with_capacity(text.len());
    let mut values = Vec::new();
    let mut cursor = 0;
    for found in BENIGN_URI.find_iter(text) {
        if !benign_uri(text, found.start(), found.end()) {
            continue;
        }
        output.push_str(&text[cursor..found.start()]);
        output.push(OPEN);
        output.push_str(&values.len().to_string());
        output.push(CLOSE);
        values.push(found.as_str().to_owned());
        cursor = found.end();
    }
    output.push_str(&text[cursor..]);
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
    let numeric_release = labels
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

/// Whether a matched token is a version/model identifier or a nonpersonal
/// URL/remote target rather than a mailbox.
fn remote_target(text: &str, start: usize, end: usize) -> bool {
    let before = &text[..start];
    let found = &text[start..end];
    if version_or_model_id(found) {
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
    if before
        .strip_suffix('/')
        .and_then(|s| s.split_whitespace().next_back())
        .is_some_and(|token| token.starts_with('@') && !token[1..].contains('/'))
    {
        // Scoped package paths (@scope/name@version) are identifiers.
        return true;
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

fn replace_matches(text: &str, regex: &Regex) -> String {
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for found in regex.find_iter(text) {
        if remote_target(text, found.start(), found.end()) {
            continue;
        }
        output.push_str(&text[last..found.start()]);
        output.push_str(EMAIL_REDACTED);
        last = found.end();
    }
    output.push_str(&text[last..]);
    output
}

/// Replaces every email address (including the common obfuscations) with
/// [`EMAIL_REDACTED`]. See the module documentation for the pattern.
pub(crate) fn redact_email_addresses(text: &str) -> String {
    let symbolic = replace_matches(text, &EMAIL);
    replace_matches(&symbolic, &SPOKEN_EMAIL)
}

/// Whether the bracket at `open` starts a JSON-like structure.
fn opens_structure(text: &str, open: usize) -> bool {
    let rest = text[open + 1..].trim_start();
    let rest = rest.strip_prefix('\\').unwrap_or(rest);
    rest.starts_with(['"', '\'', '{', '['])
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

/// A key is a quoted string immediately followed by a colon. Inspect keys at
/// every nesting level, never values such as Pydantic's `loc` tuple.
fn contains_request_key(span: &str) -> bool {
    // Some providers quote their rendered JSON a second time. Unescape just
    // the quotes for this key scan; the original span is retained or omitted.
    let scan = span.replace("\\\"", "\"");
    let mut chars = scan.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '\'' && ch != '"' {
            continue;
        }
        let mut value = String::new();
        let mut escaped = false;
        let mut closed = false;
        for (_, part) in chars.by_ref() {
            if escaped {
                value.push(part);
                escaped = false;
            } else if part == '\\' {
                escaped = true;
            } else if part == ch {
                closed = true;
                break;
            } else {
                value.push(part);
            }
        }
        if !closed {
            break;
        }
        while chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_some_and(|(_, c)| *c == ':') && REQUEST_KEYS.contains(&value.as_str()) {
            return true;
        }
    }
    false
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
            if contains_request_key(span)
                || (span.chars().count() >= LARGE_STRUCTURE_CHARS && !short_identifier_list(span))
            {
                output.push_str(JSON_OMITTED);
            } else {
                output.push_str(&omit_long_quoted_values(span, true));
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

fn omit_long_quoted_values(text: &str, single_quoted: bool) -> String {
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
        if body[..close].chars().count() >= LONG_QUOTED_CHARS {
            if delimiter == '"' {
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
    omit_long_quoted_values(&omit_json_spans(text), false)
}

/// The personal-data pass of the owner-local boundary: omits echoed request
/// data, then redacts email addresses. The caller neutralizes invisible text
/// before running any secret or personal-data scanner.
pub(crate) fn redact_local_personal_data(text: &str) -> String {
    redact_email_addresses(&omit_structured_echo(text))
}
