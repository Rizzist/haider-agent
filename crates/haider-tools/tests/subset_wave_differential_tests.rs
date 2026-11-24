#![allow(clippy::expect_used)]
#[path = "support/subset_wave.rs"]
mod subset_wave;
#[test]
fn every_lane_and_astra_capture_has_wave_identical_attribution() {
    let _fixture_comparisons = subset_wave::FixtureGuard::new();

    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_wave_captures/manifest.json"))
            .expect("manifest");
    let rows = manifest["captures"].as_array().expect("captures");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut compared = 0;
    for row in rows {
        let data =
            std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture bytes");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&data)),
            row["sha256"].as_str().expect("hash")
        );
        subset_wave::assert_wave(std::str::from_utf8(&data).expect("UTF-8 capture"));
        compared += 1;
    }
    assert_eq!(compared, rows.len());
    assert!(compared >= 1000);
    println!("wave attribution: {compared} captures, 0 differences");
}
use sha2::Digest as _;

#[test]
fn every_capture_compiler_summary_uses_only_cargo_regions() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_wave_captures/manifest.json"))
            .expect("manifest");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut checked = 0;
    for row in manifest["captures"].as_array().expect("captures") {
        let data = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("bytes");
        let raw = std::str::from_utf8(&data).expect("UTF-8");
        subset_wave::assert_compiler_regions(raw, row["source"].as_str().expect("source"));
        checked += 1;
    }
    assert!(checked >= 2267);
    println!("compiler regions: {checked} captures, 3 views each");
}

#[test]
fn printed_summary_in_a_truncated_report_does_not_start_compiler_output() {
    for delimiter in [
        "test result: ok. 1 passed; 0 failed; 0 ignored;",
        "test result: incomplete",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n     Running printed\nrunning 1 test",
        "test result: ok. 1 passed; 0 failed; 0 ignored;\n   Doc-tests printed",
        "failures:",
    ] {
        for diagnostic in [
            "error[E0999]: printed",
            "error: printed",
            "warning: printed",
            "error: aborting due to 7 previous errors",
        ] {
            for newline in ["\n", "\r\n"] {
                let raw = format!("running 1 test\ntest actual ... FAILED\nfailures:\n---- actual stdout ----\n{}\n{delimiter}\n{diagnostic}\n  --> printed.rs:99:1\n", "ordinary progress\n".repeat(600)).replace('\n', newline);
                for view in [
                    haider_tools::reduce_tool_output("process_exec", &raw, true).text,
                    haider_tools::task_completion_digest(raw.as_bytes(), true)
                        .expect("digest")
                        .0,
                    subset_wave::public_view(&raw, &haider_tools::summarize_test_output(&raw)),
                ] {
                    assert!(
                        !view.lines().any(|l| l.starts_with("rust:")),
                        "printed compiler summary: {view}"
                    );
                }
            }
        }
    }
}
