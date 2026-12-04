//! Compact compiler text has two disjoint row namespaces. A space opens a
//! literal field, `|` continues it, and generated rows occupy column zero.
//! One byte per row is enough (span rows reuse their layout padding).
//! Quoting whole fields would cost more and make
//! ordinary compiler messages harder to read. The capture itself stays raw.

/// The only constructor for literal fields in a compact compiler view.
/// Split on LF, not `lines()`: trailing empty rows and CR must round trip.
pub(crate) fn literal(value: &str) -> String {
    let mut result = String::with_capacity(value.len() + 1);
    result.push(' ');
    for ch in value.chars() {
        match ch {
            '\n' => result.push_str("\n|"),
            '\\' => result.push_str("\\\\"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            ch if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write;
                let _ = write!(result, "\\u{{{:x}}}", ch as u32);
            }
            ch => result.push(ch),
        }
    }
    result
}

/// The only constructor for generated rows. No literal can open this namespace.
pub(crate) fn annotation(value: impl AsRef<str>) -> String {
    let value = value.as_ref();
    assert!(!value.is_empty() && !value.starts_with([' ', '|']));
    assert!(!value.chars().any(char::is_control));
    value.to_owned()
}

/// Undo one literal row for the human-output classifiers. Generated rows have
/// no compiler text. A continuation is a field's data, never another field.
pub(crate) fn decode_row(row: &str) -> Option<String> {
    let row = row.strip_prefix([' ', '|'])?;
    let mut chars = row.chars();
    let mut result = String::with_capacity(row.len());
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => result.push('\\'),
            'r' => result.push('\r'),
            't' => result.push('\t'),
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut hex = String::new();
                loop {
                    let ch = chars.next()?;
                    if ch == '}' {
                        break;
                    }
                    hex.push(ch);
                }
                result.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            _ => return None,
        }
    }
    Some(result)
}

/// Metadata embedded in a header has its own delimiters. Quote unusual level
/// and code values before composing the field, so `level[code]: message` is
/// unambiguous even for accepted structured-interface fixtures.
pub(crate) fn header_atom(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':'))
    {
        value.to_owned()
    } else {
        serde_json::Value::String(value.to_owned()).to_string()
    }
}

/// Decode a whole field, including its literal continuations.
pub(crate) fn decode_field(field: &str) -> Option<String> {
    let mut rows = field.split('\n');
    let first = rows.next()?;
    if !first.starts_with(' ') {
        return None;
    }
    let mut result = decode_row(first)?;
    for row in rows {
        if !row.starts_with('|') {
            return None;
        }
        result.push('\n');
        result.push_str(&decode_row(row)?);
    }
    Some(result)
}

/// Complete fields are the unit of grouping, selection and shortening.
pub(crate) fn fields(text: &str) -> Vec<String> {
    let mut fields: Vec<String> = Vec::new();
    for row in text.split('\n') {
        if row.starts_with('|') {
            if let Some(field) = fields.last_mut() {
                field.push('\n');
                field.push_str(row);
            }
        } else {
            fields.push(row.to_owned());
        }
    }
    fields
}

#[cfg(test)]
#[path = "rust_compact_tests.rs"]
mod tests;
