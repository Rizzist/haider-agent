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
