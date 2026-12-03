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

fn generated_views(raw: &str, failed: bool) -> Vec<super::RenderedOutput> {
    let foreground = super::reduce_command_output("process_exec", "", raw, failed, 65536);
    let digest = super::task_completion_digest_with_segments("", raw.as_bytes(), failed, None)
        .expect("digest")
        .0;
    let summary = super::summarize_test_output(raw);
    let typed = super::render_test_run_output_with_segments(
        &summary,
        raw,
        &super::TestRunRenderContext {
            call_id: "source-collision",
            exit_code: Some(if failed { 101 } else { 0 }),
            output_bytes: raw.len() as u64,
            source_unavailable_bytes_at_least: 0,
            capture_retained: true,
            limit_reached: None,
        },
        12288,
    );
    vec![
        super::RenderedOutput {
            text: foreground.text,
            source: foreground.source,
        },
        digest,
        typed,
    ]
}
pub fn generated_rows(view: &super::RenderedOutput) -> Vec<String> {
    view.source
        .segments(view.text.len())
        .into_iter()
        .filter_map(|segment| {
            if let super::OutputSegment::Generated { range, .. } = segment {
                Some(view.text[range].to_owned())
            } else {
                None
            }
        })
        .flat_map(|text| {
            text.lines()
                .filter(|row| !row.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

pub fn generated_label_rows() -> std::collections::BTreeSet<String> {
    static ROWS: std::sync::OnceLock<std::collections::BTreeSet<String>> =
        std::sync::OnceLock::new();
    ROWS.get_or_init(build_generated_label_rows).clone()
}

fn build_generated_label_rows() -> std::collections::BTreeSet<String> {
    // Enumerate actual generated rows from every adapter and typed renderer.
    // No test-maintained list of labels, headers or separators can go stale.
    let mut labels = std::collections::BTreeSet::new();
    let mut captures = samples()
        .into_iter()
        .map(|(_, raw)| raw)
        .collect::<Vec<_>>();
    captures.extend([
        "short source control\n".to_owned(),
        include_str!("../tests/fixtures/testsummary/pytest_mixed.txt").to_owned(),
        include_str!("../tests/fixtures/testsummary/unittest_mixed.txt").to_owned(),
        include_str!("../tests/fixtures/testsummary/gradle_junit.txt").to_owned(),
        include_str!("../tests/fixtures/output_budget/n11-many-snapshot-asserts.log").to_owned(),
    ]);
    for raw in captures {
        for view in generated_views(&raw, true) {
            labels.extend(generated_rows(&view));
        }
    }
    let partial = "ordinary partial source row\n".repeat(1400);
    for (call_id, limit, unavailable, budget) in [
        ("partial".to_owned(), Some("output_cap"), 1, 12288),
        ("x".repeat(5000), None, 0, 12288),
        ("tiny".to_owned(), None, 0, 512),
    ] {
        let view = super::render_test_run_output_with_segments(
            &super::TestRunSummary::unknown(),
            &partial,
            &super::TestRunRenderContext {
                call_id: &call_id,
                exit_code: None,
                output_bytes: partial.len() as u64,
                source_unavailable_bytes_at_least: unavailable,
                capture_retained: true,
                limit_reached: limit,
            },
            budget,
        );
        labels.extend(generated_rows(&view));
    }
    assert!(
        labels.len() > 15,
        "generated renderer vocabulary was exercised"
    );
    labels
}

/// Put every actual generated row inside a source region omitted by the
/// first/tail selectors. Every carrier must retain its original source map.
pub fn generated_label_collision_source(ending: &str) -> String {
    let padding = |start| {
        (start..start + 1400)
        .map(|n| format!("ordinary collision source padding {n:04} original ABCDEFGHIJKLMNOPQRSTUVWXYZ{ending}"))
        .collect::<String>()
    };
    let labels = generated_label_rows()
        .into_iter()
        .map(|row| row + ending)
        .collect::<String>();
    format!("{}{}{}", padding(0), labels, padding(1400))
}

/// Head/tail selectors omit the fixture's middle region. Reject assigning
/// those rows to equal generated labels, independently of the renderer's range
/// arithmetic. Typed context may legitimately select indented middle rows.
pub fn assert_generated_label_rows_omitted(raw: &str, source: &super::OutputSource) {
    let rows = raw.split_inclusive('\n').collect::<Vec<_>>();
    assert!(rows.len() > 2800);
    let start = rows[..1400].iter().map(|row| row.len()).sum::<usize>();
    let end = raw.len()
        - rows[rows.len() - 1400..]
            .iter()
            .map(|row| row.len())
            .sum::<usize>();
    assert!(
        source
            .spans
            .iter()
            .all(|span| span.origin.end <= start || span.origin.start >= end),
        "hidden generated-label source rows must remain omitted"
    );
}
