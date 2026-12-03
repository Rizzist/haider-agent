#![allow(clippy::expect_used)]
use haider_tools::{OutputAdapter, reduce_command_output, task_completion_digest_for_command};
use base64::Engine as _;
use sha2::Digest as _;
#[path = "support/subset_wave.rs"]
mod subset_wave;
use subset_wave::wave_output_route;
#[test]
fn unclassified_compiler_views_retain_wave_diagnostics_around_test_output() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subset_r14");
    let ledger: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/subset_r14/unclassified-retention.json"
    ))
    .expect("controls");
    let mut checked = 0;
    for row in ledger["rows"].as_array().expect("rows") {
        let bytes = std::fs::read(root.join(row["raw"].as_str().expect("path"))).expect("capture");
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&bytes)),
            row["sha256"].as_str().expect("hash")
        );
        let raw = std::str::from_utf8(&bytes).expect("UTF-8");
        let command = row["command"].as_str().expect("command");
        let foreground = reduce_command_output("process_exec", command, raw, true, 65536);
        assert_eq!(
            foreground.adapter,
            wave_output_route::output_adapter("process_exec", raw)
        );
        let digest = task_completion_digest_for_command(command, &bytes, true)
            .expect("digest")
            .0;
        for (name, text) in [("foreground", foreground.text), ("digest", digest)] {
            for marker in row["required"][name].as_array().expect("wave markers") {
                let marker = marker.as_str().expect("marker");
                assert!(
                    row["wave"][name]
                        .as_str()
                        .expect("wave view")
                        .contains(marker)
                );
                assert!(
                    text.contains(marker),
                    "{} {name}: lost wave compiler identity {marker}: {text}",
                    row["raw"]
                );
            }
            assert!(
                !text.lines().any(|line| line.starts_with("rust:")),
                "inferred compiler summary: {text}"
            );
            assert!(
                !text.starts_with("cargo test:"),
                "inferred test totals: {text}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 12);

    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/output_corpus/manifest.json")).expect("corpus");
    for file in [
        "26-clippy-gate-windows_clippy.log",
        "35-clippy-gate-windows-client-clippy.log",
    ] {
        let row = corpus
            .as_array()
            .expect("corpus rows")
            .iter()
            .find(|row| row["file"].as_str() == Some(file))
            .expect("compiler capture");
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/output_corpus")
                .join(file),
        )
        .expect("compiler output");
        let chunks = raw
            .as_bytes()
            .chunks(haider_tools::PROCESS_OUTPUT_CHUNK_BYTES)
            .map(|chunk| haider_tools::ProcessOutputChunk {
                stream: haider_protocol::item::OutputStream::Stdout,
                chunk_b64: base64::engine::general_purpose::STANDARD.encode(chunk),
            })
            .collect::<Vec<_>>();
        let raw = haider_tools::redact_process_output(&chunks).expect("redacted compiler output");
        let command = row["command"].as_str().expect("recorded command");
        let view = reduce_command_output("process_exec", command, &raw, true, 65536);
        assert_eq!(
            view.adapter,
            wave_output_route::output_adapter("process_exec", &raw)
        );
        subset_wave::assert_wave(&raw);
        for marker in row["marks"].as_array().expect("compiler markers") {
            if marker["class"].as_str() == Some("must") {
                let marker = marker["line"].as_str().expect("marker text");
                assert!(
                    view.text.contains(marker),
                    "{file}: lost compiler context {marker}"
                );
            }
        }
        if file.starts_with("26-") {
            assert!(
                view.text.contains("same cause:"),
                "{file}: repeated causes must group"
            );
        } else {
            let first_diagnostic = raw.find("\nerror").expect("compiler diagnostic") + 1;
            assert!(
                view.text.starts_with(&raw[first_diagnostic..]),
                "{file}: singleton compiler context changed"
            );
        }
    }
}

#[test]
fn unclassified_fitting_compiler_context_keeps_progress_words_in_messages() {
    let context = concat!(
        "error[E0308]: compiler message\n",
        " --> src/lib.rs:1:1\n",
        "Checking is part of this compiler message\n",
        "Running an example is part of this compiler message\n",
        "help: retain this repair instruction\n",
        "error: could not compile `example` due to 1 previous error\n",
    );
    let raw = format!("{}{context}", "   Compiling dependency v1.0\n".repeat(120));
    let view = reduce_command_output(
        "process_exec",
        "haider-validate windows --phase clippy",
        &raw,
        true,
        65536,
    );
    assert_eq!(view.adapter, OutputAdapter::RustCompiler);
    assert!(
        view.text.starts_with(context),
        "compiler message data changed: {}",
        view.text
    );
    assert!(!view.text.contains("Compiling dependency"));
    assert!(!view.text.lines().any(|line| line.starts_with("rust:")));
}
