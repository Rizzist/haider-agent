//! Canonical scan text with byte provenance. Decoding is for detection only:
//! replacements are projected onto the original spelling, so benign escapes,
//! Unicode and layout remain diagnostic evidence.

use regex::Regex;
use similar::{Algorithm, DiffOp, capture_diff_slices};
use std::{ops::Range, sync::LazyLock};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

const DECODE_ROUNDS: usize = 8;

#[allow(clippy::expect_used)]
static ENCODED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:%[0-9a-fA-F]{2})+|(?:\\+x[0-9a-fA-F]{2})+|\\+u[0-9a-fA-F]{4}(?:\\+u[0-9a-fA-F]{4})?|\\["/\\nrt]|&#(?:[0-9]+|[xX][0-9a-fA-F]+);?|&[A-Za-z][A-Za-z0-9]+;"#)
        .expect("encoded scan text")
});

pub(crate) struct CanonicalText<'a> {
    original: &'a str,
    pub(crate) text: String,
    // Each canonical byte owns the whole source scalar/escape/grapheme.
    source: Vec<Range<usize>>,
    // Successful escape decoding, distinct from literal encoding markers and
    // Unicode normalization. Kept per byte alongside the source ranges.
    decoded: Vec<bool>,
    // Normalization must not create evidence for a readable-source exception.
    nfkc_changed: Vec<bool>,
}

impl<'a> CanonicalText<'a> {
    pub(crate) fn new(original: &'a str) -> Self {
        let mut view = Self {
            original,
            text: original.to_owned(),
            decoded: vec![false; original.len()],
            nfkc_changed: vec![false; original.len()],
            source: original
                .char_indices()
                .flat_map(|(start, ch)| {
                    std::iter::repeat_n(start..start + ch.len_utf8(), ch.len_utf8())
                })
                .collect(),
        };
        for _ in 0..DECODE_ROUNDS {
            let before = view.text.clone();
            let strings = quoted_ranges(&view.text);
            let edits = ENCODED
                .find_iter(&view.text)
                // A backslash can separate fields. Decoding the first
                // letter of a following label as a control (e.g. \token)
                // would hide that assignment from every subsequent scan.
                .filter(|found| {
                    !matches!(found.as_str(), r"\t" | r"\r" | r"\n")
                        || !super::local_redact::SCANNER_FIELD_PREFIX
                            .is_match(&view.text[found.start() + 1..])
                })
                .flat_map(|found| {
                    let strings = &strings;
                    decode_edits(found.as_str())
                        .into_iter()
                        .map(move |(range, value)| {
                            let start = range.start + found.start();
                            let string = strings
                                .get(strings.partition_point(|(range, _)| range.end <= start));
                            // A decoded quote inside an existing string is a
                            // value character, not a new grammar delimiter.
                            let value = if let Some((_, quote)) =
                                string.filter(|(range, _)| range.contains(&start))
                            {
                                value
                                    .chars()
                                    .flat_map(|ch| {
                                        if ch == *quote || ch == '\\' {
                                            vec!['\\', ch]
                                        } else {
                                            vec![ch]
                                        }
                                    })
                                    .collect()
                            } else {
                                value
                            };
                            (start..range.end + found.start(), value)
                        })
                })
                .collect::<Vec<_>>();
            view.replace(edits, true);
            let edits = view
                .text
                .grapheme_indices(true)
                .filter_map(|(start, value)| {
                    if value.is_ascii()
                        && value
                            .bytes()
                            .all(|byte| !byte.is_ascii_control() || matches!(byte, b'\n' | b'\t'))
                    {
                        return None;
                    }
                    let normalized: String = value
                        .nfkc()
                        .map(|ch| {
                            if ch.is_whitespace() && !matches!(ch, '\n' | '\t') {
                                ' '
                            } else {
                                ch
                            }
                        })
                        .collect();
                    let normalized = haider_protocol::error::neutralize_local_text(&normalized);
                    (normalized != value).then_some((start..start + value.len(), normalized))
                })
                .collect();
            view.replace(edits, false);
            if view.text == before {
                break;
            }
        }
        view
    }

    fn replace(&mut self, edits: Vec<(Range<usize>, String)>, decoding: bool) {
        if edits.is_empty() {
            return;
        }
        let mut text = String::with_capacity(self.text.len());
        let mut provenance = Vec::with_capacity(self.source.len());
        let mut decoded = Vec::with_capacity(self.decoded.len());
        let mut nfkc_changed = Vec::with_capacity(self.nfkc_changed.len());
        let mut cursor = 0;
        for (range, value) in edits {
            text.push_str(&self.text[cursor..range.start]);
            provenance.extend_from_slice(&self.source[cursor..range.start]);
            decoded.extend_from_slice(&self.decoded[cursor..range.start]);
            nfkc_changed.extend_from_slice(&self.nfkc_changed[cursor..range.start]);
            let changed = self.nfkc_changed[range.clone()].iter().any(|byte| *byte)
                || (!decoding
                    && !self.text[range.clone()]
                        .nfkc()
                        .eq(self.text[range.clone()].chars()));
            nfkc_changed.extend(std::iter::repeat_n(changed, value.len()));
            let source = self.source[range.start].start..self.source[range.end - 1].end;
            provenance.extend(std::iter::repeat_n(source, value.len()));
            let escaped = decoding || self.decoded[range.clone()].iter().all(|byte| *byte);
            decoded.extend(std::iter::repeat_n(escaped, value.len()));
            text.push_str(&value);
            cursor = range.end;
        }
        text.push_str(&self.text[cursor..]);
        provenance.extend_from_slice(&self.source[cursor..]);
        decoded.extend_from_slice(&self.decoded[cursor..]);
        nfkc_changed.extend_from_slice(&self.nfkc_changed[cursor..]);
        self.text = text;
        self.source = provenance;
        self.decoded = decoded;
        self.nfkc_changed = nfkc_changed;
    }

    /// Identifier segments whose decoded spelling changed under NFKC. Keep
    /// canonical offsets so URI protection and final projection stay exact.
    pub(crate) fn unstable_identifier_spans(&self) -> Vec<Range<usize>> {
        #[allow(clippy::expect_used)]
        static IDENTIFIERS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\p{XID_Continue}+").expect("Unicode identifier segments")
        });
        if !self.nfkc_changed.contains(&true) {
            return Vec::new();
        }
        IDENTIFIERS
            .find_iter(&self.text)
            .filter(|found| self.nfkc_changed[found.range()].iter().any(|byte| *byte))
            .map(|found| found.range())
            .collect()
    }

    /// Percent/C/HTML-encoded whitespace or quotes belong to the original
    /// URL token. Decoding them must not end URL sanitization prematurely and
    /// expose the rest of a capability as ordinary prose.
    pub(crate) fn original_token_end(&self, start: usize, end: usize) -> usize {
        let Some(source) = self.source.get(start) else {
            return end;
        };
        let tail = &self.original[source.start..];
        // A continuously encoded sentence has its own encoded word spacing.
        // Its decoded spaces delimit prose, rather than URI components. A
        // literal URL containing an encoded space has no such outer layer.
        // A route can adjoin another diagnostic atom: require the complete
        // prefix since the last word separator to share that encoded layer.
        // Percent encoders may leave URI-unreserved letters/digits literal.
        // Recognize that spelling only when the URI's structural delimiter is
        // itself encoded; a literal URI with an encoded space remains one
        // original token. Fully escaped URI starts require an escaped prefix.
        let delimiter = self.text[start..end]
            .find("://")
            .map(|offset| start + offset..start + offset + 3)
            .or_else(|| {
                self.text[start..end]
                    .find('/')
                    .map(|offset| start + offset..start + offset + 1)
            });
        let unreserved = !self.decoded[start]
            && delimiter.is_some_and(|range| self.decoded[range].iter().all(|byte| *byte));
        if (self.decoded[start] || unreserved)
            && self.text[..start]
                .char_indices()
                .rev()
                .find(|(_, ch)| ch.is_whitespace())
                .is_some_and(|(offset, _)| {
                    self.decoded[offset]
                        && self.text.as_bytes()[offset..start]
                            .iter()
                            .zip(&self.decoded[offset..start])
                            .all(|(byte, decoded)| {
                                *decoded
                                    || (unreserved
                                        && (byte.is_ascii_alphanumeric()
                                            || matches!(byte, b'-' | b'.' | b'_' | b'~')))
                            })
                })
        {
            return end;
        }
        let source_end = source.start
            + tail
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\''))
                .unwrap_or(tail.len());
        self.source
            .partition_point(|source| source.end <= source_end)
            .max(end)
    }

    /// Scanners replace spans with atomic markers. Diffing those markers as
    /// single tokens prevents marker letters from aligning with secret text.
    /// This adapter also handles several independent replacements in a URL.
    pub(crate) fn project(&self, scanned: &str, redacted: &str) -> String {
        if scanned == redacted {
            return self.original.to_owned();
        }
        if scanned == self.original {
            return redacted.to_owned();
        }
        let old = tokens(scanned);
        let new = tokens(redacted);
        let mut old_offsets = vec![0];
        for token in &old {
            old_offsets.push(old_offsets.last().copied().unwrap_or(0) + token.len());
        }
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        for op in capture_diff_slices(Algorithm::Patience, &old, &new) {
            if matches!(op, DiffOp::Equal { .. }) {
                continue;
            }
            let (old_range, new_range) = (op.old_range(), op.new_range());
            let start = old_offsets[old_range.start];
            let end = old_offsets[old_range.end];
            let source = if start < end {
                self.source[start].start..self.source[end - 1].end
            } else {
                let offset = self
                    .source
                    .get(start)
                    .map_or(self.original.len(), |r| r.start);
                offset..offset
            };
            let replacement = new[new_range].concat();
            if let Some((previous, value)) = edits.last_mut()
                && source.start <= previous.end
            {
                previous.end = previous.end.max(source.end);
                value.push_str(&replacement);
            } else {
                edits.push((source, replacement));
            }
        }
        let mut output = String::new();
        let mut cursor = 0;
        for (range, value) in edits {
            output.push_str(&self.original[cursor..range.start]);
            output.push_str(&value);
            cursor = range.end;
        }
        output.push_str(&self.original[cursor..]);
        output
    }
}

/// Keep lexical quoting while decoding the contents. Unclosed strings own
/// their remaining text, so a truncated credential still has one value span.
fn quoted_ranges(text: &str) -> Vec<(Range<usize>, char)> {
    let mut ranges = Vec::new();
    let mut open = None;
    let mut escaped = false;
    for (offset, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some((start, quote)) = open {
            if ch == quote {
                ranges.push((start..offset, quote));
                open = None;
            }
        } else if matches!(ch, '"' | '\'')
            && !(ch == '\''
                && text[..offset]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric))
        {
            open = Some((offset + ch.len_utf8(), ch));
        }
    }
    if let Some((start, quote)) = open {
        ranges.push((start..text.len(), quote));
    }
    ranges
}

fn tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let marker = [
            "[REDACTED",
            "[email redacted]",
            "[request data omitted]",
            "[long quoted value omitted]",
        ]
        .iter()
        .any(|prefix| rest.starts_with(prefix));
        let length = if marker {
            rest.find(']').map_or(1, |end| end + 1)
        } else {
            let slashes = rest.bytes().take_while(|byte| *byte == b'\\').count();
            if slashes > 0 && matches!(rest.as_bytes().get(slashes), Some(b'"' | b'\'')) {
                // An escaped inner quote cannot align with the closing quote
                // while projecting a whole credential replacement.
                slashes + 1
            } else {
                rest.chars().next().map_or(1, char::len_utf8)
            }
        };
        tokens.push(&text[cursor..cursor + length]);
        cursor += length;
    }
    tokens
}

/// Each decoded scalar owns only its own escape bytes. A whole UTF-8 escape
/// run may contain both a secret and useful prose; assigning its entire source
/// span to every scalar would remove unrelated diagnostics during projection.
fn decode_edits(value: &str) -> Vec<(Range<usize>, String)> {
    if value.starts_with('\\') {
        let mut compact = String::new();
        let mut source = Vec::new();
        let mut cursor = 0;
        while cursor < value.len() {
            let slashes = value[cursor..]
                .bytes()
                .take_while(|byte| *byte == b'\\')
                .count();
            let width = match value.as_bytes().get(cursor + slashes) {
                Some(b'x') => 3,
                Some(b'u') => 5,
                _ => break,
            };
            let end = cursor + slashes + width;
            if slashes == 0 || end > value.len() {
                break;
            }
            compact.push('\\');
            compact.push_str(&value[cursor + slashes..end]);
            source.extend(std::iter::repeat_n(cursor..end, width + 1));
            cursor = end;
        }
        if cursor == value.len() && compact != value {
            // Collapse additional JSON/C quoting layers while retaining every
            // original byte in the replacement's provenance, including UTF-8
            // byte runs and paired UTF-16 surrogates.
            return decode_edits(&compact)
                .into_iter()
                .map(|(range, decoded)| {
                    (
                        source[range.start].start..source[range.end - 1].end,
                        decoded,
                    )
                })
                .collect();
        }
    }
    if value.starts_with('%') || value.starts_with("\\x") {
        let width = if value.starts_with('%') { 3 } else { 4 };
        let Some(bytes) = value
            .as_bytes()
            .chunks_exact(width)
            .map(|part| {
                std::str::from_utf8(&part[width - 2..])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        let mut edits = Vec::new();
        let mut cursor = 0;
        while cursor < bytes.len() {
            let (valid_len, invalid_len) = match std::str::from_utf8(&bytes[cursor..]) {
                Ok(valid) => (valid.len(), 0),
                Err(error) => (
                    error.valid_up_to(),
                    error
                        .error_len()
                        .unwrap_or(bytes.len() - cursor - error.valid_up_to()),
                ),
            };
            if let Ok(valid) = std::str::from_utf8(&bytes[cursor..cursor + valid_len]) {
                edits.extend(valid.char_indices().map(|(start, ch)| {
                    (
                        (cursor + start) * width..(cursor + start + ch.len_utf8()) * width,
                        ch.to_string(),
                    )
                }));
            }
            cursor += valid_len + invalid_len;
        }
        return edits;
    }
    if value.starts_with("\\u") {
        let Some(units) = value
            .as_bytes()
            .chunks_exact(6)
            .map(|part| {
                std::str::from_utf8(&part[2..])
                    .ok()
                    .and_then(|hex| u16::from_str_radix(hex, 16).ok())
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        let mut edits = Vec::new();
        let mut cursor = 0;
        while cursor < units.len() {
            let pair = (0xd800..=0xdbff).contains(&units[cursor])
                && units
                    .get(cursor + 1)
                    .is_some_and(|unit| (0xdc00..=0xdfff).contains(unit));
            let count = if pair { 2 } else { 1 };
            if let Ok(decoded) = char::decode_utf16(units[cursor..cursor + count].iter().copied())
                .collect::<Result<String, _>>()
            {
                edits.push((cursor * 6..(cursor + count) * 6, decoded));
            }
            cursor += count;
        }
        return edits;
    }
    decode_entity_or_escape(value).map_or_else(Vec::new, |decoded| vec![(0..value.len(), decoded)])
}

fn decode_entity_or_escape(value: &str) -> Option<String> {
    if let Some(entity) = value.strip_prefix("&#") {
        let entity = entity.trim_end_matches(';');
        let number = if let Some(hex) = entity.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            entity.parse().ok()?
        };
        return char::from_u32(number).map(|ch| ch.to_string());
    }
    if value.starts_with('&') {
        let decoded = html_escape::decode_html_entities(value);
        return (decoded != value).then(|| decoded.into_owned());
    }
    match value {
        "\\n" => Some("\n".to_owned()),
        "\\r" => Some(" ".to_owned()),
        "\\t" => Some("\t".to_owned()),
        "\\\"" => Some("\"".to_owned()),
        "\\/" => Some("/".to_owned()),
        "\\\\" => Some("\\".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_and_replacements_keep_original_provenance() {
        let source = r#"cafe\u0301 %2540 \x40 &#64; \uD83D\uDE00 https:\/\/host.example\/path"#;
        let view = CanonicalText::new(source);
        assert_eq!(view.text, "café @ @ @ 😀 https://host.example/path");
        assert_eq!(view.project(&view.text, &view.text), source);
        let output = view
            .text
            .replace('@', "[email redacted]")
            .replace('😀', "[REDACTED]");
        assert_eq!(
            view.project(&view.text, &output),
            r#"cafe\u0301 [email redacted] [email redacted] [email redacted] [REDACTED] https:\/\/host.example\/path"#
        );
        for prefix in ["%", r"\x", r"\u00"] {
            let encode = |text: &str| {
                text.bytes()
                    .map(|byte| format!("{prefix}{byte:02x}"))
                    .collect::<String>()
            };
            let source = encode("Denied for synthetic-secret; retry.");
            let view = CanonicalText::new(&source);
            assert_eq!(view.text, "Denied for synthetic-secret; retry.");
            assert_eq!(
                view.project(
                    &view.text,
                    &view.text.replace("synthetic-secret", "[REDACTED]")
                ),
                format!("{}[REDACTED]{}", encode("Denied for "), encode("; retry."))
            );
            for join in ["", ".."] {
                let before = format!("Request pkg@1.0.0-alpha.beta!QvBlue7x{join}");
                let source = encode(&format!("{before}https://host.example/path failed."));
                let view = CanonicalText::new(&source);
                let start = before.len();
                let end = start + "https://host.example/path".len();
                assert_eq!(view.original_token_end(start, end), end);
            }
            // Literal word spacing and a literal intervening value do not
            // establish an outer encoded sentence. URI continuations remain
            // owned even when their internal whitespace decodes.
            for prefix in [
                "Denied ".to_owned(),
                format!("{}literal", encode("Denied ")),
                format!("{}%", encode("Denied ")),
                format!("{}&", encode("Denied ")),
                format!("{}％", encode("Denied ")),
            ] {
                let source = format!("{prefix}{}", encode("https://host.example/path QvBlue7x"));
                let view = CanonicalText::new(&source);
                let start = CanonicalText::new(&prefix).text.len();
                let end = start + "https://host.example/path".len();
                assert_eq!(view.original_token_end(start, end), view.text.len());
            }
        }
        for source in [
            "Denied%20\\%68%74%74%70%73%3A%2F%2Fhost.example%2Fpath%20QvBlue7x",
            "Denied%20https://host.example/path%20QvBlue7x",
        ] {
            let view = CanonicalText::new(source);
            let Some(start) = view.text.find("https://") else {
                panic!("decoded URI missing: {}", view.text);
            };
            let end = start + "https://host.example/path".len();
            assert_eq!(view.original_token_end(start, end), view.text.len());
        }
        for source in [
            "Request%20pkg%401.0.0-alpha.beta%21QvBlue7xhttps%3A%2F%2Fhost.example%2Fpath%20failed.",
            // A nested entity may own several original source ranges.
            "Denied&amp;#32;&amp;#104;ttps://host.example/path&amp;#32;failed.",
            // An extra C quoting layer is decoded along with the escape.
            r"Denied\u0020\\u0068ttps://host.example/path\u0020failed.",
        ] {
            let view = CanonicalText::new(source);
            let Some(start) = view.text.find("https://") else {
                panic!("decoded URI missing: {}", view.text);
            };
            let end = start + "https://host.example/path".len();
            assert_eq!(view.original_token_end(start, end), end, "{source}");
        }
        assert_eq!(CanonicalText::new("%FF%40").text, "%FF@");
        assert_eq!(CanonicalText::new(r"\uD800\u0040").text, r"\uD800@");
        assert_eq!(CanonicalText::new(r"\\xC3\\xA9").text, "é");
        assert_eq!(CanonicalText::new(r"\\uD83D\\uDE00").text, "😀");
        for at in [r"\\u0040", r"\\x40", r"\u005Cu0040", r"\x5Cx40"] {
            let source = format!(r#""robin{at}synthetic.example""#);
            assert_eq!(
                CanonicalText::new(&source).text,
                r#""robin@synthetic.example""#
            );
        }
        for escape in [r#"\""#, r"\u0022", r"\x22", "&quot;"] {
            let body = format!("abc{escape}Qr6Secret8");
            let source = format!(r#"Denied {{"password":"{body}"}}; retry."#);
            let view = CanonicalText::new(&source);
            let redacted = view.text.replace(r#"abc\"Qr6Secret8"#, "[REDACTED]");
            assert_eq!(
                view.project(&view.text, &redacted),
                source.replace(&body, "[REDACTED]")
            );
        }
    }

    #[test]
    fn partial_compatibility_graphemes_cannot_restore_removed_text() {
        let view = CanonicalText::new("safe ﬃ secret ﬁ end");
        let output = view
            .text
            .replace("ffi", "[REDACTED]")
            .replace("fi", "[REDACTED]");
        assert_eq!(
            view.project(&view.text, &output),
            "safe [REDACTED] secret [REDACTED] end"
        );
        let output = view.text.replace("ff", "[REDACTED]");
        assert!(!view.project(&view.text, &output).contains('ﬃ'));
    }

    #[test]
    fn malformed_encodings_are_bounded_and_preserved() {
        for source in [
            r"\uD800",
            r"\uGGGG",
            r"\xFF",
            "%FF%40",
            "&#99999999999999999;",
            "&unknown;",
            "%2525252525252525252540",
        ] {
            let view = CanonicalText::new(source);
            assert_eq!(view.project(&view.text, &view.text), source);
        }
    }
}
