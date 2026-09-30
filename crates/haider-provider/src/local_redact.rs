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
//! - **URL capabilities** are masked per segment before the shared scanner.
//!   Only bundled dictionary words, bounded versions/IDs and documented public
//!   model/package atoms survive. Userinfo, query values and fragments never do.
//! - **Echoed request data** ([`omit_structured_echo`]). A JSON-like span is
//!   omitted when a quoted or unquoted key names request content (or a Haider error-wire
//!   field), or its length reaches 256 characters. Short diagnostic objects
//!   and enum lists survive, with email and long quoted values still redacted.
//!   Provider error envelopes retain their diagnostic `message` values, with
//!   secret spans masked; request keys still take precedence over that exception.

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
#[allow(clippy::expect_used)]
static ERROR_OBJECT_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:"error"|'error')\s*:"#).expect("error object key"));
#[allow(clippy::expect_used)]
static MESSAGE_VALUE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:"message"|'message')\s*:\s*$"#).expect("message value key"));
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
    // Whitespace before a real dot establishes obfuscation. Letting a plain
    // trailing period consume following spaces would eat the next sentence.
    format!(r"(?:[.．。]|[ \t]+[.．。][ \t]*|[ \t]*{OPEN}[ \t]*(?i:dot)[ \t]*{CLOSE}[ \t]*)")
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
    let local_at = r"(?P<local>(?:[\p{L}\p{N}]+[ \t]+){1,2}[\p{L}\p{N}]+|[\p{L}\p{N}._%+-]+)(?:[ \t]+(?i:at)[ \t]+|[ \t]*-(?i:at)-[ \t]*)";
    let real_dot = format!(r"(?:{SPOKEN_LABEL}(?:[.．。]|[ \t]+[.．。][ \t]*))+{SPOKEN_TLD}\b");
    // A spelled-out dot needs a plausible TLD to avoid ordinary diagnostics
    // such as "at position dot notation" and "at line dot py".
    let spoken_dot = format!(
        r"{SPOKEN_LABEL}(?:[ \t]+(?i:dot)[ \t]+{SPOKEN_LABEL})*[ \t]+(?i:dot)[ \t]+(?i:com|org|net|edu|gov|io|ai|dev|app|me|info|biz|example|test|invalid|co|uk|de|[a-z]{{2}})\b"
    );
    let pattern = format!("{local_at}(?P<domain>{real_dot}|{spoken_dot})");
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
    Regex::new(r#"(?i:https?|ftps?|sftp|git|wss?)://[^\s<>"']+"#).expect("network URL")
});

static URL_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| include_str!("url_words.txt").lines().collect());

const MASKED_URL_ATOM: &str = "[REDACTED:high_entropy]";

#[allow(clippy::expect_used)]
static LABELED_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(token\s+)([A-Za-z0-9_-]{8,})(\s+rejected\b)")
        .expect("explicitly labeled token")
});

/// A provider that explicitly names a rejected token has supplied stronger
/// evidence than the token's spelling, including for letters-only values.
pub(crate) fn redact_labeled_tokens(text: &str) -> String {
    LABELED_TOKEN
        .replace_all(text, |caps: &regex::Captures<'_>| {
            format!("{}{}{}", &caps[1], MASKED_URL_ATOM, &caps[3])
        })
        .into_owned()
}

#[allow(clippy::expect_used)]
static BENIGN_STACK_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"node:internal/[A-Za-z0-9._/-]+(?::[0-9]+){0,2}")
        .expect("static Node internal stack path")
});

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
        && (url_version(rest)
            || (!rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|b| b.is_ascii_digit())))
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
    if public && host == "platform.openai.com" && lower == "4o" {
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
    (2..=3).contains(&parts.len())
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
    if segment.len() == 7
        && segment.as_bytes()[..4].iter().all(u8::is_ascii_digit)
        && segment.as_bytes()[4] == b'-'
        && segment.as_bytes()[5..].iter().all(u8::is_ascii_digit)
        && (1..=12).contains(&segment[5..].parse::<u8>().unwrap_or(0))
    {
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

fn safe_host_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    label.split('-').all(|word| {
        let lower = word.to_ascii_lowercase();
        URL_WORDS.contains(lower.as_str())
            || (!word.is_empty() && word.len() <= 3 && word.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn sanitize_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return MASKED_URL_ATOM.to_owned();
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
    let public = public_host(&host_lower)
        && (host_lower != "platform.openai.com"
            || suffix
                .strip_prefix("/docs")
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#'])));
    let mut result = format!("{scheme}://");
    if userinfo.is_some() {
        result.push_str(MASKED_URL_ATOM);
        result.push('@');
    }
    let ipv6 = name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'))
        .is_some_and(|name| name.parse::<std::net::Ipv6Addr>().is_ok());
    let labels: Vec<&str> = name.split('.').collect();
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            result.push('.');
        }
        let tld = labels.len() > 1
            && index == labels.len() - 1
            && (2..=24).contains(&label.len())
            && label.bytes().all(|b| b.is_ascii_alphabetic());
        if ipv6 || public || tld || safe_host_label(label) {
            result.push_str(label);
        } else {
            result.push_str(MASKED_URL_ATOM);
        }
    }
    if let Some(port) = port {
        result.push(':');
        if port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()) {
            result.push_str(port);
        } else {
            result.push_str(MASKED_URL_ATOM);
        }
    }
    let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
    let path = &suffix[..path_end];
    let path_segments: Vec<_> = path.split('/').collect();
    let mut numeric_chain = vec![false; path_segments.len()];
    let mut run = 0;
    while run < path_segments.len() {
        if !path_segments[run].bytes().all(|b| b.is_ascii_digit()) || path_segments[run].is_empty()
        {
            run += 1;
            continue;
        }
        let mut end = run;
        let mut digits = 0;
        while end < path_segments.len()
            && !path_segments[end].is_empty()
            && path_segments[end].bytes().all(|b| b.is_ascii_digit())
        {
            digits += path_segments[end].len();
            end += 1;
        }
        if end - run > 1 && digits > 3 {
            numeric_chain[run..end].fill(true);
        }
        run = end;
    }
    for (index, segment) in path_segments.into_iter().enumerate() {
        if index > 0 {
            result.push('/');
        }
        if !numeric_chain[index] && url_segment(segment, public, &host_lower) {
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
            let Some((key, _value)) = pair.split_once('=') else {
                result.push_str(MASKED_URL_ATOM);
                continue;
            };
            if url_segment(key, public, &host_lower) {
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

fn benign_stack_path(text: &str, start: usize, end: usize) -> bool {
    if text[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '?' | '#' | ':' | '@' | '%'))
    {
        return false;
    }
    let Some(mut path) = text[start..end].strip_prefix("node:internal/") else {
        return false;
    };
    for _ in 0..2 {
        let Some((rest, number)) = path.rsplit_once(':') else {
            break;
        };
        if !number.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        path = rest;
    }
    !path.is_empty() && path.split('/').all(|part| url_segment(part, false, ""))
}

/// Sanitize each network URL before the generic scanner sees it. The sentinel
/// protects only the sanitized rendering; input copies of either sentinel
/// are removed before placeholders are generated.
pub(crate) fn shield_benign_uris(text: &str) -> (String, Vec<String>) {
    const OPEN: char = '\u{e000}';
    const CLOSE: char = '\u{e001}';
    let cleaned = text
        .replace(OPEN, "[REDACTED]")
        .replace(CLOSE, "[REDACTED]");
    let text = cleaned.as_str();
    let mut spans = Vec::new();
    for found in NETWORK_URL.find_iter(text) {
        let url = found.as_str();
        let trimmed = url.trim_end_matches(['.', ',', ';', ')']);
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
                sanitize_url(trimmed),
            ));
        }
    }
    for found in BENIGN_STACK_PATH.find_iter(text) {
        if benign_stack_path(text, found.start(), found.end()) {
            spans.push((found.start(), found.end(), found.as_str().to_owned()));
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
        output.push_str(&text[cursor..start]);
        output.push(OPEN);
        output.push_str(&values.len().to_string());
        output.push(CLOSE);
        values.push(sanitized);
        cursor = end;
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

/// Grammar words and diagnostic verbs cannot be a spoken local part. A
/// personal name may be two or three words; a single word needs a mailbox
/// character or a spelled-domain form with mailbox context.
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
];

const SOURCE_EXTENSIONS: &[&str] = &[
    "py",
    "js",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "jsx",
    "rs",
    "go",
    "java",
    "kt",
    "kts",
    "rb",
    "php",
    "c",
    "cc",
    "cpp",
    "h",
    "hpp",
    "cs",
    "swift",
    "scala",
    "yaml",
    "yml",
    "json",
    "toml",
    "ini",
    "cfg",
    "conf",
    "xml",
    "html",
    "css",
    "md",
    "txt",
    "log",
    "lock",
    "sh",
    "ps1",
    "bat",
    "gradle",
    "properties",
    "env",
    "sql",
    "proto",
];

const MAILBOX_CONTEXT: &[&str] = &["contact", "owner", "email", "mail", "for"];

fn mailbox_context_before(text: &str) -> bool {
    text.split_whitespace().next_back().is_some_and(|word| {
        MAILBOX_CONTEXT
            .iter()
            .any(|context| word.trim_end_matches(':').eq_ignore_ascii_case(context))
    })
}

fn spoken_mailbox_start(text: &str, caps: &regex::Captures<'_>) -> Option<usize> {
    let found = caps.get(0)?;
    let local = caps.name("local")?;
    let domain = caps.name("domain")?;
    let spelled = domain.as_str().to_ascii_lowercase().contains(" dot ");
    let tail = &text[found.end()..];
    if tail.starts_with(':') && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    // A qualified JVM exception followed by a qualified method call is a
    // frame even in the flattened diagnostic scan. Ordinary mailbox locals
    // followed by parenthetical prose do not satisfy this frame shape.
    if tail.starts_with('(')
        && !mailbox_context_before(&text[..local.start()])
        && domain.as_str().matches('.').count() >= 3
        && local.as_str().contains('.')
        && local
            .as_str()
            .rsplit('.')
            .next()
            .is_some_and(|name| name.ends_with("Exception") || name.ends_with("Error"))
    {
        return None;
    }
    let tld = domain
        .as_str()
        .rsplit(['.', '．', '。', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if SOURCE_EXTENSIONS.contains(&tld.as_str()) {
        return None;
    }
    // The regex can capture context plus a two-word mailbox (e.g. "Contact
    // robin qe8"). Try the longest valid suffix first, then drop leading
    // grammar words. This preserves the prose while still removing the mail.
    // Spaces in this capture are ASCII by the regex, so these byte offsets
    // are valid UTF-8 boundaries even when a name contains Unicode letters.
    let local_text = local.as_str();
    let mut starts = vec![0];
    for (index, pair) in local_text.as_bytes().windows(2).enumerate() {
        if matches!(pair[0], b' ' | b'\t') && !matches!(pair[1], b' ' | b'\t') {
            starts.push(index + 1);
        }
    }
    starts.into_iter().find_map(|offset| {
        let candidate = &local_text[offset..];
        let words: Vec<_> = candidate.split_whitespace().collect();
        let first = words.first()?.to_ascii_lowercase();
        let last = words.last()?.to_ascii_lowercase();
        if SPOKEN_STOPWORDS.contains(&first.as_str()) || SPOKEN_STOPWORDS.contains(&last.as_str()) {
            return None;
        }
        let lead = text[..local.start() + offset]
            .split_whitespace()
            .next_back()
            .unwrap_or_default()
            .trim_end_matches(':')
            .to_ascii_lowercase();
        let lower_candidate = candidate.to_ascii_lowercase();
        let model_or_status = [
            "gpt", "claude", "gemini", "llama", "qwen", "mistral", "http", "error", "status",
        ]
        .iter()
        .any(|prefix| lower_candidate.starts_with(prefix))
            && candidate.chars().any(|c| c.is_ascii_digit());
        let diagnostic_identifier = model_or_status
            // A diagnostic identifier between a qualified JVM exception
            // header and a qualified method frame is not a mailbox local.
            || (lead.contains('.')
                && (lead.ends_with("exception") || lead.ends_with("error"))
                && words.len() == 1
                && !candidate.contains(['.', '+', '_', '-'])
                && tail.starts_with('(')
                && domain.as_str().matches('.').count() >= 3)
            || matches!(
                lead.as_str(),
                "model" | "models" | "version" | "release" | "http" | "status" | "code"
            )
            || candidate.bytes().all(|b| b.is_ascii_digit())
            || candidate.bytes().next().is_some_and(|b| b.is_ascii_digit())
            || version_atom(candidate)
            || lower_candidate.starts_with('v') && candidate.contains('.')
            || candidate
                .split('-')
                .skip(1)
                .any(|part| part.bytes().next().is_some_and(|b| b.is_ascii_digit()));
        let mailbox_context = mailbox_context_before(&text[..local.start() + offset]);
        let name_with_code = words.len() > 1
            && mailbox_context
            && !URL_WORDS.contains(first.as_str())
            && candidate.chars().any(|c| c.is_ascii_digit());
        let strong_local = (words.len() == 1 && candidate.contains(['.', '+', '_', '-']))
            || (words.len() == 1 && candidate.chars().any(|c| c.is_ascii_digit()))
            || name_with_code;
        let personal_name = words.len() >= 2
            && words
                .iter()
                .all(|word| word.chars().all(char::is_alphabetic))
            && (words
                .iter()
                .all(|word| word.chars().next().is_some_and(char::is_uppercase))
                && !URL_WORDS.contains(last.as_str())
                || (mailbox_context || spelled) && !URL_WORDS.contains(first.as_str()));
        let single_spelled = spelled
            && words.len() == 1
            && (mailbox_context
                || (candidate.chars().all(char::is_uppercase)
                    && !URL_WORDS.contains(lower_candidate.as_str()))
                || (candidate.bytes().all(|b| b.is_ascii_alphabetic())
                    && !URL_WORDS.contains(lower_candidate.as_str())));
        let local_evidence =
            !diagnostic_identifier && (strong_local || personal_name || single_spelled);
        local_evidence.then_some(local.start() + offset)
    })
}

fn replace_spoken_matches(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for caps in SPOKEN_EMAIL.captures_iter(text) {
        let Some(found) = caps.get(0) else {
            continue;
        };
        let Some(start) = spoken_mailbox_start(text, &caps) else {
            continue;
        };
        output.push_str(&text[last..start]);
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
    replace_spoken_matches(&symbolic)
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

/// A request key is a quoted or JS identifier key immediately followed by a
/// colon or assignment operator. Inspect keys at every nesting level, never values such as
/// Pydantic's `loc` tuple.
fn contains_request_key(span: &str) -> bool {
    // Some providers quote their rendered JSON a second time. Unescape just
    // the quotes for this key scan; the original span is retained or omitted.
    let mut scan = span.to_owned();
    for _ in 0..4 {
        let next = scan.replace("\\\"", "\"");
        if next == scan {
            break;
        }
        scan = next;
    }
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
        if chars.peek().is_some_and(|(_, c)| *c == ':' || *c == '=') && request_key(&value) {
            return true;
        }
    }
    // JS/Node util.inspect prints object keys without quotes. Only accept an
    // identifier after an object delimiter, so prose and values cannot become
    // request keys merely because they contain a colon.
    let mut after_delimiter = false;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in scan.char_indices() {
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
        if matches!(ch, '{' | '[' | '(' | ',') || ch.is_whitespace() {
            after_delimiter = true;
            continue;
        }
        // Ruby symbol keys use `:content => value`.
        if ch == ':' && after_delimiter {
            continue;
        }
        if !after_delimiter {
            continue;
        }
        after_delimiter = false;
        let tail = &scan[index..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(tail.len());
        let key = &tail[..end];
        if !key.is_empty()
            && (tail[end..].trim_start().starts_with(':')
                || tail[end..].trim_start().starts_with('='))
            && request_key(key)
        {
            return true;
        }
    }
    false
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
            let provider_error = ERROR_OBJECT_KEY.is_match(span)
                && (span.contains("\"message\"") || span.contains("'message'"));
            if contains_request_key(span)
                || (span.chars().count() >= LARGE_STRUCTURE_CHARS
                    && !short_identifier_list(span)
                    && !provider_error)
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

#[allow(clippy::expect_used)]
static REQUEST_REPR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\(").expect("request repr"));

fn omit_request_repr(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for found in REQUEST_REPR.find_iter(text) {
        if found.start() < cursor {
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
        let preceding = text[..open].trim_end();
        let error_message =
            ERROR_OBJECT_KEY.is_match(text) && MESSAGE_VALUE_KEY.is_match(preceding);
        if body[..close].chars().count() >= LONG_QUOTED_CHARS && !error_message {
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
    omit_long_quoted_values(&omit_request_repr(&omit_json_spans(text)), false)
}

/// The personal-data pass of the owner-local boundary: omits echoed request
/// data, then redacts email addresses. The caller neutralizes invisible text
/// before running any secret or personal-data scanner.
pub(crate) fn redact_local_personal_data(text: &str) -> String {
    redact_email_addresses(&omit_structured_echo(text))
}
