//! Read coverage: which bytes of a file the model has been presented, and
//! which mutations that coverage authorizes.
//!
//! `FileFreshness::shown_prefix_bytes` is the single durable representation:
//! `None` means the complete file (at `digest`) was presented or was written
//! whole by the session; `Some(n)` means only the contiguous raw-byte prefix
//! `[0, n)` was presented. The digest check always runs first and
//! independently; coverage only narrows what an up-to-date read may change.
//!
//! Rules (see `docs/read-on-refusal.md`):
//! - redaction is not paging: a redacted span counts as presented once its
//!   whole `[REDACTED:...]` marker is on a page, so a complete read of a file
//!   with redactions (a wholly redacted `.env` included) is complete coverage;
//! - in a file with redacted spans, edit anchors match visible text only; an
//!   anchor with no visible match, or whose match touches a span, is
//!   `AnchorInRedactedContent` (fixed text, no nearest candidate), and a
//!   wholly redacted file refuses every anchor. Every verdict depends only on
//!   what the model was shown, never on the redacted bytes;
//! - an `fs_edit` after a partial read may replace exactly one unique,
//!   non-`replace_all` anchor that lies wholly inside the prefix. A missing
//!   or ambiguous anchor gets the ordinary anchor diagnostic first;
//! - an existing-file `fs_write` requires complete coverage;
//! - reads of the same digest only ever extend coverage, and only when the
//!   new page starts inside the already-presented prefix; every freshness
//!   reduction keeps the maximum, so coverage never shrinks after a restart;
//! - an edit under partial coverage shifts the prefix by the anchor's length
//!   change and never grants the hidden tail.

use crate::redact::RawRedaction;
use crate::{FsEdit, PartialReadGap, PartialReadNeed, ToolError, ToolResult};
use haider_protocol::effect::FileFreshness;
use haider_protocol::tool::BoundedResult;
use std::ops::Range;
use std::path::Path;

/// JSON key under a refusal's `error` object that carries the current file
/// page attached by read-on-refusal. Written by the daemon, recognized by the
/// model projection so the page is not elided a second time.
pub const READ_ON_REFUSAL_CONTENT_KEY: &str = "current_content";

/// One redacted span in both coordinate systems: `raw` bytes of the file are
/// presented as the marker at `redacted` bytes of the rendering. A span may
/// be zero-length in raw bytes (an empty line inside a multi-line secret
/// still renders its marker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PresentedSegment {
    pub raw: Range<usize>,
    pub redacted: Range<usize>,
}

/// A page boundary strictly inside a replacement splits its marker.
pub(crate) fn split_marker(
    segments: &[PresentedSegment],
    offset: usize,
) -> Option<&PresentedSegment> {
    let index = segments.partition_point(|segment| segment.redacted.end <= offset);
    segments
        .get(index)
        .filter(|segment| segment.redacted.start < offset)
}

/// Places each (ordered, disjoint) redaction span in the rendering: every
/// earlier span shifts later offsets by its marker length minus its raw
/// length.
pub(crate) fn presented_segments(spans: &[RawRedaction]) -> Vec<PresentedSegment> {
    // Visible text between spans is identical in both coordinate systems.
    let mut raw_end = 0usize;
    let mut redacted_end = 0usize;
    spans
        .iter()
        .map(|span| {
            let start = redacted_end + span.raw.start.saturating_sub(raw_end);
            raw_end = span.raw.end;
            redacted_end = start + span.marker.len();
            PresentedSegment {
                raw: span.raw.clone(),
                redacted: start..redacted_end,
            }
        })
        .collect()
}

/// Maps an offset in redacted text back to raw bytes. An offset inside a
/// marker maps to the start of its span: a partly shown marker presents none
/// of the redacted bytes.
pub(crate) fn raw_offset(segments: &[PresentedSegment], redacted: usize) -> usize {
    let index = segments.partition_point(|segment| segment.redacted.start <= redacted);
    let Some(segment) = index.checked_sub(1).and_then(|index| segments.get(index)) else {
        return redacted;
    };
    if redacted < segment.redacted.end {
        segment.raw.start
    } else {
        segment.raw.end + (redacted - segment.redacted.end)
    }
}

/// Maps a raw offset to redacted text. An offset at the start of or inside a
/// span maps to the start of its marker, so a continuation page re-presents
/// the whole marker (a zero-length span's marker included).
fn redacted_offset(segments: &[PresentedSegment], raw: usize) -> usize {
    let index = segments.partition_point(|segment| segment.raw.start <= raw);
    let Some(segment) = index.checked_sub(1).and_then(|index| segments.get(index)) else {
        return raw;
    };
    if raw == segment.raw.start || raw < segment.raw.end {
        segment.redacted.start
    } else {
        segment.redacted.end + (raw - segment.raw.end)
    }
}

/// Coverage recorded for one `fs_read` of `len` bytes at `digest`. `shown`
/// is the raw range the page presented, or `None` for a presentation that
/// covers the whole file (a wholly redacted file). An earlier record of the
/// same digest is extended only when the new page joins it without a gap.
pub(crate) fn coverage_after_read(
    shown: Option<Range<usize>>,
    len: usize,
    previous: Option<&FileFreshness>,
    digest: &str,
    mutation_digest: Option<&str>,
) -> Option<usize> {
    let shown = shown?;
    let prior = previous
        // Edits journal the post-write digest. The next redacted page
        // journals a keyed digest, but still has the byte-exact file hash
        // for this comparison. Never carry coverage across a different file.
        .filter(|record| record.digest == digest || Some(record.digest.as_str()) == mutation_digest)
        .map_or(0, |record| record.shown_prefix_bytes.unwrap_or(len))
        .min(len);
    let covered = if shown.start <= prior {
        prior.max(shown.end.min(len))
    } else {
        prior
    };
    (covered < len).then_some(covered)
}

/// Combines two coverages recorded for the SAME digest: complete wins,
/// otherwise the longer prefix.
fn merge_same_digest_coverage(previous: Option<usize>, incoming: Option<usize>) -> Option<usize> {
    match (previous, incoming) {
        (None, _) | (_, None) => None,
        (Some(old), Some(new)) => Some(old.max(new)),
    }
}

/// The record to keep when `incoming` follows `previous` for one path: a new
/// digest replaces the record, the same digest keeps the maximum coverage.
/// Every freshness reduction (the broker journal and the daemon's durable
/// session state) uses this, so coverage never shrinks across a restart.
pub fn merge_file_freshness(
    previous: Option<&FileFreshness>,
    mut incoming: FileFreshness,
) -> FileFreshness {
    if let Some(previous) = previous
        && previous.digest == incoming.digest
    {
        incoming.shown_prefix_bytes =
            merge_same_digest_coverage(previous.shown_prefix_bytes, incoming.shown_prefix_bytes);
    }
    incoming
}

/// Whether `after` presents bytes that `before` did not: any shown byte of
/// a first record or a new digest, or a longer prefix of the same digest.
pub fn read_coverage_increased(
    before: Option<&FileFreshness>,
    after: Option<&FileFreshness>,
) -> bool {
    let Some(after) = after else {
        return false;
    };
    if after.shown_prefix_bytes == Some(0) {
        return false;
    }
    match before {
        Some(before) if before.digest == after.digest => {
            match (before.shown_prefix_bytes, after.shown_prefix_bytes) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(old), Some(new)) => new > old,
            }
        }
        _ => true,
    }
}

/// The read that follows a read-before-write refusal.
#[derive(Debug)]
pub enum RefusalRead {
    /// The page presents bytes the session had not been shown.
    Page(BoundedResult),
    /// No page is attached, for the typed reason given.
    Withheld(RefusalReadWithheld),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReadWithheld {
    /// The refusal is not a read-before-write refusal.
    NotApplicable,
    /// The session may not read the file without a prompt.
    NotPermitted,
    /// The read failed (binary, missing, unreadable).
    ReadFailed,
    /// The read presented nothing the session had not already been shown.
    NoNewContent,
}

impl RefusalReadWithheld {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::NotPermitted => "read_not_permitted",
            Self::ReadFailed => "read_failed",
            Self::NoNewContent => "no_new_content",
        }
    }
}

/// Called after the normal anchor diagnostics, before the first change.
/// Under partial coverage a multi-edit call never reaches a second anchor.
pub(crate) fn require_shown_anchor(
    operation: &FsEdit,
    text: &str,
    shown: Option<usize>,
    anchor: Option<usize>,
) -> ToolResult<()> {
    let Some(shown) = shown.filter(|n| *n < text.len()) else {
        return Ok(());
    };
    let need = match operation.edits.as_slice() {
        [edit] if !edit.replace_all => {
            if anchor.is_some_and(|at| at.saturating_add(edit.old.len()) <= shown) {
                return Ok(());
            }
            PartialReadNeed::AnchorBeyondShown
        }
        _ => PartialReadNeed::CompleteForMultiEdit,
    };
    Err(partial_read_error(&operation.path, text, shown, need))
}

/// An existing-file overwrite replaces every byte, so it needs complete
/// coverage. Called only after the digest check has passed.
pub(crate) fn require_complete_read_for_overwrite(
    path: &Path,
    source: &[u8],
    shown: Option<usize>,
) -> ToolResult<()> {
    let Some(shown) = shown.filter(|shown| *shown < source.len()) else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(source);
    Err(partial_read_error(
        path,
        &text,
        shown,
        PartialReadNeed::Overwrite,
    ))
}

/// Names the first unpresented position in `fs_read` coordinates, so the
/// refusal (and read-on-refusal) continues exactly where the prefix ends.
fn partial_read_error(path: &Path, text: &str, shown: usize, need: PartialReadNeed) -> ToolError {
    let redacted = crate::redact::ExplicitReadPaths::new(path).redact(path, text);
    let spans = crate::redact::explicit_read_redacted_spans(path, text).spans;
    let segments = presented_segments(&spans);
    let at = redacted_offset(&segments, shown.min(text.len())).min(redacted.text.len());
    let before = &redacted.text[..redacted.text.floor_char_boundary(at)];
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let redaction_free = spans.is_empty();
    ToolError::PartialRead(PartialReadGap {
        path: path.to_path_buf(),
        need,
        unread_from_line: before.matches('\n').count() + 1,
        unread_from_column: before[line_start..].chars().count() + 1,
        total_lines: redacted.text.split_inclusive('\n').count().max(1),
        shown_bytes: redaction_free.then_some(shown),
        total_bytes: redaction_free.then_some(text.len()),
    })
}

/// Coverage after an edit that `apply_edit_changes` admitted under partial
/// coverage: one anchor inside the prefix, so the prefix moves by the
/// anchor's length change.
pub(crate) fn coverage_after_edit(operation: &FsEdit, shown: Option<usize>) -> Option<usize> {
    shown.map(|shown| {
        operation
            .edits
            .first()
            .and_then(|edit| {
                shown
                    .checked_sub(edit.old.len())?
                    .checked_add(edit.new.len())
            })
            .unwrap_or(0)
    })
}

#[cfg(test)]
#[path = "read_coverage_tests.rs"]
mod tests;
