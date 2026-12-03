//! Cause signatures exclude span coordinates, never repair text. Unknown JSON
//! fields remain in the signature so new rustc metadata cannot broaden a group.

use crate::rust_compact::{annotation, decode_field, fields, header_atom, literal};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Level {
    Error,
    Warning,
}

pub(crate) struct Diagnostic {
    pub level: Level,
    pub text: String,
    pub signature: Option<String>,
    // Structured diagnostics carry an authoritative span pointer, including
    // an explicit no-span marker. Only human output falls back to text scans.
    pub primary_location: Option<String>,
    pub occurrences: usize,
    pub warning_locations: Vec<WarningLocation>,
}

pub(crate) struct WarningLocation {
    pub text: String,
    pub occurrences: usize,
}

pub(crate) fn cargo_diagnostic(line: &str) -> Option<Diagnostic> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let event = diagnostic_event(line)?;
    let message = compiler_message(&event)?;
    let level = match message.get("level")?.as_str()? {
        "error" | "error: internal compiler error" => Level::Error,
        "warning" => Level::Warning,
        _ => return None,
    };
    message.get("message")?.as_str()?;
    message.get("spans")?.as_array()?;
    message.get("children")?.as_array()?;
    // Spanless totals are control records, just as in human output. A macro
    // emitting the same words has a real span and remains a diagnostic.
    let metadata = crate::rust_diagnostic_numbers::signature(line, &event)?;
    let ambiguous = matches!(
        &metadata,
        crate::rust_diagnostic_numbers::Signature::Ambiguous
    );
    if !ambiguous && is_total(message) {
        return None;
    }
    let signature = match metadata {
        crate::rust_diagnostic_numbers::Signature::Exact(numbers) => {
            let mut signature = message.clone();
            normalize_message(&mut signature);
            canonicalize_objects(&mut signature);
            format!("json:{signature};numbers:{numbers}")
        }
        // Preserve the entire ambiguous record as its identity. Never
        // infer equivalence from the parser's last-member view.
        crate::rust_diagnostic_numbers::Signature::Ambiguous => {
            format!("json-ambiguous:{line}")
        }
    };
    // Render from the structured fields even when rustc supplies `rendered`:
    // it can omit expansion/child spans, and must not become the cause key.
    let mut text = Vec::new();
    let mut locations = Vec::new();
    render_message(message, 0, &mut text, &mut locations);
    let primary_location = locations
        .iter()
        .find(|location| location.is_primary)
        .or_else(|| locations.first())
        .map_or_else(
            || annotation("[no source span]"),
            |location| location.text.clone(),
        );
    if let Some(package) = event.get("package_id").and_then(Value::as_str) {
        text.push(literal(&format!("  = crate: {package}")));
    }
    if let Some(target) = event
        .get("target")
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
    {
        text.push(literal(&format!("  = target: {target}")));
    }
    if ambiguous {
        // Keep a usable header and structured source pointer even when
        // a giant raw record must be excerpted into the capture.
        text.push(annotation(
            "[duplicate JSON metadata; raw diagnostic follows]",
        ));
        text.push(literal(line));
    }
    Some(Diagnostic {
        level,
        text: text.join("\n"),
        signature: Some(signature),
        primary_location: Some(primary_location),
        occurrences: 1,
        warning_locations: Vec::new(),
    })
}

pub(crate) fn has_ambiguous_json(input: &str) -> bool {
    input.lines().any(|line| {
        let Some(event) = diagnostic_event(line) else {
            return false;
        };
        compiler_message(&event).is_some()
            && matches!(
                crate::rust_diagnostic_numbers::signature(line, &event),
                Some(crate::rust_diagnostic_numbers::Signature::Ambiguous)
            )
    })
}

// The capture has already been redacted, but JSON escapes can hide a
// known token shape until decoding. Classify each decoded string before it
// can enter a cause key or a displayed field. Keep non-secret control text
// literal: stripping it unconditionally would broaden the cause key.
fn diagnostic_event(line: &str) -> Option<Value> {
    let mut event = serde_json::from_str(line).ok()?;
    redact_json_strings(&mut event);
    Some(event)
}

fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            let plain = crate::shell::strip_ansi(text);
            let redacted = crate::redact_output_text(&plain);
            if redacted != plain {
                *text = redacted;
            } else if plain != *text {
                // A control's hidden payload can itself contain a secret.
                // Check it too, while keeping benign encoded controls exact.
                let redacted = crate::redact_output_text(text);
                if redacted != *text {
                    *text = redacted;
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact_json_strings),
        Value::Object(values) => values.values_mut().for_each(redact_json_strings),
        _ => {}
    }
}

// Object order is not diagnostic metadata, even if another workspace
// dependency enables serde_json's preserve_order feature.
fn canonicalize_objects(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.sort_keys();
            object.values_mut().for_each(canonicalize_objects);
        }
        Value::Array(array) => array.iter_mut().for_each(canonicalize_objects),
        _ => {}
    }
}

fn compiler_message(event: &Value) -> Option<&Value> {
    let message = if event.get("reason").and_then(Value::as_str) == Some("compiler-message") {
        event.get("message")
    } else if event.get("$message_type").and_then(Value::as_str) == Some("diagnostic") {
        Some(event)
    } else {
        None
    }?;
    valid_message(message).then_some(message)
}

// Treat malformed protocol-shaped records as unknown output. In particular,
// stripping fields from an invalid span can otherwise hide its only location
// or round non-coordinate numeric metadata into a false cause match.
fn valid_message(message: &Value) -> bool {
    message.get("message").and_then(Value::as_str).is_some()
        && message.get("level").and_then(Value::as_str).is_some()
        && message.get("code").is_none_or(|code| {
            code.is_null()
                || (code.get("code").and_then(Value::as_str).is_some()
                    && code
                        .get("explanation")
                        .is_none_or(|v| v.is_null() || v.is_string()))
        })
        && message
            .get("rendered")
            .is_none_or(|v| v.is_null() || v.is_string())
        && message
            .get("spans")
            .and_then(Value::as_array)
            .is_some_and(|spans| spans.iter().all(valid_span))
        && message
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(|children| children.iter().all(valid_message))
}

fn valid_span(span: &Value) -> bool {
    span.get("file_name").and_then(Value::as_str).is_some()
        && [
            "byte_start",
            "byte_end",
            "line_start",
            "line_end",
            "column_start",
            "column_end",
        ]
        .iter()
        .all(|key| span.get(*key).and_then(Value::as_u64).is_some())
        && span.get("is_primary").and_then(Value::as_bool).is_some()
        && ["label", "suggested_replacement", "suggestion_applicability"]
            .iter()
            .all(|key| span.get(*key).is_none_or(|v| v.is_null() || v.is_string()))
        && span
            .get("text")
            .and_then(Value::as_array)
            .is_some_and(|lines| {
                lines.iter().all(|line| {
                    line.get("text").and_then(Value::as_str).is_some()
                        && ["highlight_start", "highlight_end"]
                            .iter()
                            .all(|key| line.get(*key).and_then(Value::as_u64).is_some())
                })
            })
        && span.get("expansion").is_none_or(|expansion| {
            expansion.is_null()
                || (expansion
                    .get("macro_decl_name")
                    .and_then(Value::as_str)
                    .is_some()
                    && expansion.get("span").is_some_and(valid_span)
                    && expansion
                        .get("def_site_span")
                        .is_none_or(|v| v.is_null() || valid_span(v)))
        })
}

fn is_total(message: &Value) -> bool {
    message.get("code").is_some_and(Value::is_null)
        && message
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && message
            .get("spans")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && message
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|text| match message.get("level").and_then(Value::as_str) {
                Some("error") => {
                    text.starts_with("aborting due to ") || text.starts_with("could not compile ")
                }
                Some("warning") => warning_total(text),
                _ => false,
            })
}

pub(crate) fn warning_total(text: &str) -> bool {
    let Some((count, rest)) = text.split_once(' ') else {
        return false;
    };
    !count.is_empty()
        && count.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(rest, "warning emitted" | "warnings emitted")
}

pub(crate) fn cargo_summary(line: &str) -> Option<String> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let event = diagnostic_event(line)?;
    let message = compiler_message(&event)?;
    is_total(message).then(|| {
        format!(
            "{}: {}",
            message["level"].as_str().unwrap_or_default(),
            message["message"].as_str().unwrap_or_default()
        )
    })
}

pub(crate) fn cargo_progress(line: &str) -> bool {
    if !line.trim_start().starts_with('{') {
        return false;
    }
    serde_json::from_str::<Value>(line)
        .ok()
        .is_some_and(|event| {
            matches!(
                event.get("reason").and_then(Value::as_str),
                Some("compiler-artifact" | "build-script-executed")
            )
        })
}

pub(crate) fn span_line(line: &str) -> bool {
    let Some(location) = line
        .trim_start()
        .strip_prefix("-->")
        .or_else(|| line.trim_start().strip_prefix(":::"))
    else {
        return false;
    };
    // rustc adds one separator space; any remaining whitespace belongs to
    // the filename (including names made entirely of spaces).
    let location = location.strip_prefix(' ').unwrap_or(location).trim_end();
    let mut parts = location.rsplitn(3, ':');
    matches!((parts.next(), parts.next(), parts.next()), (Some(column), Some(row), Some(file)) if !file.is_empty() && column.parse::<u64>().is_ok() && row.parse::<u64>().is_ok())
}

pub(crate) fn source_gutter_line(line: &str) -> bool {
    let trimmed = line
        .strip_suffix('\r')
        .unwrap_or(line)
        .trim_start_matches(' ');
    trimmed.starts_with('|')
        || trimmed == "..."
        || line.split_once('|').is_some_and(|(number, _)| {
            let number = number.trim_matches(' ');
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Human rendering only: which continuation rows of `lines` are text inside
/// a multiline message (`compile_error!`, `#[deprecated(note)]`, diagnostic
/// attribute notes) rather than source pointers. Two independent rustc layout
/// facts identify message text:
/// - rustc indents every continuation row of a message to the column where
///   the message began (`error: `, `note: `, `  = note: `). A source pointer
///   is indented only by the line-number gutter, so it ends the message;
/// - rustc writes one `-->` per annotated diagnostic or child, as its first
///   file; other files follow as `:::`. In a pointer run, possibly separated
///   by indented message gutters, rows before its last `-->` are message text.
///   A column-zero source row ends the run.
///
/// A wide line-number gutter may indent a real pointer to the message column.
/// Corroborate that pointer with a source row whose line number starts at
/// column zero and whose gutter aligns with the pointer. Message continuation
/// rows cannot supply that evidence: rustc indents all of them to the message
/// column, including literal arrows, bars and line numbers. JSON renderings
/// carry structured pointers and must not use this.
pub(crate) fn human_message_rows(lines: &[&str]) -> Vec<bool> {
    human_message_columns(lines)
        .into_iter()
        .map(|column| column.is_some())
        .collect()
}

// Keep the renderer's message column so cause keys can remove display padding
// while retaining every space the message itself contains. A pointer-run-only
// inference has no known display padding and uses column zero.
fn human_message_columns(lines: &[&str]) -> Vec<Option<usize>> {
    let rows: Vec<&str> = lines
        .iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let mut literal = vec![None; rows.len()];
    let mut message_column = None;
    for (n, line) in rows.iter().enumerate() {
        if message_column.is_some_and(|column| !line.is_empty() && indent(line) >= column) {
            literal[n] = message_column;
        } else if let Some(column) = message_start(line) {
            message_column = Some(column);
        } else {
            message_column = None;
        }
    }
    let mut primary_follows = false;
    let mut gutter_rows: Vec<usize> = Vec::new();
    for (n, line) in rows.iter().enumerate().rev() {
        if span_line(line) {
            literal[n] = literal[n].or(primary_follows.then_some(0));
            if primary_follows {
                for row in gutter_rows.drain(..) {
                    literal[row] = literal[row].or(Some(0));
                }
            }
            primary_follows |= line.trim_start().starts_with("-->");
        } else if primary_follows && line.starts_with(' ') && source_gutter_line(line) {
            gutter_rows.push(n);
        } else {
            primary_follows = false;
            gutter_rows.clear();
        }
    }
    let mut source_gutter = None;
    for (n, line) in rows.iter().enumerate().rev() {
        if let Some((number, _)) = line.split_once('|')
            && !number.trim_matches(' ').is_empty()
            && number.trim_matches(' ').bytes().all(|b| b.is_ascii_digit())
        {
            if line.starts_with(|c: char| c.is_ascii_digit()) {
                source_gutter = Some(number.len());
            } else if source_gutter == Some(number.len()) {
                // Earlier lines in a wide multiline excerpt can have padded
                // numbers. A column-zero source row below already owns this
                // gutter, so carry that evidence back to the real pointer.
                literal[n] = None;
            } else {
                source_gutter = None;
            }
        } else if line.trim_start_matches(' ').starts_with('|') {
            if source_gutter == Some(indent(line)) {
                literal[n] = None;
            } else {
                source_gutter = None;
            }
        } else if span_line(line) && source_gutter == Some(indent(line) + 1) {
            literal[n] = None;
            // Only secondary pointers can follow a primary within the same
            // annotated span. An earlier primary belongs to the message.
            if line.trim_start().starts_with("-->") {
                source_gutter = None;
            }
        } else {
            source_gutter = None;
        }
    }
    literal
}

// Column where a header's message text begins: `level[code]: ` at column 0,
// or a gutter note such as `   = note: `.
fn message_start(line: &str) -> Option<usize> {
    let (label, _) = line.split_once(": ")?;
    let column = label.len() + 2;
    let name = label.split_once('[').map_or(
        label,
        |(name, code)| {
            if code.ends_with(']') { name } else { "" }
        },
    );
    if matches!(
        name,
        "error" | "warning" | "note" | "help" | "suggestion" | "failure-note"
    ) {
        return Some(column);
    }
    let note = label.trim_start_matches(' ').strip_prefix("= ")?;
    (!note.is_empty() && note.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-'))
        .then_some(column)
}

fn normalize_message(message: &mut Value) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    object.remove("rendered");
    if object.get("$message_type").and_then(Value::as_str) == Some("diagnostic") {
        object.remove("$message_type");
    }
    if let Some(spans) = object.get_mut("spans").and_then(Value::as_array_mut) {
        for span in spans {
            normalize_span(span);
        }
    }
    if let Some(children) = object.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            normalize_message(child);
        }
    }
}

fn normalize_span(span: &mut Value) {
    let Some(object) = span.as_object_mut() else {
        return;
    };
    for coordinate in [
        "file_name",
        "byte_start",
        "byte_end",
        "line_start",
        "line_end",
        "column_start",
        "column_end",
    ] {
        object.remove(coordinate);
    }
    // The excerpt and its highlight columns are the content of this location,
    // not the cause: the cause is carried by the message, code, labels,
    // children and literal replacements. Unknown source-line fields stay.
    if let Some(lines) = object.get_mut("text").and_then(Value::as_array_mut) {
        for line in &mut *lines {
            if let Some(source) = line.as_object_mut() {
                for field in ["text", "highlight_start", "highlight_end"] {
                    source.remove(field);
                }
            }
        }
        // Empty source records carry only location content. Their number
        // must not distinguish single-line and multiline occurrences.
        lines.retain(source_has_metadata);
    }
    if let Some(expansion) = object.get_mut("expansion").and_then(Value::as_object_mut) {
        for field in ["span", "def_site_span"] {
            if let Some(span) = expansion.get_mut(field) {
                normalize_span(span);
            }
        }
    }
}

pub(crate) fn source_has_metadata(source: &Value) -> bool {
    source.as_object().is_some_and(|fields| {
        fields
            .keys()
            .any(|key| !matches!(key.as_str(), "text" | "highlight_start" | "highlight_end"))
    })
}

struct SpanLocation {
    is_primary: bool,
    text: String,
}

fn render_message(
    message: &Value,
    depth: usize,
    lines: &mut Vec<String>,
    locations: &mut Vec<SpanLocation>,
) {
    let padding = " ".repeat(depth);
    let level = message
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("note");
    let code = message
        .get("code")
        .and_then(|v| v.get("code"))
        .and_then(Value::as_str);
    let code = code
        .map(|code| format!("[{}]", header_atom(code)))
        .unwrap_or_default();
    let text = message
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    lines.push(literal(&format!(
        "{padding}{}{code}: {text}",
        header_atom(level)
    )));
    if let Some(spans) = message.get("spans").and_then(Value::as_array) {
        for span in spans {
            render_span(span, depth, lines, locations);
        }
    }
    if let Some(children) = message.get("children").and_then(Value::as_array) {
        for child in children {
            render_message(child, depth + 1, lines, locations);
        }
    }
}

fn render_span(
    span: &Value,
    depth: usize,
    lines: &mut Vec<String>,
    locations: &mut Vec<SpanLocation>,
) {
    let padding = " ".repeat(depth);
    if let (Some(file), Some(line), Some(column)) = (
        span.get("file_name").and_then(Value::as_str),
        span.get("line_start").and_then(Value::as_u64),
        span.get("column_start").and_then(Value::as_u64),
    ) {
        // A legal POSIX filename can contain a newline or terminal control.
        // Quote controls, empty names and edge whitespace so each complete
        // location stays distinguishable from the span line's layout padding.
        // A literal name beginning with a quote must also be escaped: otherwise
        // `""` as a filename would alias the quoted rendering of an empty name.
        let file = if file.is_empty()
            || file.starts_with('"')
            || file.chars().any(char::is_control)
            || file.trim() != file
        {
            Cow::Owned(format!("{file:?}"))
        } else {
            Cow::Borrowed(file)
        };
        let is_primary = span.get("is_primary").and_then(Value::as_bool) == Some(true);
        let marker = if is_primary { "-->" } else { ":::" };
        let text = literal(&format!("{padding} {marker} {file}:{line}:{column}"));
        locations.push(SpanLocation {
            is_primary,
            text: text.clone(),
        });
        lines.push(text);
    }
    if let Some(source) = span.get("text").and_then(Value::as_array) {
        for line in source {
            if let Some(text) = line.get("text").and_then(Value::as_str) {
                lines.push(literal(&format!("{padding}  | {text}")));
            }
        }
    }
    if let Some(label) = span.get("label").and_then(Value::as_str) {
        lines.push(literal(&format!("{padding}  = label: {label}")));
    }
    if let Some(replacement) = span.get("suggested_replacement").and_then(Value::as_str) {
        lines.push(literal(&format!("{padding}  = replacement: {replacement}")));
        if let Some(applicability) = span.get("suggestion_applicability").and_then(Value::as_str) {
            lines.push(literal(&format!(
                "{padding}  = applicability: {applicability}"
            )));
        }
    }
    if let Some(expansion) = span.get("expansion").filter(|v| !v.is_null()) {
        if let Some(name) = expansion.get("macro_decl_name").and_then(Value::as_str) {
            lines.push(literal(&format!(
                "{padding}  = note: in this macro invocation: {name}"
            )));
        }
        for field in ["span", "def_site_span"] {
            if let Some(span) = expansion.get(field).filter(|v| !v.is_null()) {
                render_span(span, depth, lines, locations);
            }
        }
    }
}

// Cause-key encoding only; compact display fields use rust_compact::literal.
fn human_literal(line: &str) -> String {
    format!("<literal>{line:?}")
}

/// Human cause signature. Span lines, gutter numbers, source excerpts and
/// caret padding/width describe a location, so they are removed outside
/// suggestions; span roles and label text stay. Below a column-0 `help:` or
/// `suggestion:` child the gutter is a proposed edit, so its text stays
/// literal (only the line number is removed): numbers or paths in repair text
/// are never guessed to be location-derived. The one exception is rustc's
/// inline edit, a patched source line underlined by `+`/`~` markers: its key
/// is the inserted or replacing text, as in JSON `suggested_replacement`.
fn human_signature(text: &str) -> Option<String> {
    let mut has_span = false;
    let mut signature = Vec::new();
    let mut labels = Vec::new();
    let mut annotation_roles = Vec::new();
    let mut annotation_row = 0;
    let mut in_gutter = false;
    let mut suggestion = false;
    let mut patched: Option<(&str, &str)> = None;
    let rows: Vec<_> = text.split('\n').collect();
    let message_columns = human_message_columns(&rows);
    let mut lines = rows.iter().copied().zip(message_columns).peekable();
    while let Some((line, message_column)) = lines.next() {
        let (body, cr) = match line.strip_suffix('\r') {
            Some(body) => (body, "\r"),
            None => (line, ""),
        };
        let trimmed = body.trim_start();
        if let Some(column) = message_column {
            // Every continuation row is literal message text. Remove only
            // rustc's display padding; user whitespace remains part of it.
            signature.push(human_literal(&line[column..]));
            continue;
        }
        if let Some((code, code_cr)) = patched.take() {
            if let Some(edit) = trimmed
                .strip_prefix('|')
                .and_then(|markers| inline_edit(code, markers))
            {
                signature.push(format!("<edit>{edit}{cr}"));
                continue;
            }
            signature.push(format!("<line>{code}{code_cr}"));
        }
        let numbered = trimmed
            .split_once(char::is_whitespace)
            .filter(|(number, rest)| {
                !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && (rest.trim_start().starts_with('|')
                        || (in_gutter && rest.trim_start().starts_with(['+', '-', '~'])))
            })
            .map(|(_, rest)| rest.trim_start());
        let gutter = numbered.is_some() || trimmed.starts_with('|') || trimmed == "...";
        let is_span = span_line(body);
        if !has_span && !is_span {
            // Before a source span, gutter-shaped rows belong to the literal
            // multiline message. Preserve them while carrying help/edit state
            // forward to any later, genuine suggestion span.
            if numbered.is_some() || trimmed.starts_with('|') {
                in_gutter = true;
            } else if !gutter {
                in_gutter = false;
                if !trimmed.starts_with("= ") && !body.starts_with(char::is_whitespace) {
                    suggestion = body.starts_with("help:") || body.starts_with("suggestion:");
                }
            }
            signature.push(human_literal(line));
            continue;
        }
        if !gutter || suggestion {
            flush_labels(&mut labels, &mut signature);
            annotation_roles.clear();
            annotation_row = 0;
        }
        if is_span {
            in_gutter = false;
            has_span = true;
            signature.push(format!("{}<span>{cr}", &trimmed[..3]));
        } else if let Some(rest) = numbered {
            in_gutter = true;
            annotation_roles.clear();
            annotation_row = 0;
            if suggestion && rest.starts_with('|') {
                patched = Some((rest, cr));
            } else if suggestion {
                signature.push(format!("<line>{rest}{cr}"));
            }
        } else if let Some(drawing) = trimmed.strip_prefix('|') {
            in_gutter = true;
            if suggestion {
                signature.push(format!("{trimmed}{cr}"));
            } else {
                let continues = lines
                    .peek()
                    .is_some_and(|(next, _)| next.trim_start().starts_with('|'));
                annotation_entries(
                    drawing,
                    cr,
                    annotation_row,
                    continues,
                    &mut annotation_roles,
                    &mut labels,
                );
                annotation_row += 1;
            }
        } else if trimmed == "..." {
            if suggestion {
                signature.push(format!("{trimmed}{cr}"));
            }
        } else if trimmed.starts_with("= ") {
            in_gutter = false;
            signature.push(format!("{trimmed}{cr}"));
        } else {
            in_gutter = false;
            if !body.starts_with(char::is_whitespace) {
                suggestion = body.starts_with("help:") || body.starts_with("suggestion:");
            }
            // Literal diagnostic lines must not impersonate the normalized
            // span, label, source-line or edit records above. Debug quoting
            // also keeps literal escape spellings distinct from each other.
            signature.push(human_literal(line));
        }
    }
    if let Some((code, cr)) = patched {
        signature.push(format!("<line>{code}{cr}"));
    }
    flush_labels(&mut labels, &mut signature);
    has_span.then(|| format!("human:{}", signature.join("\n")))
}

// `code` is `| <source>` and `markers` is the row below it after its `|`; both
// bars share a column, so markers align by character on ASCII, tab-free
// source. Anything else (Unicode display widths, tabs, deletions, a row with
// other characters) is not an inline edit and the caller keeps it literal.
fn inline_edit(code: &str, markers: &str) -> Option<String> {
    let code = code.strip_prefix('|')?;
    if !code.is_ascii() || code.contains('\t') || !markers.contains(['+', '~']) {
        return None;
    }
    if !markers.chars().all(|c| matches!(c, ' ' | '+' | '~')) || markers.len() > code.len() {
        return None;
    }
    let mut runs: Vec<(u8, String)> = Vec::new();
    for (index, marker) in markers.bytes().enumerate() {
        if marker == b' ' {
            continue;
        }
        let character = char::from(code.as_bytes()[index]);
        match runs.last_mut() {
            Some((kind, text)) if *kind == marker && markers.as_bytes()[index - 1] == marker => {
                text.push(character);
            }
            _ => runs.push((marker, character.to_string())),
        }
    }
    // Debug-quoted runs: a separator character inside inserted text can never
    // make one inserted string equal several runs.
    let runs: Vec<(char, String)> = runs
        .into_iter()
        .map(|(kind, text)| (char::from(kind), text))
        .collect();
    Some(format!("{runs:?}"))
}

// Annotation entries form an unordered set per excerpt, because rustc moves
// labels between rows depending on columns. Each entry is self-delimiting
// (a role tag or a Debug-quoted string), so no label text can collide with
// a separator or with another entry kind.
fn flush_labels(labels: &mut Vec<String>, signature: &mut Vec<String>) {
    if !labels.is_empty() {
        labels.sort();
        signature.push(format!("<labels>{}", labels.join(",")));
        labels.clear();
    }
}

fn drawing_character(c: char) -> bool {
    matches!(c, ' ' | '|' | '_' | '^' | '-' | '/' | '\\')
}

struct AnnotationPrefix {
    last_marker: Option<usize>,
    label_start: usize,
}

// Multiple pipes at known span starts continue those spans. Their spacing
// follows the source columns; drawing-only labels elsewhere remain literal.
fn connected_pipes(drawing: &str, roles: &[(Range<usize>, char)]) -> bool {
    let starts: HashSet<_> = roles.iter().map(|(columns, _)| columns.start).collect();
    let mut count = 0;
    for (column, character) in drawing.char_indices() {
        if character == '|' && starts.contains(&column) {
            count += 1;
        } else if character != ' ' {
            return false;
        }
    }
    count > 1
}

fn annotation_prefix(drawing: &str) -> AnnotationPrefix {
    let run = &drawing[..drawing.len() - drawing.trim_start_matches(drawing_character).len()];
    // A marker attached to a word is literal label text, not part of the
    // preceding span's drawing. Find the start of that token before looking
    // for the last span marker (e.g. `^^^^ ^^expected` keeps `^^expected`).
    let drawing_end = if run.len() == drawing.len() {
        run.len()
    } else {
        run.rfind(' ').map_or(0, |space| space + 1)
    };
    let last_marker = run[..drawing_end].rfind(['^', '-']);
    let label_start = if run.len() == drawing.len() {
        drawing.len()
    } else if let Some(marker) = last_marker {
        marker + 1
    } else {
        run.rfind(' ').map_or(0, |space| space + 1)
    };
    AnnotationPrefix {
        last_marker,
        label_start,
    }
}

pub(crate) fn primary_caret_row(line: &str) -> bool {
    let Some(drawing) = line.trim_start().strip_prefix('|') else {
        return false;
    };
    drawing[..annotation_prefix(drawing).label_start].contains('^')
}

// One annotation row below a source line (`drawing` follows the gutter `|`).
// The drawing is the leading run of ASCII spaces, markers (`^` primary, `-`
// secondary) and connectors (`|`, `_`, `/`, `\\`); caret widths, columns and
// padding are location content. The row contributes to the cause:
// - the role of each marker run (span structure: one span never equals two);
// - each literal drawn token without a marker, so drawing-only labels such
//   as `_` and `__` stay distinct. A lone `|` counts only
//   on a row with markers: elsewhere it is a connector whose rows depend on
//   column layout;
// - the label text with its role. rustc writes a label one space after the
//   row's last marker, so everything after that space (more spaces, drawing
//   characters) is literal label text. Without a marker on the row, the label
//   is drawn below a connector and takes the role of the marker in its column.
fn annotation_entries(
    drawing: &str,
    cr: &str,
    row: usize,
    continues: bool,
    roles: &mut Vec<(Range<usize>, char)>,
    entries: &mut Vec<String>,
) {
    let AnnotationPrefix {
        last_marker,
        label_start,
    } = annotation_prefix(drawing);
    let prefix = &drawing[..label_start];
    // Without a word to anchor the label, a suffix made entirely of drawing
    // characters can be either more spans or literal label text. Retain it
    // conservatively: its widths, order and whitespace must not erase a
    // different label. Only the first marker's width and one separator space
    // are unambiguously layout. Later rows start at the known span column;
    // their first marker may itself be a literal label. A single pipe before
    // another gutter row remains the renderer's continuation connector.
    if drawing.chars().all(drawing_character) {
        let suffix = if !roles.is_empty() {
            if continues && (drawing.trim() == "|" || connected_pipes(drawing, roles)) {
                ""
            } else {
                let column = roles
                    .iter()
                    .map(|(columns, _)| columns.start)
                    .min()
                    .unwrap_or(0);
                let start = match drawing.find(|c: char| c != ' ') {
                    Some(content) => column.min(content),
                    None if drawing.len() < column => 0,
                    None => column,
                };
                drawing.get(start..).unwrap_or_default()
            }
        } else if let Some(start) = drawing.find(['^', '-']) {
            let marker = char::from(drawing.as_bytes()[start]);
            let suffix = drawing[start..].trim_start_matches(marker);
            suffix.strip_prefix(' ').unwrap_or(suffix)
        } else {
            drawing
        };
        if !suffix.is_empty() {
            entries.push(format!("T{:?}", (row, suffix, cr)));
        }
    }
    let mut previous = None;
    for (column, marker) in prefix.char_indices() {
        if matches!(marker, '^' | '-') {
            if previous != Some(marker) {
                entries.push(format!("R{marker}"));
            }
            match roles.last_mut() {
                Some((columns, role)) if *role == marker && columns.end == column => {
                    columns.end = column + 1;
                }
                _ => roles.push((column..column + 1, marker)),
            }
        }
        previous = Some(marker);
    }
    for token in prefix.split(' ') {
        let connector_only = token.chars().all(|c| c == '|');
        if !token.is_empty()
            && !token.contains(['^', '-'])
            && (!connector_only || last_marker.is_some())
        {
            entries.push(format!("D{token:?}"));
        }
    }
    // Only a row with a non-drawing character has a label.
    let label = &drawing[label_start..];
    if label.is_empty() {
        return;
    }
    let (role, spaced, label) = match last_marker {
        Some(marker) => {
            let role = drawing[marker..].chars().next();
            match label.strip_prefix(' ') {
                Some(label) => (role, true, label),
                None => (role, false, label),
            }
        }
        None => (
            roles
                .iter()
                .rev()
                .find(|(columns, _)| columns.contains(&label_start))
                .map(|(_, role)| *role),
            true,
            label,
        ),
    };
    entries.push(format!("L{:?}", (role, spaced, format!("{label}{cr}"))));
}

pub(crate) struct Grouped {
    pub blocks: Vec<Diagnostic>,
    pub merged: usize,
    pub causes: usize,
}

pub(crate) fn group(blocks: Vec<Diagnostic>) -> Grouped {
    let mut groups: Vec<Vec<Diagnostic>> = Vec::new();
    let mut keys = HashMap::new();
    for mut block in blocks {
        let key = block
            .signature
            .clone()
            .or_else(|| human_signature(&block.text));
        if block.signature.is_none() {
            block.text = block
                .text
                .split('\n')
                .map(literal)
                .collect::<Vec<_>>()
                .join("\n");
        }
        let index = key.map(|key| *keys.entry((block.level, key)).or_insert(groups.len()));
        if let Some(index) = index.filter(|index| *index < groups.len()) {
            groups[index].push(block);
        } else {
            groups.push(vec![block]);
        }
    }
    let mut result = Grouped {
        blocks: Vec::new(),
        merged: 0,
        causes: 0,
    };
    for members in groups {
        let site_count = members.len();
        let count: usize = members.iter().map(|member| member.occurrences).sum();
        let mut members = members.into_iter();
        let Some(mut first) = members.next() else {
            continue;
        };
        if site_count > 1 {
            result.causes += 1;
            result.merged += site_count - 1;
            let original: HashSet<_> = fields(&first.text).into_iter().collect();
            let structured = first.signature.is_some();
            let mut sites = Vec::new();
            if first.level == Level::Warning {
                first.warning_locations.push(WarningLocation {
                    text: first
                        .primary_location
                        .clone()
                        .unwrap_or_else(|| primary_location(&first.text)),
                    occurrences: first.occurrences,
                });
            }
            for (site, member) in members.enumerate() {
                if first.level == Level::Warning {
                    first.warning_locations.push(WarningLocation {
                        text: member
                            .primary_location
                            .clone()
                            .unwrap_or_else(|| primary_location(&member.text)),
                        occurrences: member.occurrences,
                    });
                }
                sites.push(annotation(format!("[{}]", site + 2)));
                // Each site owns its complete excerpt, including shared
                // annotation rows. Only repeated cause prose is omitted.
                let member_fields = fields(&member.text);
                let rows: Vec<_> = member_fields.iter().map(String::as_str).collect();
                let message_rows = if structured {
                    vec![false; rows.len()]
                } else {
                    compact_message_rows(&rows)
                };
                for (line, message_row) in rows.iter().zip(message_rows).skip(1) {
                    if (!message_row && compact_source_row(line)) || !original.contains(*line) {
                        sites.push((*line).to_owned());
                    }
                }
            }
            first.text.push('\n');
            first.text.push_str(&annotation(format!(
                "[same cause: {count} diagnostics; additional locations]"
            )));
            first.text.push('\n');
            first.text.push_str(&sites.join("\n"));
            first.occurrences = count;
        } else {
            // Identical copies at one site keep the previous deduplicated
            // rendering. Their count is disclosed by the duplicate footer.
            first.occurrences = 1;
        }
        result.blocks.push(first);
    }
    result
}

/// Human fallback only; structured diagnostics carry `primary_location`.
/// Returns the row number in `text.lines()`, so a message row with the same
/// spelling as the source pointer is never mistaken for it.
pub(crate) fn primary_location_row(text: &str) -> Option<usize> {
    let rows: Vec<_> = text.lines().collect();
    let message_rows = compact_message_rows(&rows);
    let pointer = |primary: bool| {
        rows.iter()
            .zip(&message_rows)
            .position(|(line, message_row)| {
                !*message_row
                    && crate::rust_compact::decode_row(line).is_some_and(|raw| {
                        span_line(&raw) && (!primary || raw.trim_start().starts_with("-->"))
                    })
            })
    };
    pointer(true).or_else(|| pointer(false))
}

pub(crate) fn primary_location_line(text: &str) -> Option<&str> {
    primary_location_row(text).and_then(|row| text.lines().nth(row))
}

fn primary_location(text: &str) -> String {
    primary_location_line(text).map_or_else(|| annotation("[no source span]"), str::to_owned)
}

// Classification always examines compiler text, before its display gutter.
pub(crate) fn compact_message_rows(rows: &[&str]) -> Vec<bool> {
    let raw: Vec<_> = rows
        .iter()
        .map(|row| crate::rust_compact::decode_row(row).unwrap_or_default())
        .collect();
    let refs: Vec<_> = raw.iter().map(String::as_str).collect();
    human_message_rows(&refs)
}

fn compact_source_row(row: &str) -> bool {
    decode_field(row).is_some_and(|raw| span_line(&raw) || source_gutter_line(&raw))
}
