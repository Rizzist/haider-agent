#![allow(clippy::expect_used)]
use haider_tools::{
    TestRunRenderContext, reduce_tool_output, render_test_run_output, summarize_test_output,
    task_completion_digest,
};
use std::path::Path;

fn views(raw: &str) -> Vec<String> {
    let summary = summarize_test_output(raw);
    vec![
        format!("{summary:#?}"),
        render_test_run_output(
            &summary,
            raw,
            &TestRunRenderContext {
                call_id: "tiered",
                exit_code: Some(101),
                output_bytes: raw.len() as u64,
                source_unavailable_bytes_at_least: 0,
                capture_retained: true,
                limit_reached: None,
            },
        ),
        reduce_tool_output("process_exec", raw, true).text,
        task_completion_digest(raw.as_bytes(), true)
            .expect("digest")
            .0,
    ]
}

fn wave_preserved(identities: &[&str], wave: &[&str]) -> bool {
    wave.iter().all(|name| identities.contains(name))
}

#[test]
fn differential_comparison_rejects_a_missing_wave_identity() {
    assert!(!wave_preserved(&["actual"], &["actual", "sibling"]));
    assert!(wave_preserved(&["actual", "sibling"], &["actual"]));
}

#[test]
fn stored_wave_differential_preserves_failure_identities_and_repair_choices() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let rows: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/test_output_ambiguity/wave-expectations.json"
    ))
    .expect("stored wave expectations");
    let mut comparisons = 0;
    for row in rows.as_array().expect("fixtures") {
        let name = row["name"].as_str().expect("name");
        let raw = std::fs::read_to_string(fixtures.join(row["raw"].as_str().expect("raw")))
            .expect("capture");
        let summary = summarize_test_output(&raw);
        let all_views = views(&raw);
        let mut identities: Vec<_> = summary
            .failures
            .iter()
            .map(|failure| failure.name.as_str())
            .collect();
        if let Some(ambiguity) = &summary.cargo_ambiguity {
            assert_eq!(summary.counts, None, "{name}");
            identities.extend(
                ambiguity
                    .possible_failures
                    .iter()
                    .map(|entry| entry.failure.name.as_str()),
            );
            for view in &all_views {
                assert!(
                    view.contains("totals") && view.contains("unknown"),
                    "{name}"
                );
                for entry in &ambiguity.possible_failures {
                    // Each uncertain identity is listed under its explicit tier.
                    assert!(
                        view.contains(&entry.failure.name),
                        "possible failure dropped: {name}"
                    );
                }
            }
        }
        let wave_names: Vec<_> = row["wave_names"]
            .as_array()
            .expect("wave owners")
            .iter()
            .map(|name| name.as_str().expect("wave owner"))
            .collect();
        comparisons += wave_names.len();
        assert!(
            wave_preserved(&identities, &wave_names),
            "wave failure identity dropped: {name}"
        );
        if row["F1"] == true {
            assert!(
                summary.cargo_ambiguity.is_some(),
                "ambiguous framing undetected: {name}"
            );
            assert_eq!(summary.failures.len(), 1, "no extra definite owner: {name}");
            let first_binary = raw
                .lines()
                .take_while(|line| !line.starts_with("---- "))
                .find(|line| {
                    line.trim_start().starts_with("Running ")
                        || line.trim_start().starts_with("Doc-tests ")
                });
            assert_eq!(
                summary
                    .cargo_ambiguity
                    .as_ref()
                    .expect("framing tiers")
                    .definite_failures[0]
                    .binary
                    .as_deref(),
                first_binary,
                "the initial failure owner is definite: {name}"
            );
        }
        if row["F2"] == true {
            for view in &all_views {
                assert!(
                    view.contains("src/lib.rs:10:9:"),
                    "first framed report: {name}"
                );
                assert!(view.contains("REAL_REPAIR_MARKER"), "repair text: {name}");
                assert!(view.contains("candidates"), "candidate disclosure: {name}");
            }
        }
        for repair in row["wave_repairs"].as_array().expect("wave repairs") {
            let repair = repair.as_str().expect("repair");
            // The wave's first selected report and its message head remain in
            // the summary; compact views retain it when reports compete.
            for view in &all_views {
                assert!(
                    view.contains(repair)
                        || view
                            .contains(&format!("{repair:?}")[1..format!("{repair:?}").len() - 1]),
                    "wave repair choice lost: {name}: {repair}"
                );
            }
        }
    }
    assert!(
        comparisons == 165,
        "the stored wave comparison must execute"
    );
}

#[test]
fn possible_owners_are_never_promoted_or_dropped_in_any_view() {
    let raw = include_str!("fixtures/test_output_ambiguity/class-different-binary.raw");
    let summary = summarize_test_output(raw);
    assert_eq!(summary.failures.len(), 1);
    let ambiguity = summary
        .cargo_ambiguity
        .as_ref()
        .expect("ambiguous binary framing");
    assert_eq!(ambiguity.possible_failures.len(), 1);
    assert!(
        ambiguity.possible_failures[0]
            .failure
            .detail
            .contains("example-0123456789abcdef")
    );
    for view in views(raw).into_iter().skip(1) {
        assert!(
            view.contains("possible failure: actual"),
            "possible owner dropped or promoted: {view}"
        );
        assert!(view.contains("totals and Cargo run count are unknown"));
        assert!(view.contains("task_output"));
    }
    // These complete runs have incompatible closing inventories for the
    // one-open-section alternative. Their owners and totals stay exact.
    let suite = |binary: &str, owners: &[&str]| {
        let statuses = owners
            .iter()
            .map(|owner| format!("test {owner} ... FAILED\n"))
            .collect::<String>();
        let bodies = owners.iter().map(|owner| format!("---- {owner} stdout ----\nthread '{owner}' panicked at src/{binary}.rs:7:5:\nrepair {owner}\n\n")).collect::<String>();
        let names = owners
            .iter()
            .map(|owner| format!("    {owner}\n"))
            .collect::<String>();
        format!(
            "    Finished `test` profile [unoptimized] target(s) in 0.00s\n     Running unittests src/lib.rs (target/debug/deps/{binary}-0123456789abcdef)\nrunning {} tests\n{statuses}failures:\n\n{bodies}\nfailures:\n{names}\ntest result: FAILED. 0 passed; {} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\nerror: test failed, to rerun pass `--lib`\n",
            owners.len(),
            owners.len()
        )
    };
    for (first, second) in [
        (vec!["actual"], vec!["actual", "sibling"]),
        (vec!["actual", "sibling"], vec!["actual", "different"]),
    ] {
        for profile in ["test", "release", "review"] {
            let raw = (suite("a", &first) + &suite("b", &second))
                .replace("Finished `test`", &format!("Finished `{profile}`"));
            let summary = summarize_test_output(&raw);
            assert!(
                summary.cargo_ambiguity.is_none(),
                "incompatible inventories do not create an alternative framing"
            );
            assert_eq!(
                summary.counts.expect("unambiguous runs").failed as usize,
                first.len() + second.len()
            );
            assert_eq!(summary.failures.len(), first.len() + second.len());
        }
    }
    // Crossing openings must all be considered. A chosen outer section can
    // hide the opening that supplies another consistent framing.
    for (label, runs, definite, possible) in [
        (
            "crossed",
            vec![
                ("a", "a"),
                ("b", "b"),
                ("c", "c"),
                ("a", "a"),
                ("c", "c"),
                ("b", "b"),
            ],
            vec!["a", "b"],
            vec!["c"],
        ),
        (
            "disjoint",
            vec![
                ("a", "a"),
                ("z", "z"),
                ("a", "a"),
                ("b", "b"),
                ("z", "z"),
                ("b", "b"),
            ],
            vec!["a", "b"],
            vec!["z"],
        ),
        (
            "composed short closings",
            vec![
                ("a", "a"),
                ("z", "z"),
                ("a", "a"),
                ("b", "b"),
                ("a", "a"),
                ("z", "z"),
                ("b", "b"),
                ("c", "c"),
                ("b", "b"),
                ("z", "z"),
                ("c", "c"),
                ("d", "d"),
                ("c", "c"),
                ("z", "z"),
                ("d", "d"),
            ],
            vec!["a", "d"],
            vec!["b", "c", "z"],
        ),
    ] {
        let raw = runs
            .iter()
            .enumerate()
            .map(|(n, (binary, owner))| {
                suite(binary, &[*owner])
                    .replace(&format!("src/{binary}.rs"), &format!("src/{binary}{n}.rs"))
            })
            .collect::<String>();
        let summary = summarize_test_output(&raw);
        assert_eq!(summary.counts, None, "{label}");
        let ambiguity = summary.cargo_ambiguity.as_ref().expect(label);
        let mut actual_definite: Vec<_> = ambiguity
            .definite_failures
            .iter()
            .map(|entry| entry.failure.name.as_str())
            .collect();
        let mut actual_possible: Vec<_> = ambiguity
            .possible_failures
            .iter()
            .map(|entry| entry.failure.name.as_str())
            .collect();
        actual_definite.sort_unstable();
        actual_possible.sort_unstable();
        assert_eq!(actual_definite, definite, "{label}: definite owners");
        assert_eq!(actual_possible, possible, "{label}: possible owners");
        for view in views(&raw).into_iter().skip(1) {
            assert!(
                view.contains(&format!(
                    "{} definite failures; {} possible failures",
                    definite.len(),
                    possible.len()
                )),
                "{label}: {view}"
            );
            for name in &possible {
                assert!(
                    view.contains(&format!("possible failure: {name}")),
                    "{label}: {view}"
                );
            }
            assert!(view.contains("totals and Cargo run count are unknown"));
            assert!(view.contains("task_output"));
        }
        assert_eq!(views(&raw), views(&raw), "{label}: deterministic views");
    }
    for raw in [
        include_str!("fixtures/test_output_ambiguity/own-overlap-cargo.raw"),
        include_str!("fixtures/test_output_ambiguity/own-overlap-cargo-crlf.raw"),
    ] {
        let summary = summarize_test_output(raw);
        assert_eq!(summary.counts, None);
        let ambiguity = summary
            .cargo_ambiguity
            .as_ref()
            .expect("crossed real Cargo runs");
        assert_eq!(summary.failures.len(), 2);
        assert_eq!(ambiguity.possible_failures.len(), 1);
        assert_eq!(ambiguity.possible_failures[0].failure.name, "c");
        assert!(summary.failures.iter().all(|failure| failure.name != "c"));
        for view in views(raw) {
            for required in ["REAL_A_REPAIR", "REAL_B_REPAIR", "totals", "unknown"] {
                assert!(
                    view.contains(required),
                    "real crossed output lost {required}: {view}"
                );
            }
        }
        for view in views(raw).into_iter().skip(1) {
            assert!(
                view.contains("2 definite failures; 1 possible failures"),
                "{view}"
            );
            assert!(view.contains("possible failure: c"), "{view}");
            assert!(view.contains("task_output"));
        }
    }
    // A shorter inventory can bind a failure name to the opening binary,
    // even when the last compatible inventory has a different name.
    let raw = suite("a", &["a", "b"]).replace("test b ... FAILED\n", "")
        + &suite("c", &["a", "z"])
        + &suite("d", &["a", "y"]);
    let summary = summarize_test_output(&raw);
    assert_eq!(summary.counts, None);
    assert_eq!(summary.failures.len(), 1);
    let ambiguity = summary.cargo_ambiguity.as_ref().expect("shorter inventory");
    assert_eq!(ambiguity.possible_failures.len(), 7);
    let introduced = ambiguity
        .possible_failures
        .iter()
        .find(|entry| {
            entry.failure.name == "z"
                && entry
                    .binary
                    .as_deref()
                    .is_some_and(|binary| binary.contains("/a-0123456789abcdef)"))
        })
        .expect("shorter framing introduces a:z");
    for view in views(&raw).into_iter().skip(1) {
        assert!(
            view.contains("1 definite failures; 7 possible failures"),
            "{view}"
        );
        let card = format!(
            "possible failure: z ({} occurrences)\n{}",
            introduced.occurrences,
            introduced.binary.as_deref().expect("binary a")
        );
        assert!(
            view.contains(&card),
            "shorter framing identity dropped: {view}"
        );
        assert!(view.contains("task_output"));
    }
    let repeated = suite("duplicate", &["actual", "actual"]);
    let summary = summarize_test_output(&repeated);
    let ambiguity = summary
        .cargo_ambiguity
        .as_ref()
        .expect("competing reports for one visible identity");
    assert_eq!(summary.counts, None);
    assert_eq!(summary.failures.len(), 1);
    assert!(ambiguity.possible_failures.is_empty());
    assert_eq!(ambiguity.definite_failures[0].occurrences, 2);
    for view in views(&repeated).into_iter().skip(1) {
        assert!(view.contains("definite failure: actual (2 occurrences)"));
        assert!(view.contains("2 panic-report candidates"));
    }
    // Distinct paths stay separate; one matching relative spelling aliases its absolute path.
    let path_suite = |binary: &str, location: &str| {
        format!(
            "     Running unittests src/lib.rs ({binary})\nrunning 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at {location}:7:5:\nrepair {location}\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--lib`\n"
        )
    };
    for (first, second, possible) in [
        (
            "/tmp/path-first/target/debug/deps/shared",
            "/tmp/path-second/target/debug/deps/shared",
            1,
        ),
        (
            "/tmp/project/target/debug/deps/shared",
            "target/debug/deps/shared",
            0,
        ),
        (
            "C:/path-first/target/debug/deps/shared",
            "D:/path-second/target/debug/deps/shared",
            1,
        ),
        (
            "C:\\project\\target\\debug\\deps\\shared",
            "c:/project/target/debug/deps/shared",
            0,
        ),
    ] {
        let raw = path_suite(first, "first") + &path_suite(second, "second");
        let summary = summarize_test_output(&raw);
        let ambiguity = summary
            .cargo_ambiguity
            .as_ref()
            .expect("competing run framing");
        assert_eq!(summary.counts, None);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(
            ambiguity.possible_failures.len(),
            possible,
            "{first} vs {second}"
        );
        if possible == 0 {
            assert_eq!(ambiguity.definite_failures[0].occurrences, 2);
        }
        for view in views(&raw).into_iter().skip(1) {
            assert!(view.contains("first:7:5:") && view.contains("second:7:5:"));
            if possible == 1 {
                assert!(view.contains(first) && view.contains(second));
                assert!(view.contains("possible failure: actual"));
            }
        }
    }
}

#[test]
fn identical_collision_pairs_have_identical_tiers() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_output_ambiguity");
    for pair in [
        [
            "collision-shell-one-real-run",
            "collision-shell-two-real-runs",
        ],
        ["framed-normal-one-real-run", "framed-normal-two-real-runs"],
        [
            "framed-quiet-second-one-real-run",
            "framed-quiet-second-two-real-runs",
        ],
    ] {
        for newline in ["\n", "\r\n"] {
            let first = std::fs::read_to_string(dir.join(format!("{}.raw", pair[0])))
                .expect("one run")
                .replace('\n', newline);
            let second = std::fs::read_to_string(dir.join(format!("{}.raw", pair[1])))
                .expect("two runs")
                .replace('\n', newline);
            assert_eq!(first, second);
            let summary = summarize_test_output(&first);
            assert_eq!(summary.counts, None);
            assert_eq!(summary.failures.len(), 1);
            assert!(summary.cargo_ambiguity.is_some());
            assert_eq!(views(&first), views(&second));
        }
    }
}

// Real Cargo output: one failed owner printed 300 complete Cargo-shaped runs.
// The full capture remains the authoritative paged output; compact indexes
// disclose the exact number of complete identities omitted from each tier.
#[test]
fn real_300_possible_failures_respect_every_output_cap() {
    let raw = include_str!("fixtures/test_output_ambiguity/300-possible-failures.raw");
    let summary = summarize_test_output(raw);
    let ambiguity = summary.cargo_ambiguity.as_ref().expect("competing runs");
    assert_eq!(ambiguity.definite_failures.len(), 1);
    assert_eq!(ambiguity.possible_failures.len(), 300);
    for entry in &ambiguity.possible_failures {
        assert!(raw.contains(&format!("test {} ... FAILED", entry.failure.name)));
        assert!(format!("{summary:#?}").contains(&entry.failure.name));
    }
    let rendered = views(raw);
    for (view, cap) in rendered
        .into_iter()
        .skip(1)
        .zip([12 * 1024, 64 * 1024, 4096])
    {
        assert!(view.len() <= cap, "output cap {cap}: {} bytes", view.len());
        assert!(haider_tools::provider_request_text_projection_bytes(&view) <= cap);
        assert!(
            view.contains(&ambiguity.disclosure),
            "disclosure under cap {cap}"
        );
        assert!(view.contains("task_output"), "paging hint under cap {cap}");
        assert!(
            view.contains("REAL_REPAIR_MARKER only actual failed"),
            "definite repair before possible names under cap {cap}"
        );
        for (label, entries) in [
            ("definite", &ambiguity.definite_failures),
            ("possible", &ambiguity.possible_failures),
        ] {
            let prefix = format!("{label} failure: ");
            let shown: Vec<_> = view
                .lines()
                .filter_map(|line| {
                    line.strip_prefix(&prefix)
                        .and_then(|rest| rest.split_once(" (").map(|(name, _)| name))
                })
                .collect();
            // Repair headings may repeat the labelled name without occurrences.
            let expected: Vec<_> = entries
                .iter()
                .map(|entry| entry.failure.name.as_str())
                .collect();
            assert!(
                shown.len() <= expected.len(),
                "wrong {label} tier under cap {cap}"
            );
            assert_eq!(
                shown,
                expected[..shown.len()],
                "stable {label} index under cap {cap}"
            );
            let omitted = entries.len() - shown.len();
            let omission_lines: Vec<_> = view
                .lines()
                .filter(|line| line.contains(&format!("more {label} failures omitted")))
                .collect();
            if omitted == 0 {
                assert!(
                    omission_lines.is_empty(),
                    "no {label} omissions under cap {cap}"
                );
            } else {
                assert_eq!(
                    omission_lines,
                    [format!(
                        "{omitted} more {label} failures omitted; see full output"
                    )]
                );
            }
        }
        for entry in &ambiguity.possible_failures {
            assert!(!view.contains(&format!("definite failure: {} (", entry.failure.name)));
            assert!(!view.contains(&format!("test {} ... FAILED", entry.failure.name)));
        }
        for entry in &ambiguity.definite_failures {
            assert!(!view.contains(&format!("possible failure: {} (", entry.failure.name)));
        }
    }
}
