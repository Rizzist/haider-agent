#![allow(clippy::expect_used)]
use crate::OutputAdapter;
#[path = "../tests/support/wave_output_route.rs"]
mod wave_output_route;

#[test]
fn unclassified_commands_use_wave_route_for_every_capture() {
    let manifest: serde_json::Value = serde_json::from_str(include_str!(
        "../tests/fixtures/subset_wave_captures/manifest.json"
    ))
    .expect("manifest");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut checked = 0;
    for row in manifest["captures"].as_array().expect("captures") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        let stripped = super::strip_ansi(raw);
        for tool in ["process_exec", "shell"] {
            assert_eq!(
                super::detect_output_adapter(tool, "unmodeled cargo test", &stripped),
                wave_output_route::output_adapter(tool, raw),
                "{} {tool}",
                row["raw"]
            );
            checked += 1;
        }
    }
    assert_eq!(
        checked,
        manifest["captures"].as_array().expect("captures").len() * 2
    );
    println!("unclassified wave routes: {checked} checks, 0 differences");
}
