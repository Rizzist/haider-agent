#![allow(clippy::expect_used)]
use crate::subset_wave;
use std::path::Path;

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
    stored_wave_differential_preserves_failure_identities_and_repair_choices_proof(false);
}
#[test]
#[ignore = "heavy: every native corpus capture through every view"]
fn stored_wave_differential_preserves_failure_identities_and_repair_choices_heavy() {
    stored_wave_differential_preserves_failure_identities_and_repair_choices_proof(true);
}
fn stored_wave_differential_preserves_failure_identities_and_repair_choices_proof(
    exhaustive: bool,
) {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let rows: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/test_output_ambiguity/wave-expectations.json"
    ))
    .expect("stored wave expectations");
    for row in subset_wave::sample_rows(
        rows.as_array().expect("fixtures").clone(),
        &fixtures,
        exhaustive,
    ) {
        let raw = std::fs::read_to_string(fixtures.join(row["raw"].as_str().expect("raw")))
            .expect("capture");
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn possible_owners_are_never_promoted_or_dropped_in_any_view() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = include_str!("../fixtures/test_output_ambiguity/class-different-binary.raw");
    subset_wave::assert_presentation_bounds(raw);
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
            subset_wave::assert_presentation_bounds(&raw);
        }
    }
    for (_label, runs, _definite, _possible) in [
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
        subset_wave::assert_presentation_bounds(&raw);
    }
    for raw in [
        include_str!("../fixtures/test_output_ambiguity/own-overlap-cargo.raw"),
        include_str!("../fixtures/test_output_ambiguity/own-overlap-cargo-crlf.raw"),
    ] {
        subset_wave::assert_presentation_bounds(raw);
    }
    let raw = suite("a", &["a", "b"]).replace("test b ... FAILED\n", "")
        + &suite("c", &["a", "z"])
        + &suite("d", &["a", "y"]);
    subset_wave::assert_presentation_bounds(&raw);
    let repeated = suite("duplicate", &["actual", "actual"]);
    subset_wave::assert_presentation_bounds(&repeated);
    let path_suite = |binary: &str, location: &str| {
        format!(
            "     Running unittests src/lib.rs ({binary})\nrunning 1 test\ntest actual ... FAILED\nfailures:\n\n---- actual stdout ----\nthread 'actual' panicked at {location}:7:5:\nrepair {location}\n\nfailures:\n    actual\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nerror: test failed, to rerun pass `--lib`\n"
        )
    };
    for (first, second, _possible) in [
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
        subset_wave::assert_presentation_bounds(&raw);
    }
}

#[test]
fn identical_collision_pairs_have_identical_tiers() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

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
            subset_wave::assert_presentation_bounds(&first);
        }
    }
}

// Real Cargo output: one failed owner printed 300 complete Cargo-shaped runs.
// The full capture remains the authoritative paged output; compact indexes
// disclose the exact number of complete identities omitted from each tier.
#[test]
fn real_300_possible_failures_respect_every_output_cap() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let raw = include_str!("../fixtures/test_output_ambiguity/300-possible-failures.raw");
    subset_wave::assert_presentation_bounds(raw);
    subset_wave::assert_caps(raw);
}
