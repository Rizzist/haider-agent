#![allow(clippy::expect_used)]
#[path = "support/shell_output_routes.rs"]
mod shell_output_routes;
use sha2::Digest as _;
#[test]
fn astra_r16_captures_are_byte_preserved() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r16");
    let rows: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/subset_r16/capture-hashes.json"))
            .expect("hashes");
    assert_eq!(rows.as_array().expect("rows").len(), 420);
    for row in rows.as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["path"].as_str().expect("path"))).expect("fixture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
    }
}

#[test]
fn astra_r16_native_commands_use_wave_output_routes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut commands = 0;
    let mut views = 0;
    for (json, directory) in [
        (
            include_str!("fixtures/subset_r16/fresh-shell-commands.unix.json"),
            "fresh-shell",
        ),
        (
            include_str!("fixtures/subset_r16/fresh-shell-extra-commands.unix.json"),
            "fresh-shell-extra",
        ),
        (
            include_str!("fixtures/subset_r16/large-syntax-commands.unix.json"),
            "large-syntax",
        ),
    ] {
        let rows: serde_json::Value = serde_json::from_str(json).expect("commands");
        for row in rows.as_array().expect("rows") {
            let bytes = std::fs::read(root.join(format!(
                "subset_r16/{directory}/{}.unix.raw",
                row["name"].as_str().expect("name")
            )))
            .expect("capture");
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(&bytes)),
                row["sha256"].as_str().expect("hash")
            );
            views += shell_output_routes::capture(
                row["command"].as_str().expect("command"),
                std::str::from_utf8(&bytes).expect("UTF-8"),
                row["rc"].as_i64().expect("exit") != 0,
            );
            commands += 1;
        }
    }
    assert_eq!((commands, views), (209, 1672));
    println!("r16: {commands} commands / {views} views; 0 route differences or invented summaries");
}

#[test]
fn astra_r16_shell_matrix_uses_wave_output_routes() {
    let matrix: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r16/shell-matrix-results.unix.json"
    ))
    .expect("matrix");
    assert_eq!(matrix["rows"].as_array().expect("rows").len(), 114);
    for row in matrix["rows"].as_array().expect("rows") {
        shell_output_routes::command(row["command"].as_str().expect("command"));
    }
}
