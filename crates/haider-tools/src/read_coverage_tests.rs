#![allow(clippy::expect_used)]

use super::*;
use crate::filesystem::apply_edit_changes_with_coverage as apply_edit_changes;
use crate::redact::ExplicitReadPaths;
use crate::{CasSink, FsEditAnchorMismatch, FsRead, ResultBounds};
use async_trait::async_trait;
use haider_protocol::ids::ArtifactRef;
use std::path::PathBuf;

#[derive(Default)]
struct DiscardCas;

#[async_trait]
impl CasSink for DiscardCas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new(blake3::hash(bytes).to_hex().to_string()))
    }
    async fn put_file(&mut self, _path: &Path) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new("unused"))
    }
}

fn record(digest: &str, shown: Option<usize>) -> FileFreshness {
    FileFreshness {
        path: "file.txt".into(),
        digest: digest.into(),
        shown_prefix_bytes: shown,
    }
}

const SECRET_LINE: &str = "API_KEY=sk-liveEXAMPLEexample0123456789\n";

async fn page(text: &str, operation: FsRead, max_preview_bytes: usize) -> (String, Range<usize>) {
    let page = crate::file_preview::bounded_file_read_with_coverage(
        text.to_owned(),
        &operation,
        &operation.path,
        ResultBounds { max_preview_bytes },
        &mut DiscardCas,
    )
    .await
    .expect("page");
    (page.result.preview, page.shown)
}

#[test]
fn offsets_map_through_markers_without_crediting_a_partial_marker() {
    let text = format!("a\n{SECRET_LINE}z\n");
    let path = PathBuf::from("settings.conf");
    let redacted = ExplicitReadPaths::new(&path).redact(&path, &text);
    let spans = crate::redact::explicit_read_redacted_spans(&path, &text).spans;
    let segments = presented_segments(&spans);
    assert_eq!(segments.len(), 1, "{}", redacted.text);
    let segment = &segments[0];
    let marker = &redacted.text[segment.redacted.clone()];
    assert!(
        marker.starts_with("[REDACTED:") && marker.ends_with(']'),
        "{marker}"
    );
    assert!(text[segment.raw.clone()].starts_with("sk-live"));
    // Before, at and after the marker.
    assert_eq!(raw_offset(&segments, 2), 2);
    assert_eq!(
        raw_offset(&segments, segment.redacted.start + 1),
        segment.raw.start
    );
    assert_eq!(raw_offset(&segments, segment.redacted.end), segment.raw.end);
    assert_eq!(
        raw_offset(&segments, redacted.text.len()),
        text.len(),
        "the whole redacted text maps to the whole raw text"
    );
    assert_eq!(
        redacted_offset(&segments, segment.raw.start + 3),
        segment.redacted.start
    );
    assert_eq!(redacted_offset(&segments, text.len()), redacted.text.len());
}

#[tokio::test]
async fn a_complete_read_with_redactions_presents_every_raw_byte() {
    let text = format!("before\n{SECRET_LINE}after\n");
    let (preview, shown) = page(&text, FsRead::new("settings.conf"), 64 * 1024).await;
    assert!(!preview.contains("sk-live"), "{preview}");
    assert!(preview.contains("[REDACTED:"));
    assert_eq!(shown, 0..text.len());
    assert_eq!(
        coverage_after_read(Some(shown), text.len(), None, "d", None),
        None
    );
}

#[tokio::test]
async fn a_page_cut_before_a_newline_counts_only_the_bytes_shown() {
    let text = "aaaa\nbbbb\n";
    // "1: " plus four bytes fills the page; the LF is not shown.
    let (preview, shown) = page(text, FsRead::new("cut.txt"), 7).await;
    assert!(
        preview.starts_with("1: aaaa\n[File preview truncated"),
        "{preview}"
    );
    assert_eq!(shown, 0..4);
    assert_eq!(
        coverage_after_read(Some(shown), text.len(), None, "d", None),
        Some(4)
    );
}

#[tokio::test]
async fn a_page_cut_inside_a_marker_stops_before_the_span_and_the_next_page_joins() {
    let text = format!("x{SECRET_LINE}");
    let visible = "xAPI_KEY=";
    let marker_cut = format!("1: {visible}[REDACTED:").len();
    let (preview, shown) = page(&text, FsRead::new("settings.conf"), marker_cut).await;
    assert!(
        preview.starts_with(&format!("1: {visible}[REDACTED:\n")),
        "{preview}"
    );
    assert_eq!(
        shown,
        0..visible.len(),
        "a partly shown marker presents none of its span"
    );
    let prior = coverage_after_read(Some(shown), text.len(), None, "d", None);
    let previous = record("d", prior);
    let inside = FsRead::new("settings.conf")
        .with_column(Some(format!("{visible}[REDACTED:").chars().count() + 1));
    let (_, suffix) = page(&text, inside, 64 * 1024).await;
    assert_eq!(
        coverage_after_read(Some(suffix), text.len(), Some(&previous), "d", None),
        prior,
        "the suffix of a marker must not cover the whole span"
    );
    let column = visible.chars().count() + 1;
    assert!(
        preview.contains(&format!(r#""column":{column},"#)),
        "{preview}"
    );
    let continuation = FsRead::new("settings.conf")
        .with_line_range(Some(1), None)
        .with_column(Some(column));
    let (_, rest) = page(&text, continuation, 64 * 1024).await;
    assert_eq!(
        rest.start,
        visible.len(),
        "the continuation re-presents the marker"
    );
    assert_eq!(
        coverage_after_read(Some(rest), text.len(), Some(&previous), "d", None),
        None
    );
}

#[test]
fn presented_segments_locate_every_marker_of_the_read_rendering() {
    let path = PathBuf::from("mixed.txt");
    let pem = "-----BEGIN\x20PRIVATE KEY-----\r\nmaterial\r\n-----END PRIVATE KEY-----\n";
    for text in [
        format!("a\n{SECRET_LINE}z\n"),
        pem.to_owned(),
        "password=\"abc\\\nTAILSECRETVALUE9876\" after\n".to_owned(),
        // An empty interior line of a quoted value is a zero-length span
        // that still renders its marker.
        "password=\"first\n\nlast\" after\n".to_owned(),
        "plain text only\n".to_owned(),
    ] {
        let paths = ExplicitReadPaths::new(&path);
        let with_spans = paths.redact(&path, &text);
        let spans = crate::redact::explicit_read_redacted_spans(&path, &text).spans;
        assert_eq!(
            with_spans.text,
            crate::redact::render_raw_redactions(&text, &spans)
        );
        let segments = presented_segments(&spans);
        for (segment, span) in segments.iter().zip(&spans) {
            assert_eq!(&with_spans.text[segment.redacted.clone()], span.marker);
        }
        assert_eq!(raw_offset(&segments, with_spans.text.len()), text.len());
    }
}

#[test]
fn zero_length_spans_are_re_presented_and_never_skipped() {
    let path = PathBuf::from("mixed.txt");
    let text = "password=\"first\n\nlast\" after\n";
    let redacted = ExplicitReadPaths::new(&path).redact(&path, text);
    let spans = crate::redact::explicit_read_redacted_spans(&path, text).spans;
    let segments = presented_segments(&spans);
    let empty = segments
        .iter()
        .find(|segment| segment.raw.is_empty())
        .expect("zero-length span for the empty line");
    assert!(redacted.text[empty.redacted.clone()].starts_with("[REDACTED:"));
    // A continuation from that raw position starts at its marker.
    assert_eq!(
        redacted_offset(&segments, empty.raw.start),
        empty.redacted.start
    );
    // Showing the marker adds no raw bytes; stopping before it loses none.
    assert_eq!(raw_offset(&segments, empty.redacted.start), empty.raw.start);
    assert_eq!(raw_offset(&segments, empty.redacted.end), empty.raw.end);
}

#[tokio::test]
async fn a_complete_read_across_an_empty_redacted_line_is_complete_coverage() {
    let text = "password=\"first\n\nlast\" after\n";
    let (preview, shown) = page(text, FsRead::new("mixed.txt"), 64 * 1024).await;
    assert!(
        !preview.contains("first") && !preview.contains("last"),
        "{preview}"
    );
    assert_eq!(shown, 0..text.len());
    // Page by page (one line each) the prefix still joins up to the end.
    let mut previous: Option<FileFreshness> = None;
    for line in 1..=3 {
        let (_, shown) = page(
            text,
            FsRead::new("mixed.txt").with_line_range(Some(line), Some(1)),
            64 * 1024,
        )
        .await;
        let covered = coverage_after_read(Some(shown), text.len(), previous.as_ref(), "d", None);
        previous = Some(record("d", covered));
    }
    assert_eq!(previous.expect("record").shown_prefix_bytes, None);
}

#[test]
fn an_empty_wholly_redacted_file_refuses_like_a_non_empty_one() {
    let edit = FsEdit::new(".env", "A=1", "A=2");
    let empty = apply_edit_changes(&edit, String::new(), None).expect_err("empty .env");
    let full = apply_edit_changes(&edit, "A=1\n".into(), None).expect_err(".env");
    assert_eq!(format!("{empty:?} | {empty}"), format!("{full:?} | {full}"));
    assert!(matches!(
        empty,
        ToolError::AnchorInRedactedContent {
            whole_file: true,
            ..
        }
    ));
}

#[test]
fn coverage_extends_only_contiguously_and_only_for_the_same_digest() {
    let previous = record("d", Some(10));
    assert_eq!(
        coverage_after_read(Some(5..20), 40, Some(&previous), "d", None),
        Some(20)
    );
    assert_eq!(
        coverage_after_read(Some(11..20), 40, Some(&previous), "d", None),
        Some(10)
    );
    assert_eq!(
        coverage_after_read(Some(0..5), 40, Some(&previous), "d", None),
        Some(10)
    );
    assert_eq!(
        coverage_after_read(Some(11..20), 40, Some(&previous), "other", None),
        Some(0)
    );
    assert_eq!(
        coverage_after_read(Some(10..40), 40, Some(&previous), "d", None),
        None
    );
    assert_eq!(coverage_after_read(None, 40, None, "d", None), None);
}

#[test]
fn merged_freshness_keeps_the_maximum_and_a_new_digest_replaces_it() {
    let merged = merge_file_freshness(Some(&record("d", Some(200))), record("d", Some(100)));
    assert_eq!(merged.shown_prefix_bytes, Some(200));
    let merged = merge_file_freshness(Some(&record("d", None)), record("d", Some(100)));
    assert_eq!(merged.shown_prefix_bytes, None);
    let merged = merge_file_freshness(Some(&record("d", None)), record("e", Some(100)));
    assert_eq!(merged.shown_prefix_bytes, Some(100));
}

#[test]
fn coverage_increase_detects_only_new_bytes() {
    assert!(read_coverage_increased(None, Some(&record("d", Some(1)))));
    assert!(read_coverage_increased(
        Some(&record("d", Some(1))),
        Some(&record("d", Some(2)))
    ));
    assert!(read_coverage_increased(
        Some(&record("d", Some(1))),
        Some(&record("d", None))
    ));
    assert!(read_coverage_increased(
        Some(&record("d", None)),
        Some(&record("e", None))
    ));
    assert!(!read_coverage_increased(
        Some(&record("d", Some(2))),
        Some(&record("d", Some(2)))
    ));
    assert!(!read_coverage_increased(
        Some(&record("d", None)),
        Some(&record("d", None))
    ));
    assert!(!read_coverage_increased(Some(&record("d", None)), None));
    assert!(
        !read_coverage_increased(None, Some(&record("d", Some(0)))),
        "an empty page presents nothing"
    );
    assert!(!read_coverage_increased(
        Some(&record("d", Some(4))),
        Some(&record("e", Some(0)))
    ));
}

#[test]
fn visible_anchors_edit_normally_around_a_redacted_span() {
    let text = format!("DEBUG=false\n{SECRET_LINE}NAME=demo\n");
    let edit = FsEdit::new("settings.conf", "NAME=demo", "NAME=prod");
    let (edited, replacements, _) =
        apply_edit_changes(&edit, text.clone(), None).expect("visible anchor");
    assert_eq!(replacements, 1);
    assert_eq!(edited, text.replace("NAME=demo", "NAME=prod"));
    // Multi-edit and replace_all touch only visible matches and keep the
    // redacted bytes exact, even where the anchor also occurs inside them.
    let text = format!("mode=live\n{SECRET_LINE}");
    let edit = FsEdit::many(
        "settings.conf",
        vec![
            crate::FsEditChange {
                old: "live".into(),
                new: "test".into(),
                replace_all: true,
            },
            crate::FsEditChange {
                old: "mode".into(),
                new: "stage".into(),
                replace_all: false,
            },
        ],
    );
    let (edited, replacements, _) = apply_edit_changes(&edit, text, None).expect("visible only");
    assert_eq!(replacements, 2);
    assert_eq!(edited, format!("stage=test\n{SECRET_LINE}"));
}

#[test]
fn anchors_on_redacted_content_get_a_verdict_independent_of_the_secret() {
    let right = format!("A=1\n{SECRET_LINE}");
    let secret = "sk-liveEXAMPLEexample0123456789";
    let wrong_secret = "sk-otherVALUEvalue9876543210";
    for (guess, other) in [
        (secret, wrong_secret),
        ("sk-liveEX", "sk-otherV"),
        ("API_KEY=sk-live", "API_KEY=sk-othe"),
        ("API_KEY=[REDACTED:openai_key]", "API_KEY=[REDACTED:secret]"),
    ] {
        for replace_all in [false, true] {
            let views: Vec<String> = [guess, other]
                .into_iter()
                .map(|anchor| {
                    let edit = FsEdit::many(
                        "settings.conf",
                        vec![crate::FsEditChange {
                            old: anchor.into(),
                            new: anchor.into(),
                            replace_all,
                        }],
                    );
                    let error = apply_edit_changes(&edit, right.clone(), None)
                        .expect_err("redacted anchor");
                    format!("{error:?} | {error}")
                })
                .collect();
            assert_eq!(views[0], views[1], "{guess:?} vs {other:?}");
            assert!(views[0].contains("AnchorInRedactedContent"), "{}", views[0]);
            assert!(!views[0].contains("sk-"), "{}", views[0]);
        }
    }
    // A visible anchor that touches the span is refused alike.
    let touching = FsEdit::new("settings.conf", "API_KEY=", "TOKEN=");
    assert!(matches!(
        apply_edit_changes(&touching, right.clone(), None),
        Err(ToolError::AnchorInRedactedContent {
            whole_file: false,
            ..
        })
    ));
    let env = FsEdit::new(".env", "A=1", "A=2");
    let error = apply_edit_changes(&env, "A=1\n".into(), None).expect_err("wholly redacted");
    assert!(matches!(
        error,
        ToolError::AnchorInRedactedContent {
            whole_file: true,
            ..
        }
    ));
    assert!(
        error.to_string().contains("[REDACTED:sensitive_path]"),
        "{error}"
    );
    assert!(!error.to_string().contains(".env"), "{error}");
}

#[test]
fn a_literal_marker_in_visible_text_is_an_ordinary_anchor() {
    let text = "let marker = \"[REDACTED:secret]\";\n".to_owned();
    let edit = FsEdit::new("src/redact.rs", "[REDACTED:secret]", "[REDACTED:kind]");
    let (edited, _, _) = apply_edit_changes(&edit, text, None).expect("visible marker text");
    assert!(edited.contains("[REDACTED:kind]"));
}

#[test]
fn partial_coverage_reports_anchor_diagnostics_first_and_names_the_unread_range() {
    let text = "alpha\nbeta\nalpha\ngamma\n".to_owned();
    let shown = Some("alpha\nbeta\n".len());
    let missing = FsEdit::new("big.txt", "delta", "x");
    assert!(matches!(
        apply_edit_changes(&missing, text.clone(), shown),
        Err(ToolError::EditAnchor(FsEditAnchorMismatch {
            matches: 0,
            ..
        }))
    ));
    let ambiguous = FsEdit::new("big.txt", "alpha", "x");
    assert!(matches!(
        apply_edit_changes(&ambiguous, text.clone(), shown),
        Err(ToolError::EditAnchor(FsEditAnchorMismatch {
            matches: 2,
            ..
        }))
    ));
    let beyond = FsEdit::new("big.txt", "gamma", "x");
    let Err(ToolError::PartialRead(gap)) = apply_edit_changes(&beyond, text.clone(), shown) else {
        panic!("anchor past the prefix");
    };
    assert_eq!(gap.need, PartialReadNeed::AnchorBeyondShown);
    assert_eq!((gap.unread_from_line, gap.unread_from_column), (3, 1));
    assert_eq!(gap.total_lines, 4);
    assert_eq!(gap.shown_bytes, Some(11));
    assert_eq!(gap.total_bytes, Some(text.len()));
    let inside = FsEdit::new("big.txt", "beta", "BETA");
    let (edited, _, _) = apply_edit_changes(&inside, text.clone(), shown).expect("shown anchor");
    assert!(edited.contains("BETA"));

    let Err(ToolError::PartialRead(gap)) =
        require_complete_read_for_overwrite(Path::new("big.txt"), text.as_bytes(), Some(8))
    else {
        panic!("overwrite needs every byte");
    };
    assert_eq!(gap.need, PartialReadNeed::Overwrite);
    assert_eq!((gap.unread_from_line, gap.unread_from_column), (2, 3));
    assert!(
        require_complete_read_for_overwrite(Path::new("big.txt"), text.as_bytes(), None).is_ok()
    );
}

#[test]
fn a_partial_read_gap_never_measures_redacted_bytes() {
    let text = format!("{SECRET_LINE}tail\n");
    let Err(ToolError::PartialRead(gap)) = require_complete_read_for_overwrite(
        Path::new("settings.conf"),
        text.as_bytes(),
        Some(SECRET_LINE.len()),
    ) else {
        panic!("partial");
    };
    assert_eq!((gap.unread_from_line, gap.unread_from_column), (2, 1));
    assert_eq!(gap.shown_bytes, None);
    assert_eq!(gap.total_bytes, None);
}
