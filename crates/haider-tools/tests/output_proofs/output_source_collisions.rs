use super::source_counts;
use haider_tools::{OutputSegment, RenderedOutput, TestRunRenderContext};

fn views(raw: &str, failed: bool) -> Vec<RenderedOutput> {
    let foreground = haider_tools::reduce_command_output("process_exec", "", raw, failed, 65536);
    let digest =
        haider_tools::task_completion_digest_with_segments("", raw.as_bytes(), failed, None)
            .expect("digest")
            .0;
    let summary = haider_tools::summarize_test_output(raw);
    let typed = haider_tools::render_test_run_output_with_segments(
        &summary,
        raw,
        &TestRunRenderContext {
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
        RenderedOutput {
            text: foreground.text,
            source: foreground.source,
        },
        digest,
        typed,
    ]
}

fn generated_rows(view: &RenderedOutput) -> Vec<String> {
    view.source
        .segments(view.text.len())
        .into_iter()
        .filter_map(|segment| {
            if let OutputSegment::Generated { range, .. } = segment {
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

fn without_disclosure(view: &RenderedOutput) -> String {
    let mut result = String::new();
    for row in view.text.split_inclusive('\n') {
        if !row.starts_with("{\"haider_elision_v1\":") {
            result.push_str(row);
        }
    }
    result
}

#[test]
fn repeated_source_rows_keep_their_own_identity() {
    for ending in ["\n", "\r\n"] {
        for size in [48, 8000] {
            let body = "a".repeat(size);
            let row = format!("{body}{ending}");
            let literal = format!("{body} [repeated 100×]{ending}");
            for raw in [
                format!("{literal}{}", row.repeat(100)),
                format!("{}{literal}", row.repeat(100)),
            ] {
                for view in views(&raw, false) {
                    source_counts::assert_source_segments(&raw, &view.text, &view.source);
                }
                let view =
                    haider_tools::reduce_command_output("process_exec", "", &raw, false, 65536);
                assert_eq!(view.source.retained_counts().0, row.len() + literal.len());
                assert_eq!(view.source.retained_counts().1, 2);
                assert_eq!(
                    view.source
                        .repetitions
                        .iter()
                        .map(haider_tools::OutputRepetition::source_lines)
                        .sum::<usize>(),
                    100
                );
            }
        }
    }
}

#[test]
fn generated_rows_never_acquire_matching_source_rows() {
    generated_rows_proof(false);
}

#[test]
#[ignore = "heavy: every generated row from all renderers with LF and CRLF"]
fn generated_rows_never_acquire_matching_source_rows_heavy() {
    generated_rows_proof(true);
}

fn generated_rows_proof(heavy: bool) {
    // Enumerate actual generated rows from every adapter and typed renderer.
    // No test-maintained list of labels, headers or separators can go stale.
    let mut labels = std::collections::BTreeSet::new();
    let mut captures = source_counts::samples()
        .into_iter()
        .map(|(_, raw)| raw)
        .collect::<Vec<_>>();
    captures.extend([
        "short source control\n".to_owned(),
        include_str!("../fixtures/testsummary/pytest_mixed.txt").to_owned(),
        include_str!("../fixtures/testsummary/unittest_mixed.txt").to_owned(),
        include_str!("../fixtures/testsummary/gradle_junit.txt").to_owned(),
        include_str!("../fixtures/output_budget/n11-many-snapshot-asserts.log").to_owned(),
    ]);
    for raw in captures {
        for view in views(&raw, true) {
            labels.extend(generated_rows(&view));
        }
    }
    let partial = "ordinary partial source row\n".repeat(1400);
    for (call_id, limit, unavailable, budget) in [
        ("partial".to_owned(), Some("output_cap"), 1, 12288),
        ("x".repeat(5000), None, 0, 12288),
        ("tiny".to_owned(), None, 0, 512),
    ] {
        let view = haider_tools::render_test_run_output_with_segments(
            &haider_tools::TestRunSummary::unknown(),
            &partial,
            &TestRunRenderContext {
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
    for ending in ["\n", "\r\n"] {
        for label in labels
            .iter()
            .step_by(if heavy { 1 } else { labels.len().div_ceil(12) })
        {
            let make = |literal: &str| {
                (0..1400)
                    .map(|n| {
                        if n == 700 {
                            format!("{literal}{ending}")
                        } else {
                            format!("ordinary source row {n:04}{ending}")
                        }
                    })
                    .collect::<String>()
            };
            let raw = make(label);
            let control = make(&format!(
                "@{}",
                &label[label.chars().next().expect("label").len_utf8()..]
            ));
            for (view, other) in views(&raw, false).into_iter().zip(views(&control, false)) {
                source_counts::assert_source_segments(&raw, &view.text, &view.source);
                source_counts::assert_source_segments(&control, &other.text, &other.source);
                if without_disclosure(&view) == without_disclosure(&other) {
                    assert_eq!(
                        view.source.retained_counts(),
                        other.source.retained_counts(),
                        "generated label: {label}"
                    );
                }
            }
        }
    }
}

#[test]
fn failure_tail_labels_do_not_retain_equal_source_rows() {
    let repeated = "ordinary repeated source row\n".repeat(100);
    let tail = (0..20)
        .map(|n| format!("ordinary final source row {n:02}\n"))
        .collect::<String>();
    let sample = haider_tools::reduce_command_output(
        "process_exec",
        "",
        &format!("{repeated}{tail}"),
        true,
        65536,
    );
    // Read generated labels from the renderer's structural partition. A
    // repetition annotation has its own record and the disclosure is JSON.
    let labels = sample
        .source
        .segments(sample.text.len())
        .into_iter()
        .filter_map(|segment| {
            if let OutputSegment::Generated {
                range,
                repeated_source_lines: 0,
            } = segment
            {
                Some(sample.text[range].to_owned())
            } else {
                None
            }
        })
        .flat_map(|part| {
            part.lines()
                .filter(|row| {
                    !row.is_empty() && serde_json::from_str::<serde_json::Value>(row).is_err()
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert!(!labels.is_empty());
    for ending in ["\n", "\r\n"] {
        for label in &labels {
            let row = format!("{label}{ending}");
            let tail = tail.replace('\n', ending);
            let raw = format!("{}{tail}", row.repeat(100));
            let view = haider_tools::reduce_command_output("process_exec", "", &raw, true, 65536);
            source_counts::assert_declared_omissions(&view.text, 99 * row.len(), 99);
            source_counts::assert_source_segments(&raw, &view.text, &view.source);
        }
    }
}

#[test]
fn typed_summary_labels_stay_generated() {
    let rows=(0..1400).map(|n|format!("ordinary source row {n:04} with unique original details ABCDEFGHIJKLMNOPQRSTUVWXYZ\n")).collect::<Vec<_>>();
    let control = rows.concat();
    let typed = views(&control, false).pop().expect("typed view");
    let label = generated_rows(&typed)
        .into_iter()
        .next()
        .expect("generated summary label");
    let start = rows[..700].iter().map(String::len).sum::<usize>();
    let mut rows = rows;
    rows[700] = format!("{label}\n");
    let end = start + rows[700].len();
    let raw = rows.concat();
    let typed = views(&raw, false).pop().expect("typed view");
    assert!(
        typed
            .source
            .spans
            .iter()
            .all(|span| span.origin.end <= start || span.origin.start >= end),
        "the generated summary cannot retain the hidden literal source row"
    );
    source_counts::assert_source_segments(&raw, &typed.text, &typed.source);
}
