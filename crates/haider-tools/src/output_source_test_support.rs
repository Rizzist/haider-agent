#![allow(clippy::expect_used)]

use serde_json::Value;

pub fn samples() -> Vec<(super::OutputAdapter, String)> {
    let rows = (0..1800)
        .map(|i| {
            format!(
                "ordinary row {i:04} with original source details {}\n",
                "data ".repeat(8)
            )
        })
        .collect::<String>();
    vec![
        (super::OutputAdapter::Generic, rows),
        (super::OutputAdapter::Generic, "ordinary source value ".repeat(6000) + "\n"),
        (super::OutputAdapter::Generic, (0..20).map(|i| format!("row {i:02} {}\n", "\t".repeat(2200))).collect()),
        (super::OutputAdapter::RustCompiler, (0..1800).map(|i| format!("error[E0308]: mismatch {i}\n --> src/value_{i}.rs:1:1\n   | ^^^ source {i}\n\n")).collect()),
        (super::OutputAdapter::Test, "running 3000 tests\n".to_owned() + &(0..3000).map(|i| format!("test value_{i} ... ok\n")).collect::<String>() + "test result: ok. 3000 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"),
        (super::OutputAdapter::GithubJson, serde_json::to_string(&(0..500).map(|i| serde_json::json!({"title":format!("title {i}"),"url":format!("https://example.invalid/{i}"),"body":"details".repeat(80)})).collect::<Vec<_>>()).expect("json") + "\n"),
        (super::OutputAdapter::Git, "diff --git a/file b/file\n".to_owned() + &(0..4000).map(|i| format!("+source addition {i}\n")).collect::<String>()),
        (super::OutputAdapter::PackageManager, (0..3000).map(|i| format!("Downloading package-{i} 1.0.0\n")).collect()),
        (super::OutputAdapter::StackTrace, "Caused by: original failure\n".to_owned() + &(0..2000).map(|i| format!("    at package.frame_{i}(source.rs:{i})\n")).collect::<String>()),
        (super::OutputAdapter::Directory, (0..4000).map(|i| format!("src/generated/value_{i}.rs\n")).collect()),
    ]
}

/// Check the structural selection independently, byte by byte. Source identity
/// comes only from ranges supplied by the renderer; text is compared solely to
/// verify that each declared source slice was copied verbatim.
pub fn assert_source_segments(
    raw: &str,
    view: &str,
    source: &super::OutputSource,
) -> (usize, usize) {
    assert!(source.exact, "complete source provenance");
    assert_eq!(source.bytes, raw.len(), "original source bytes");
    assert_eq!(
        source.lines,
        raw.split_inclusive('\n').count(),
        "original source lines"
    );
    let mut bytes = vec![false; raw.len()];
    let mut lines = vec![false; raw.split_inclusive('\n').count()];
    let starts = std::iter::once(0)
        .chain(raw.match_indices('\n').map(|(n, _)| n + 1))
        .collect::<Vec<_>>();
    for span in &source.spans {
        assert!(!span.range.is_empty());
        assert_eq!(
            &view[span.range.clone()],
            &raw[span.origin.clone()],
            "source slice"
        );
        assert_eq!(
            span.line,
            starts.partition_point(|&start| start <= span.origin.start) - 1,
            "source line identity"
        );
        bytes[span.origin.clone()].fill(true);
        lines[span.line] = true;
    }
    for record in &source.repetitions {
        let mut represented = vec![false; lines.len()];
        for range in &record.source_ranges {
            assert!(range.start < range.end && range.end <= raw.len());
            let from = starts.partition_point(|&start| start <= range.start) - 1;
            let to = starts.partition_point(|&start| start < range.end);
            represented[from..to].fill(true);
        }
        let mut recorded = vec![false; lines.len()];
        for range in &record.source_lines {
            recorded[range.clone()].fill(true);
        }
        assert_eq!(
            represented, recorded,
            "source rows represented by a generated repetition annotation"
        );
    }
    let omitted_bytes = bytes.iter().filter(|&&kept| !kept).count();
    let omitted_lines = lines.iter().filter(|&&kept| !kept).count();
    let mut markers = Vec::new();
    for segment in source.segments(view.len()) {
        if let super::OutputSegment::Generated { range, .. } = segment {
            for row in view[range].lines() {
                if let Ok(value) = serde_json::from_str::<Value>(row)
                    && let Some(marker) = value.get("haider_elision_v1")
                {
                    markers.push(marker.clone());
                }
            }
        }
    }
    if markers.is_empty() {
        assert_eq!(
            (omitted_bytes, omitted_lines),
            (0, 0),
            "missing source disclosure"
        );
    } else {
        assert_eq!(markers.len(), 1, "one generated source disclosure");
        let marker = &markers[0];
        assert_eq!(marker["omitted_bytes_exact"], true);
        assert_eq!(marker["omitted_lines_exact"], true);
        assert_eq!(marker["omitted_bytes"], omitted_bytes);
        assert_eq!(marker["omitted_lines"], omitted_lines);
    }
    (omitted_bytes, omitted_lines)
}

pub fn assert_declared_omissions(view: &str, bytes: usize, lines: usize) {
    let markers = view
        .lines()
        .filter_map(|row| serde_json::from_str::<Value>(row).ok())
        .filter_map(|value| value.get("haider_elision_v1").cloned())
        .collect::<Vec<_>>();
    assert_eq!(markers.len(), 1, "one count disclosure");
    assert_eq!(markers[0]["omitted_bytes_exact"], true);
    assert_eq!(markers[0]["omitted_lines_exact"], true);
    assert_eq!(markers[0]["omitted_bytes"], bytes);
    assert_eq!(markers[0]["omitted_lines"], lines);
}

/// Forwarding a complete selected page preserves its ranges and disclosure.
/// This compares the whole producer-owned page, never rendered source rows.
#[allow(dead_code)] // Shared with core carrier tests; unused in the private tools test module.
pub fn assert_forwarded_source_counts(raw: &str, view: &str, selected: &super::RenderedOutput) {
    let omitted = assert_source_segments(raw, &selected.text, &selected.source);
    assert!(
        view.contains(&selected.text),
        "the carrier must forward the whole selected page"
    );
    if omitted != (0, 0) {
        assert_declared_omissions(view, omitted.0, omitted.1);
    }
}
