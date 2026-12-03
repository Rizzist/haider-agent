#![allow(clippy::expect_used)]

#[path = "support/compact_view.rs"]
mod compact_view;

use base64::Engine as _;
use haider_protocol::item::OutputStream;
use haider_tools::{
    ProcessOutputChunk, estimated_text_tokens, redact_process_output, reduce_command_output,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Deserialize)]
struct Entry {
    file: String,
    kind: String,
    command: String,
    failed: bool,
    exit_code: i32,
    source: String,
    notes: String,
    marks: Vec<Mark>,
}

#[derive(Deserialize)]
struct Mark {
    kind: String,
    line: String,
    #[serde(rename = "class")]
    class_name: String,
}

fn corpus() -> Vec<Entry> {
    serde_json::from_str(include_str!("fixtures/output_corpus/manifest.json"))
        .expect("valid corpus manifest")
}

fn redacted(input: &str) -> String {
    let chunks = input
        .as_bytes()
        .chunks(haider_tools::PROCESS_OUTPUT_CHUNK_BYTES)
        .map(|chunk| ProcessOutputChunk {
            stream: OutputStream::Stdout,
            chunk_b64: base64::engine::general_purpose::STANDARD.encode(chunk),
        })
        .collect::<Vec<_>>();
    redact_process_output(&chunks).expect("corpus output redacts")
}

fn contains_line(output: &str, needle: &str) -> bool {
    output.lines().any(|line| {
        line.trim_end() == needle.trim_end()
            || line.strip_prefix(' ').is_some_and(|literal| literal.trim_end() == needle.trim_end())
    }) || (output.starts_with("rust:") && compact_view::decode(output).iter().any(|field| {
        matches!(field, compact_view::Field::Literal(value) if value.lines().any(|line| line.trim_end() == needle.trim_end()))
    }))
}

#[test]
fn corpus_hygiene() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/output_corpus");
    let manifest_text =
        std::fs::read_to_string(root.join("manifest.json")).expect("corpus manifest");
    let email = regex::Regex::new(r"(?i)[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}")
        .expect("email hygiene pattern");
    assert!(
        !email.is_match(&manifest_text),
        "manifest contains an email"
    );
    let api_key = regex::Regex::new(r"sk-[A-Za-z0-9_-]{16,}").expect("API-key hygiene pattern");
    assert!(
        !api_key.is_match(&manifest_text),
        "manifest contains an API key"
    );
    for forbidden in ["/Users/", "rizzist", "@digitalagency", "ghp_"] {
        assert!(
            !manifest_text.contains(forbidden),
            "manifest contains {forbidden}"
        );
    }
    let entries = corpus();
    assert!((40..=70).contains(&entries.len()));
    assert!(
        entries
            .iter()
            .filter(|e| !e.source.starts_with("generated:"))
            .count()
            >= 35
    );
    let mut bytes = manifest_text.len()
        + std::fs::metadata(root.join(".gitattributes"))
            .expect("corpus whitespace attributes")
            .len() as usize;
    for entry in &entries {
        let body = std::fs::read_to_string(root.join(&entry.file)).expect("corpus file");
        bytes += body.len();
        assert!(body.len() <= 256 * 1024, "{} too large", entry.file);
        let lower = body.to_ascii_lowercase();
        for forbidden in [
            "/users/",
            "/private/tmp/",
            "/private/var/folders/",
            "rizzist",
            "@digitalagency",
            "-----begin private key-----",
            "-----begin openssh private key-----",
            "ghp_",
            "github_pat_",
            "xoxb-",
            "akia",
        ] {
            assert!(
                !lower.contains(forbidden),
                "{} contains {forbidden}",
                entry.file
            );
        }
        assert!(!email.is_match(&body), "{} contains an email", entry.file);
        assert!(
            !lower
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .any(|word| word.starts_with("sk-") && word.len() >= 12),
            "{} contains an API-key shape",
            entry.file
        );
        assert!(!entry.command.is_empty() && !entry.notes.is_empty());
        assert_eq!(entry.failed, entry.exit_code != 0);
    }
    assert!(bytes <= 3 * 1024 * 1024, "corpus exceeds 3 MiB");
}

#[test]
fn rust_output_corpus_recall_and_reduction() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/output_corpus");
    let mut totals: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    let mut missing = Vec::new();
    let mut real_raw = 0;
    let mut real_reduced = 0;
    println!(
        "file\tkind\traw_tokens\treduced_tokens\treduction_pct\tmust_recall\tadapter\tduplicate_blocks"
    );
    for entry in corpus() {
        let input = std::fs::read_to_string(root.join(&entry.file)).expect("corpus file");
        let safe = redacted(&input);
        let first = reduce_command_output(
            "process_exec",
            &entry.command,
            &safe,
            entry.failed,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        let second = reduce_command_output(
            "process_exec",
            &entry.command,
            &safe,
            entry.failed,
            haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES,
        );
        assert_eq!(first, second, "{} is nondeterministic", entry.file);
        let mut must = 0;
        let mut retained = 0;
        let warning_blocks = entry
            .marks
            .iter()
            .filter(|mark| mark.class_name == "warn" && mark.kind == "headline")
            .count();
        for mark in &entry.marks {
            assert!(
                contains_line(&safe, &mark.line),
                "{}: source lacks {:?} mark {:?}",
                entry.file,
                mark.kind,
                mark.line
            );
            assert!(matches!(mark.class_name.as_str(), "must" | "warn"));
            if mark.class_name == "must" {
                must += 1;
                if contains_line(&first.text, &mark.line) {
                    retained += 1;
                } else {
                    missing.push(format!("{} {:?}: {:?}", entry.file, mark.kind, mark.line));
                }
            } else if !contains_line(&first.text, &mark.line)
                && !first.text.lines().any(|line| {
                    line.starts_with("rust:")
                        && line
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .windows(2)
                            .any(|words| {
                                words[0].parse::<usize>().ok() == Some(warning_blocks)
                                    && words[1].starts_with("warning")
                            })
                })
            {
                missing.push(format!("{} uncovered warning: {:?}", entry.file, mark.line));
            }
        }
        let raw = estimated_text_tokens(&safe);
        let reduced = estimated_text_tokens(&first.text);
        let aggregate = totals.entry(entry.kind.clone()).or_default();
        aggregate.0 += raw;
        aggregate.1 += reduced;
        aggregate.2 += must;
        aggregate.3 += retained;
        if !entry.source.starts_with("generated:") {
            real_raw += raw;
            real_reduced += reduced;
        }
        let duplicate_blocks = first
            .text
            .lines()
            .find(|line| line.contains("identical duplicate blocks removed"))
            .and_then(|line| line.split("identical duplicate blocks removed").next())
            .and_then(|prefix| prefix.split_whitespace().last())
            .and_then(|number| number.parse::<usize>().ok())
            .unwrap_or(0);
        println!(
            "{}\t{}\t{}\t{}\t{:.1}\t{}/{}\t{:?}\t{}",
            entry.file,
            entry.kind,
            raw,
            reduced,
            100.0 * (1.0 - reduced as f64 / raw.max(1) as f64),
            retained,
            must,
            first.adapter,
            duplicate_blocks
        );
    }
    println!("kind\traw_tokens\treduced_tokens\treduction_pct\tmust_recall");
    for (kind, (raw, reduced, must, retained)) in totals {
        println!(
            "{kind}\t{raw}\t{reduced}\t{:.1}\t{retained}/{must}",
            100.0 * (1.0 - reduced as f64 / raw.max(1) as f64)
        );
    }
    println!(
        "real_total\t{real_raw}\t{real_reduced}\t{:.1}",
        100.0 * (1.0 - real_reduced as f64 / real_raw.max(1) as f64)
    );
    assert!(
        missing.is_empty(),
        "{} missing marks:\n{}",
        missing.len(),
        missing.join("\n")
    );
    assert!(
        real_reduced * 100 <= real_raw * 15,
        "real-log reduction is below 85%"
    );
}
