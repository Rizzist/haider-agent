//! Numbered prefix paging for explicit file reads. Redaction precedes paging,
//! so PEM state and secrets spanning the requested range are still recognized.

use crate::{CasSink, FsRead, ResultBounds, ToolResult};
use haider_protocol::tool::{BoundedResult, ToolResultStatus, ToolTruncation};
use std::ops::Range;
use std::path::Path;

#[cfg(test)]
pub(crate) async fn bounded_file_read<C: CasSink>(
    contents: String,
    operation: &FsRead,
    bounds: ResultBounds,
    cas: &mut C,
) -> ToolResult<BoundedResult> {
    bounded_file_read_with_coverage(contents, operation, &operation.path, bounds, cas)
        .await
        .map(|page| page.result)
}

/// One numbered page and what it presented.
pub(crate) struct FilePage {
    pub result: BoundedResult,
    /// The raw byte range `[start, end)` of the file the page presented. A
    /// redacted span counts as presented once its whole marker is on the
    /// page: redaction hides bytes, it does not page them.
    pub shown: Range<usize>,
}

pub(crate) async fn bounded_file_read_with_coverage<C: CasSink>(
    contents: String,
    operation: &FsRead,
    requested_path: &Path,
    bounds: ResultBounds,
    cas: &mut C,
) -> ToolResult<FilePage> {
    let redacted =
        crate::redact::ExplicitReadPaths::new(&operation.path).redact(&operation.path, &contents);
    // Keep the ordinary rendering authoritative. Only a file containing
    // replacements needs a position map for the shown range.
    let segments = if redacted.replacements == 0 {
        Vec::new()
    } else {
        let spans = crate::redact::explicit_read_redacted_spans(&operation.path, &contents);
        crate::read_coverage::presented_segments(&spans.spans)
    };
    let budget = bounds.max_preview_bytes;
    let offset = operation.offset.unwrap_or(1);
    let limit = operation.limit.unwrap_or(crate::FILE_PREVIEW_MAX_LINES);
    let column = operation.column.unwrap_or(1);
    let mut preview = String::new();
    let mut next = None;
    let mut selected_redaction = false;
    // Offsets into the redacted text of the first and one-past-last shown
    // byte; mapped back to raw offsets through `segments` below.
    let mut shown: Option<Range<usize>> = None;
    let mut line_start = 0usize;
    for (index, (line, original_line)) in redacted
        .text
        .split_inclusive('\n')
        .zip(contents.split_inclusive('\n'))
        .enumerate()
    {
        let redacted_line_start = line_start;
        if index < offset - 1 {
            line_start += line.len();
            continue;
        }
        let number = index + 1;
        if index - (offset - 1) >= limit {
            if operation.limit.is_none() {
                next = Some((number, 1));
            }
            break;
        }
        selected_redaction |= line != original_line;
        let start_column = if number == offset { column } else { 1 };
        let start = line
            .char_indices()
            .nth(start_column - 1)
            .map_or(line.len(), |(i, _)| i);
        let line = &line[start..];
        let label = format!("{number}: ");
        if preview.len().saturating_add(label.len()) > budget {
            next = Some((number, start_column));
            break;
        }
        let remaining = budget.saturating_sub(preview.len().saturating_add(label.len()));
        let end = line.floor_char_boundary(remaining.min(line.len()));
        // Never skip a line to fit a later one. The continuation stays on the
        // same character when the remaining budget cannot hold a UTF-8 scalar.
        if end == 0 && !line.is_empty() {
            next = Some((number, start_column));
            break;
        }
        preview.push_str(&label);
        preview.push_str(&line[..end]);
        let first = redacted_line_start + start;
        shown = Some(shown.map_or(first, |range| range.start)..first + end);
        if end < line.len() {
            // Resume at the start of a split marker so the next page can
            // present it in full. An explicit column inside the marker
            // cannot earn credit for the part that it skipped.
            let resume = crate::read_coverage::split_marker(&segments, first + end)
                .map_or(first + end, |segment| segment.redacted.start);
            next = Some((
                number,
                1 + redacted.text[redacted_line_start..resume].chars().count(),
            ));
            break;
        }
        line_start += line.len() + start;
    }
    // An empty page (offset past the end, or no room) presents nothing at
    // the position where it would have started.
    let shown = shown.map_or_else(
        || {
            let at = crate::read_coverage::raw_offset(&segments, line_start);
            at..at
        },
        |range| {
            let start = crate::read_coverage::split_marker(&segments, range.start).map_or_else(
                || crate::read_coverage::raw_offset(&segments, range.start),
                |segment| segment.raw.end,
            );
            let end = crate::read_coverage::raw_offset(&segments, range.end);
            start..end.max(start)
        },
    );
    drop(segments);
    let paged = next.is_some();
    if let Some((offset, column)) = next {
        let limit = operation
            .limit
            .map(|limit| limit - (offset - operation.offset.unwrap_or(1)));
        // Continuation metadata is outside the content allowance. It names
        // the caller's spelling, while redaction above uses the resolved path.
        let hint = read_continuation_hint(requested_path, offset, column, limit);
        preview.push_str(&format!("\n[File preview truncated; {hint}]\n"));
    }
    let truncated = paged || selected_redaction;
    // A footer or content-addressed artifact of the original would let a
    // caller test guesses for a masked value, including one on another page.
    let safe_source = if redacted.replacements > 0 {
        redacted.text.as_bytes()
    } else {
        contents.as_bytes()
    };
    let truncation = truncated.then(|| ToolTruncation::from_bytes(safe_source, preview.len()));
    let artifact = if paged {
        Some(cas.put_owned(safe_source.to_vec()).await?)
    } else {
        None
    };
    let mut result = BoundedResult {
        preview,
        truncated,
        truncation: None,
        effects: Vec::new(),
        data: None,
        artifact,
        images: Vec::new(),
        cursor: None,
        status: ToolResultStatus::Completed,
        reason: None,
        presentation: None,
        orchestration: None,
    };
    if let Some(truncation) = truncation {
        result.declare_truncation(truncation);
    }
    Ok(FilePage { result, shown })
}

/// A remedy must never offer the redaction marker as an executable path.
pub(crate) fn read_continuation_hint(
    requested_path: &Path,
    offset: usize,
    column: usize,
    limit: Option<usize>,
) -> String {
    if crate::redact::model_path_masked(requested_path) {
        let limit = limit.map_or(String::new(), |limit| format!(", limit {limit}"));
        return format!(
            "continue with the same path you used, offset {offset}, column {column}{limit}"
        );
    }
    let mut args = serde_json::json!({
        "path": crate::redact::model_visible_path(requested_path),
        "offset": offset,
        "column": column,
    });
    if let Some(limit) = limit {
        args["limit"] = limit.into();
    }
    format!("continue with fs_read({args})")
}

#[cfg(test)]
#[path = "file_preview_tests.rs"]
mod tests;
