//! Personal-data redaction for owner-local provider prose (lane
//! 973-provider-error-detail-fixes, orchestrator ruling 2026-09-26 17:44).
//!
//! Unknown provider text is withheld from every shareable surface, but it is
//! still shown to the owner (TUI, CLI print, owner-UID watch stream) and kept
//! in the local journal. Two kinds of content are removed from that text even
//! there:
//!
//! - **Email addresses** ([`redact_email_addresses`]). Pattern:
//!   `local@domain.tld`, where the local part is RFC 5322 "atext" without
//!   the quoting and query characters (`' \` { } | / = ? &`, so surrounding
//!   quotes, URL paths and `key=value` labels stay intact) in dot-separated
//!   atoms, and the domain is one or
//!   more DNS labels followed by a top-level label that starts with a letter
//!   and has at least two characters. Unicode letters/digits are accepted in
//!   both parts (internationalised addresses). Cheap obfuscations are covered:
//!   fullwidth/small `@`, `%40`, `&#64;`/`&commat;`, `[at]`/`(at)`/`{at}`/`<at>`
//!   and `[dot]`-style separators, and the spelled-out `name at host dot tld`.
//!
//!   Not treated as email (no false positives): model/version ids such as
//!   `claude-fixture@20250514` (no dotted domain with an alphabetic top-level
//!   label), URL userinfo (`scheme://user@host`, preceded by `//`), scp/SSH
//!   targets (`git@github.com:org/repo`, a `:` directly followed by a
//!   non-space), and a target that directly follows an `ssh`/`scp`/`sftp`/
//!   `mosh`/`rsync` command word. An email-shaped token that is really an
//!   identifier (for example `` `gpt-x@corp.example` ``) is redacted: privacy
//!   wins over the rare identifier that looks like an address.
//!
//! - **Echoed request data** ([`omit_structured_echo`]). Every request Haider
//!   sends to a provider (Anthropic, OpenAI-compatible, Gemini, ACP JSON-RPC)
//!   is a JSON document, so a provider that echoes a request body, or part of
//!   one, emits a JSON object/array. Any `{` or `[` whose first non-space
//!   character opens a key/string (`"`, `'`, or an escaped `\"`) or a nested
//!   structure (`{`, `[`) starts an omitted span that runs to its matching
//!   bracket (strings and escapes respected) or, for a truncated echo, to the
//!   end of the text. Parameter paths (`messages[0]`), slot-like braces
//!   (`{model}`) and bracket tags (`[REDACTED]`) do not qualify. A single
//!   double-quoted value of 80 or more characters is also omitted, because a
//!   provider quoting a rejected field value may quote the user's prompt. The
//!   surrounding diagnostic prose is kept.

use regex::Regex;
use std::sync::LazyLock;

/// Replacement for an email address.
pub(crate) const EMAIL_REDACTED: &str = "[email redacted]";
/// Replacement for an echoed JSON object/array.
pub(crate) const JSON_OMITTED: &str = "[request data omitted]";
/// Replacement for a long quoted value.
pub(crate) const QUOTED_OMITTED: &str = "\"[long quoted value omitted]\"";
/// Double-quoted values at least this many characters long are omitted.
const LONG_QUOTED_CHARS: usize = 80;

const ATOM: &str = r"[\p{L}\p{N}!#$%*+^_~-]+";
const OPEN: &str = r"[\[({<]";
const CLOSE: &str = r"[\])}>]";
const LABEL: &str = r"[\p{L}\p{N}](?:[\p{L}\p{N}-]{0,61}[\p{L}\p{N}])?";
const TLD: &str = r"\p{L}[\p{L}\p{N}-]{0,61}[\p{L}\p{N}]";

fn dot_separator() -> String {
    format!(r"(?:\.|\s*{OPEN}\s*(?i:dot)\s*{CLOSE}\s*)")
}

#[allow(clippy::expect_used)]
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    let dot = dot_separator();
    let at = format!(r"(?:@|＠|﹫|%40|&#0*64;|&commat;|\s*{OPEN}\s*(?i:at)\s*{CLOSE}\s*)");
    let pattern = format!(r"{ATOM}(?:{dot}{ATOM})*{at}(?:{LABEL}{dot})+{TLD}");
    Regex::new(&pattern).expect("static email pattern")
});

#[allow(clippy::expect_used)]
static SPOKEN_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(
        r"[\p{{L}}\p{{N}}._%+-]+\s+(?i:at)\s+{LABEL}(?:\s+(?i:dot)\s+{LABEL})*\s+(?i:dot)\s+{TLD}\b"
    );
    Regex::new(&pattern).expect("static spoken email pattern")
});

const REMOTE_COMMANDS: &[&str] = &["ssh", "scp", "sftp", "mosh", "rsync"];

/// A match that is URL userinfo, an scp/SSH target, or a remote-shell
/// argument, not a mailbox.
fn remote_target(text: &str, start: usize, end: usize) -> bool {
    let before = &text[..start];
    if before.ends_with("//") {
        return true;
    }
    let mut after = text[end..].chars();
    if after.next() == Some(':') && after.next().is_some_and(|c| !c.is_whitespace()) {
        return true;
    }
    before
        .strip_suffix(|c: char| c.is_whitespace())
        .and_then(|rest| rest.split_whitespace().next_back())
        .is_some_and(|word| {
            REMOTE_COMMANDS
                .iter()
                .any(|command| word.eq_ignore_ascii_case(command))
        })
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

fn omit_json_spans(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find(['{', '[']) {
        let open = cursor + relative;
        if opens_structure(text, open) {
            output.push_str(&text[cursor..open]);
            output.push_str(JSON_OMITTED);
            cursor = structure_end(text, open);
        } else {
            output.push_str(&text[cursor..=open]);
            cursor = open + 1;
        }
    }
    output.push_str(&text[cursor..]);
    output
}

fn omit_long_quoted_values(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find('"') {
        let open = cursor + relative;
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
                (character == '"').then_some(offset)
            }
        });
        let Some(close) = close else {
            break;
        };
        let end = open + 1 + close + 1;
        output.push_str(&text[cursor..open]);
        if body[..close].chars().count() >= LONG_QUOTED_CHARS {
            output.push_str(QUOTED_OMITTED);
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
    omit_long_quoted_values(&omit_json_spans(text))
}

/// The personal-data pass of the owner-local boundary: neutralizes
/// control/invisible characters (so none can split a value past the
/// patterns), omits echoed request data, then redacts email addresses.
pub(crate) fn redact_local_personal_data(text: &str) -> String {
    let neutral = haider_protocol::error::neutralize_local_text(text);
    redact_email_addresses(&omit_structured_echo(&neutral))
}
