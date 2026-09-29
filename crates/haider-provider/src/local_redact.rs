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
//!   omitted when a quoted or unquoted key names request content (or a Haider error-wire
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
    let local_at = r"(?P<local>(?:[\p{L}\p{N}]+[ \t]+){1,2}[\p{L}\p{N}]+|[\p{L}\p{N}._%+-]+)[ \t]+(?i:at)[ \t]+";
    let real_dot = format!(r"(?:{SPOKEN_LABEL}[.．。])+{SPOKEN_TLD}\b");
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
static BENIGN_URI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i:https?)://(?:[A-Za-z][A-Za-z0-9_-]{0,15}@)?(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}/[A-Za-z0-9._/-]+(?:@[A-Za-z0-9._-]+)?",
    )
    .expect("static benign URI pattern")
});

#[allow(clippy::expect_used)]
static BENIGN_STACK_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"node:internal/[A-Za-z0-9._/-]+(?::[0-9]+){0,2}")
        .expect("static Node internal stack path")
});

/// A URL component is word-like when its letter runs have ordinary English
/// bigrams, including when followed by a numeric ID. A short lowercase stem
/// with one trailing digit also covers documentation atoms such as `qadv7`
/// and wheel platform atoms such as `py3`. Longer numeric tails, alternating
/// digit/letter transitions, random mixed case and improbable short acronyms
/// are rejected; this intentionally errs toward the ordinary secret scanner.
/// File names, semantic version atoms and model names have explicit shapes.
fn word_like_component(value: &str) -> bool {
    if value.is_empty() || matches!(value, "." | "..") || value.len() > 80 {
        return false;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.len() <= 12;
    }
    if value.starts_with('v') && version_atom(&value[1..]) {
        return true;
    }
    if version_atom(value) {
        return true;
    }
    let (stem, extension) = value.rsplit_once('.').unwrap_or((value, ""));
    if !extension.is_empty() && !FILE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    {
        return false;
    }
    let parts: Vec<_> = stem.split(['-', '_']).collect();
    if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    // Model releases and wheel names deliberately combine version atoms with
    // ordinary words, e.g. Llama-3.1-8B-Instruct and requests-2.32.3.
    parts.iter().all(|part| {
        if part.bytes().all(|b| b.is_ascii_digit()) {
            return part.len() <= 12;
        }
        if version_atom(part) {
            return true;
        }
        let bytes = part.as_bytes();
        if bytes.iter().any(|b| !b.is_ascii_alphanumeric()) {
            return false;
        }
        let transitions = bytes
            .windows(2)
            .filter(|w| w[0].is_ascii_digit() != w[1].is_ascii_digit())
            .count();
        if transitions > 1
            || (transitions == 1
                && !bytes.last().is_some_and(u8::is_ascii_digit)
                && !bytes.first().is_some_and(u8::is_ascii_digit))
        {
            return false;
        }
        let letters: String = part.chars().filter(char::is_ascii_alphabetic).collect();
        let mixed_case = letters.chars().skip(1).any(char::is_uppercase)
            && !letters.chars().all(char::is_uppercase)
            && !letters.chars().next().is_some_and(char::is_uppercase);
        if mixed_case && !matches!(*part, "serviceAccounts") {
            return false;
        }
        if transitions == 1
            && bytes.last().is_some_and(u8::is_ascii_digit)
            && bytes.iter().filter(|b| b.is_ascii_digit()).count() > 4
        {
            return false;
        }
        plausible_letters(&letters)
            || (transitions == 1
                && bytes.last().is_some_and(u8::is_ascii_digit)
                && bytes.iter().filter(|b| b.is_ascii_digit()).count() == 1
                && (2..=4).contains(&letters.len())
                && letters.bytes().all(|b| b.is_ascii_lowercase())
                && letters.bytes().any(|b| b"aeiouy".contains(&b)))
    })
}

fn plausible_letters(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.len() == 1 {
        return true;
    }
    if lower.len() <= 3 {
        return [
            "api", "iam", "org", "git", "bot", "dev", "app", "docs", "com", "net", "www", "py",
            "js", "ts", "rs", "sh", "us", "en", "co", "io", "ai", "pdf", "whl", "xml", "sql", "md",
            "txt", "any", "key", "all", "new", "old", "get", "set", "pkg", "cjs", "mjs", "esm",
        ]
        .contains(&lower.as_str());
    }
    if !lower.bytes().any(|b| b"aeiouy".contains(&b)) {
        return false;
    }
    let common = [
        "th", "he", "in", "er", "an", "re", "on", "at", "en", "nd", "ti", "es", "or", "te", "of",
        "ed", "is", "it", "al", "ar", "st", "to", "nt", "ng", "se", "ha", "as", "ou", "io", "le",
        "ve", "co", "me", "de", "ro", "li", "ra", "ce", "la", "ri", "ma", "ic", "ne", "ea", "ll",
        "el", "lo", "ta", "ac", "do", "pa", "mo", "pl", "pu", "ge", "gu", "hu", "ub", "be", "ba",
        "po", "pe", "fo", "fi", "pr", "ct", "ke", "ey",
    ];
    let hits = lower
        .as_bytes()
        .windows(2)
        .filter(|pair| common.iter().any(|bigram| *pair == bigram.as_bytes()))
        .count();
    hits >= if lower.len() >= 7 { 2 } else { 1 }
}

const FILE_EXTENSIONS: &[&str] = &[
    "git", "whl", "pdf", "json", "yaml", "yml", "toml", "py", "js", "ts", "rs", "log", "md", "txt",
    "html", "css", "xml", "sh", "sql", "proto",
];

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

fn public_region(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "us-",
        "europe-",
        "asia-",
        "australia-",
        "me-",
        "africa-",
        "southamerica-",
        "northamerica-",
    ]
    .iter()
    .any(|prefix| lower.starts_with(*prefix))
        && lower.bytes().filter(u8::is_ascii_digit).count() == 1
        && lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn wheel_filename(value: &str) -> bool {
    let Some(stem) = value.strip_suffix(".whl") else {
        return false;
    };
    let fields: Vec<_> = stem.split('-').collect();
    fields.len() >= 5
        && version_atom(fields[1])
        && fields.last() == Some(&"any")
        && fields.iter().all(|field| !field.is_empty())
}

fn service_local(value: &str) -> bool {
    [
        "git",
        "deploy",
        "ci",
        "bot",
        "build",
        "runner",
        "automation",
    ]
    .iter()
    .any(|name| {
        value.eq_ignore_ascii_case(name)
            || value.to_ascii_lowercase().ends_with(*name)
                && value.bytes().filter(u8::is_ascii_digit).count() <= 1
                && value
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// A public URL or package artifact reference can look high-entropy as
/// one token even when every component is ordinary. Shield only URLs with a
/// plain host, positively word-like components, no password, port, query,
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
    if found.len() > 256 {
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
        !service_local(user) || personal_remote_address(&format!("{user}@{host}"))
    }) {
        return false;
    }
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    if !prefix.split('.').all(word_like_component) {
        return false;
    }
    let (path, revision) = path
        .rsplit_once('@')
        .map_or((path, None), |(path, revision)| (path, Some(revision)));
    let components: Vec<_> = path
        .split('/')
        .flat_map(|part| part.split('.'))
        .filter(|part| !part.is_empty())
        .collect();
    if !components.iter().all(|part| word_like_component(part))
        || components.iter().filter(|part| part.len() == 1).count() >= 3
        || revision.is_some_and(|r| !version_atom(r.trim_start_matches('v')))
    {
        return false;
    }
    // Judge the host and path together as well as each run of ambiguous
    // alphanumeric atoms. The shared scanner also flags long public URLs
    // composed of words, so an aggregate score needs corroboration from
    // mixed letter/digit atoms before it can veto that positive word proof.
    let atoms: Vec<_> = prefix
        .split('.')
        .chain(components.iter().copied())
        .collect();
    let joined: String = atoms.iter().copied().collect();
    let ambiguous: String = prefix
        .split('.')
        .chain(
            path.split('/')
                .filter(|segment| !wheel_filename(segment))
                .flat_map(|segment| segment.split('.')),
        )
        .filter(|part| {
            part.bytes().any(|b| b.is_ascii_digit())
                && !version_atom(part.trim_start_matches('v'))
                && !part.bytes().all(|b| b.is_ascii_digit())
                && !public_region(part)
        })
        .collect();
    let whole_flagged = haider_tools::redact_output_text(&joined) != joined;
    !whole_flagged || haider_tools::redact_output_text(&ambiguous) == ambiguous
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
    !path.is_empty() && path.split('/').all(word_like_component)
}

#[allow(clippy::expect_used)]
static URL_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i:https?)://(?P<user>[A-Za-z0-9_-]+)@").expect("URL userinfo"));
#[allow(clippy::expect_used)]
static URL_REVISION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i:\.git)@(?P<revision>[A-Za-z0-9._-]+)").expect("URL revision")
});

/// Small URL credentials can fall below the generic entropy scanner's token
/// floor. Scrub only non-service userinfo and non-version revisions that the
/// URL shield refused; ordinary service accounts and Git versions survive.
pub(crate) fn redact_url_atoms(text: &str) -> String {
    let user = URL_USERINFO.replace_all(text, |caps: &regex::Captures<'_>| {
        let value = caps.name("user").map_or("", |m| m.as_str());
        if service_local(value) {
            caps[0].to_owned()
        } else {
            caps[0].replace(value, "[REDACTED:high_entropy]")
        }
    });
    URL_REVISION
        .replace_all(&user, |caps: &regex::Captures<'_>| {
            let value = caps.name("revision").map_or("", |m| m.as_str());
            if version_atom(value.trim_start_matches('v')) || word_like_component(value) {
                caps[0].to_owned()
            } else {
                caps[0].replace(value, "[REDACTED:high_entropy]")
            }
        })
        .into_owned()
}

/// Hide narrowly validated public URI identifiers and Node stack paths from the generic entropy
/// scanner; a private-use sentinel cannot collide with input because the
/// shielding pass is disabled when either sentinel already appears in it.
pub(crate) fn shield_benign_uris(text: &str) -> (String, Vec<String>) {
    const OPEN: char = '\u{e000}';
    const CLOSE: char = '\u{e001}';
    if text.contains(OPEN) || text.contains(CLOSE) {
        return (text.to_owned(), Vec::new());
    }
    let mut spans = Vec::new();
    for found in BENIGN_URI.find_iter(text) {
        if !benign_uri(text, found.start(), found.end()) {
            continue;
        }
        spans.push((found.start(), found.end()));
    }
    for found in BENIGN_STACK_PATH.find_iter(text) {
        if benign_stack_path(text, found.start(), found.end()) {
            spans.push((found.start(), found.end()));
        }
    }
    spans.sort_unstable();
    let mut output = String::with_capacity(text.len());
    let mut values = Vec::new();
    let mut cursor = 0;
    for (start, end) in spans {
        if start < cursor {
            continue;
        }
        output.push_str(&text[cursor..start]);
        output.push(OPEN);
        output.push_str(&values.len().to_string());
        output.push(CLOSE);
        values.push(text[start..end].to_owned());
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
/// personal name may be two or three words; a single word needs a dot, plus,
/// digit, or an all-caps spelled-domain form to distinguish it from prose.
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

fn spoken_mailbox_start(text: &str, caps: &regex::Captures<'_>) -> Option<usize> {
    let found = caps.get(0)?;
    let local = caps.name("local")?;
    let domain = caps.name("domain")?;
    let spelled = domain.as_str().to_ascii_lowercase().contains(" dot ");
    let tail = &text[found.end()..];
    if tail.trim_start().starts_with('(')
        || tail.starts_with(':') && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        || tail.starts_with('.') && tail.contains('(')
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
        let local_evidence = candidate.contains(['.', '+'])
            || candidate.chars().any(|c| c.is_ascii_digit())
            || (words.len() >= 2
                && words
                    .iter()
                    .all(|word| word.chars().all(char::is_alphabetic)))
            || (spelled && candidate.chars().all(char::is_uppercase));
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
    let rest = rest.strip_prefix('\\').unwrap_or(rest);
    rest.starts_with(['"', '\'', '{', '['])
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
/// colon. Inspect keys at every nesting level, never values such as
/// Pydantic's `loc` tuple.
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
        if chars.peek().is_some_and(|(_, c)| *c == ':') && request_key(&value) {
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
        if ch == '{' || ch == ',' {
            after_delimiter = true;
            continue;
        }
        if !after_delimiter || ch.is_whitespace() {
            continue;
        }
        after_delimiter = false;
        let tail = &scan[index..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(tail.len());
        let key = &tail[..end];
        if !key.is_empty() && tail[end..].trim_start().starts_with(':') && request_key(key) {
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
