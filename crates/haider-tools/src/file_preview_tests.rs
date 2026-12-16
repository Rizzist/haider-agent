#![allow(clippy::expect_used)]
use super::*;
use async_trait::async_trait;
use haider_protocol::ids::ArtifactRef;
use sha2::{Digest as _, Sha256};

#[derive(Default)]
struct Capture(Vec<Vec<u8>>);
#[async_trait]
impl CasSink for Capture {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        self.0.push(bytes.to_vec());
        Ok(ArtifactRef::new(blake3::hash(bytes).to_hex().to_string()))
    }
    async fn put_file(&mut self, path: &std::path::Path) -> ToolResult<ArtifactRef> {
        self.put(&std::fs::read(path).expect("read artifact")).await
    }
}

#[tokio::test]
async fn default_page_has_2000_numbered_lines_and_exact_continuation() {
    let text: String = (1..=2001).map(|i| format!("line {i}\n")).collect();
    let mut cas = Capture::default();
    let first = bounded_file_read(
        text.clone(),
        &FsRead::new("handoff.md"),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("first");
    assert!(first.preview.starts_with("1: line 1\n"));
    assert!(first.preview.contains("2000: line 2000\n"));
    assert!(!first.preview.contains("2001: line 2001"));
    assert!(first.preview.contains("\"offset\":2001"));
    assert!(!first.preview.contains("haider_elision_v1"));
    assert_eq!(cas.0, [text.as_bytes()]);
    let last = bounded_file_read(
        text,
        &FsRead::new("handoff.md").with_line_range(Some(2001), Some(2000)),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("last");
    assert_eq!(last.preview, "2001: line 2001\n");
    assert!(!last.truncated);
}

#[tokio::test]
async fn byte_pages_continue_a_long_utf8_line_without_losing_characters() {
    let text = "é".repeat(crate::ORCHESTRATION_PREVIEW_MAX_BYTES);
    let mut cas = Capture::default();
    let mut column = 1;
    let mut reconstructed = String::new();
    loop {
        let page = bounded_file_read(
            text.clone(),
            &FsRead::new("long.txt").with_column(Some(column)),
            ResultBounds::file_read(),
            &mut cas,
        )
        .await
        .expect("page");
        let line = page
            .preview
            .lines()
            .next()
            .expect("line")
            .strip_prefix("1: ")
            .expect("number");
        reconstructed.push_str(line);
        column += line.chars().count();
        if !page.truncated {
            break;
        }
        assert!(page.preview.contains(&format!("\"column\":{column}")));
        assert!(line.len() <= crate::ORCHESTRATION_PREVIEW_MAX_BYTES);
    }
    assert_eq!(reconstructed, text);
}

#[tokio::test]
async fn range_inside_pem_and_secret_inside_long_line_remain_redacted() {
    let mut cas = Capture::default();
    let input = "-----BEGIN\x20PRIVATE KEY-----\nAA==\n-----END PRIVATE KEY-----\n";
    let result = bounded_file_read(
        input.into(),
        &FsRead::new("handoff.md").with_line_range(Some(2), Some(1)),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("PEM range");
    assert!(result.preview.starts_with("2: [REDACTED:private_key]\n"));
    assert!(!result.preview.contains("AA=="));
    let input = format!("{}sk-abcdefghijklmnopQRSTUV tail", " ".repeat(65_530));
    let first = bounded_file_read(
        input.clone(),
        &FsRead::new("long.txt"),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("first");
    let next = bounded_file_read(
        input,
        &FsRead::new("long.txt").with_column(Some(65_534)),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("next");
    assert!(!first.preview.contains("sk-"));
    assert!(!next.preview.contains("abcdefghijklmnop"));
}

#[tokio::test]
async fn byte_continuation_preserves_the_end_of_an_explicit_line_range() {
    let text = "first\nsecond\nthird\nfourth\n";
    let mut cas = Capture::default();
    let page = bounded_file_read(
        text.into(),
        &FsRead::new("range.txt").with_line_range(Some(1), Some(3)),
        ResultBounds {
            max_preview_bytes: 15,
        },
        &mut cas,
    )
    .await
    .expect("page");
    assert!(page.preview.starts_with("1: first\n2: sec"));
    assert!(page.preview.contains("\"limit\":2"));
    assert!(page.preview.contains("\"offset\":2"));
    assert!(page.preview.contains("\"column\":4"));
    let rest = bounded_file_read(
        text.into(),
        &FsRead::new("range.txt")
            .with_line_range(Some(2), Some(2))
            .with_column(Some(4)),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("rest");
    assert_eq!(rest.preview, "2: ond\n3: third\n");
    assert!(!rest.truncated);
}

#[tokio::test]
async fn redaction_outside_the_requested_range_does_not_mark_it_incomplete() {
    let mut cas = Capture::default();
    let result = bounded_file_read(
        "plain\nsk-abcdefghijklmnopQRSTUV\n".into(),
        &FsRead::new("range.txt").with_line_range(Some(1), Some(1)),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("complete range");
    assert_eq!(result.preview, "1: plain\n");
    assert!(!result.truncated);
    assert!(result.truncation.is_none());
    assert!(result.artifact.is_none());
}

#[tokio::test]
async fn redacted_preview_provenance_cannot_test_equal_length_password_guesses() {
    let original = "password=violet-sunrise\n";
    let safe = "password=[REDACTED:password]\n";
    let mut cas = Capture::default();
    let result = bounded_file_read(
        original.into(),
        &FsRead::new("oracle.txt"),
        ResultBounds::file_read(),
        &mut cas,
    )
    .await
    .expect("redacted preview");
    let marker = result.truncation.expect("provenance");
    assert_eq!(marker.original_bytes, safe.len() as u64);
    assert_eq!(marker.sha256, format!("{:x}", Sha256::digest(safe)));
    for guess in [
        "violet-sunrise",
        "violet-morning",
        "cobalt-sunrise",
        "silver-evening",
    ] {
        assert_ne!(
            marker.sha256,
            format!("{:x}", Sha256::digest(format!("password={guess}\n")))
        );
    }
    assert!(!result.preview.contains("violet-sunrise"));

    let paged = bounded_file_read(
        format!("{original}next line\n"),
        &FsRead::new("oracle.txt"),
        ResultBounds {
            max_preview_bytes: 12,
        },
        &mut cas,
    )
    .await
    .expect("paged redacted preview");
    assert!(paged.artifact.is_some());
    assert_eq!(
        cas.0.last().expect("safe artifact"),
        b"password=[REDACTED:password]\nnext line\n"
    );
}

#[tokio::test]
async fn password_redaction_precedes_file_line_and_column_paging() {
    let mut cas = Capture::default();
    let text = concat!(
        "https://owner:fixturepass@example.test/repo\n",
        "postgres://owner:p%40ssw0rd@db.test/app\n",
        "password=\"abc\\\"SYNTHETICTAIL987\"\n",
        "password='abc\\'SYNTHETICTAIL987'\n",
        "password=\"abc\\\\SYNTHETICTAIL987\"\n",
        "password='abc\\\\SYNTHETICTAIL987'\n",
        "thread-01a0e893-52bc-7def-89ab-0123456789cd\n",
    );
    let expected = concat!(
        "https://owner:[REDACTED:password]@example.test/repo\n",
        "postgres://owner:[REDACTED:password]@db.test/app\n",
        "password=[REDACTED:password]\n",
        "password=[REDACTED:password]\n",
        "password=[REDACTED:password]\n",
        "password=[REDACTED:password]\n",
        "thread-01a0e893-52bc-7def-89ab-0123456789cd\n",
    );
    for (line, expected_line) in expected.split_inclusive('\n').enumerate() {
        for column in [1, 14, 20] {
            let page = bounded_file_read(
                text.into(),
                &FsRead::new("mixed.txt")
                    .with_line_range(Some(line + 1), Some(1))
                    .with_column(Some(column)),
                ResultBounds::file_read(),
                &mut cas,
            )
            .await
            .expect("page");
            let expected_content = format!("{}: {}", line + 1, &expected_line[column - 1..]);
            assert!(
                page.preview.starts_with(&expected_content),
                "{}",
                page.preview
            );
            for secret in ["fixturepass", "p%40ssw0rd", "SYNTHETICTAIL987"] {
                assert!(!page.preview.contains(secret));
            }
        }
    }
}

#[tokio::test]
async fn multiline_password_redaction_precedes_tail_only_line_and_column_pages() {
    let mut cas = Capture::default();
    for quote in ['\'', '"'] {
        for newline in ["\n", "\r\n", "\\\n", "\\\r\n"] {
            let input = format!(
                "public\npassword={quote}abc{newline}SYNTHETICTAIL987{quote} after\nlast\n"
            );
            for column in [1, 3, 20, 24] {
                let page = bounded_file_read(
                    input.clone(),
                    &FsRead::new("multiline.txt")
                        .with_line_range(Some(3), Some(1))
                        .with_column(Some(column)),
                    ResultBounds::file_read(),
                    &mut cas,
                )
                .await
                .expect("tail page");
                let line = "[REDACTED:password] after\n";
                assert!(
                    page.preview
                        .starts_with(&format!("3: {}", &line[column - 1..]))
                );
                assert!(!page.preview.contains("SYNTHETICTAIL987"));
                assert!(page.truncated);
            }
            let page = bounded_file_read(
                input,
                &FsRead::new("multiline.txt").with_line_range(Some(4), Some(1)),
                ResultBounds::file_read(),
                &mut cas,
            )
            .await
            .expect("public page");
            assert_eq!(page.preview, "4: last\n");
            assert!(!page.truncated);
        }
    }
}

#[tokio::test]
async fn continuation_uses_requested_spelling_and_masks_only_that_spelling() {
    let resolved = FsRead::new("/work/password=synthetic-target/many.txt");
    let text = "row 1\nrow 2\n";
    for alias in [
        "public-alias",
        "./équipe notes/alias \"one\"",
        "plain/../alias",
    ] {
        let page = bounded_file_read_with_coverage(
            text.into(),
            &resolved,
            Path::new(alias),
            ResultBounds {
                max_preview_bytes: 9,
            },
            &mut Capture::default(),
        )
        .await
        .expect("first page");
        let hint = page
            .result
            .preview
            .split("continue with fs_read(")
            .nth(1)
            .expect("executable hint")
            .split(")]\n")
            .next()
            .expect("args");
        let args: serde_json::Value = serde_json::from_str(hint).expect("literal JSON");
        assert_eq!(args["path"], alias);
        assert!(!page.result.preview.contains("synthetic-target"));
        let next = bounded_file_read_with_coverage(
            text.into(),
            &resolved
                .clone()
                .with_line_range(
                    Some(args["offset"].as_u64().expect("offset") as usize),
                    None,
                )
                .with_column(Some(args["column"].as_u64().expect("column") as usize)),
            Path::new(alias),
            ResultBounds::file_read(),
            &mut Capture::default(),
        )
        .await
        .expect("literal next page");
        assert_eq!(next.result.preview, "2: row 2\n");
    }
    let hint = read_continuation_hint(Path::new("certs/prod server.pem"), 12, 3, Some(8));
    assert_eq!(
        hint,
        "continue with the same path you used, offset 12, column 3, limit 8"
    );
    assert!(!hint.contains(crate::redact::SENSITIVE_PATH_MARKER));
}

#[test]
fn every_file_refusal_names_the_requested_spelling_and_keeps_other_paths() {
    use crate::{FsEditAnchorMismatch, PartialReadGap, PartialReadNeed, ToolError};
    let resolved = Path::new("/work/password=synthetic-target/many.txt");
    let alias = Path::new("./équipe notes/alias \"one\"");
    let gap = PartialReadGap {
        path: resolved.into(),
        need: PartialReadNeed::AnchorBeyondShown,
        unread_from_line: 12,
        unread_from_column: 3,
        total_lines: 30,
        shown_bytes: None,
        total_bytes: None,
    };
    let errors = [
        ToolError::UnreadFile {
            path: resolved.into(),
        },
        ToolError::StaleRead {
            path: resolved.into(),
            recorded_digest: "old".into(),
            current_digest: "new".into(),
        },
        ToolError::PartialRead(gap.clone()),
        ToolError::EditAnchor(FsEditAnchorMismatch {
            path: resolved.into(),
            matches: 0,
            replace_all: false,
            nearest_candidate: None,
        }),
        ToolError::AnchorInRedactedContent {
            path: resolved.into(),
            whole_file: false,
        },
    ];
    for error in errors {
        let visible = error
            .clone()
            .with_path_spelling(resolved, alias)
            .to_string();
        assert!(
            visible.contains(alias.to_str().expect("UTF-8")),
            "{visible}"
        );
        assert!(!visible.contains("synthetic-target"));
        assert_eq!(
            error
                .clone()
                .with_path_spelling(Path::new("another.txt"), alias),
            error
        );
        let applied =
            error
                .clone()
                .with_applied_effects(vec![haider_protocol::tool::ToolFileEffect {
                    name: "many.txt".into(),
                    path: "many.txt".into(),
                    absolute_path: "many.txt".into(),
                    kind: haider_protocol::tool::ToolFileEffectKind::Edit,
                    bytes: 1,
                    edit_spans: Vec::new(),
                }]);
        assert_eq!(
            applied.with_path_spelling(resolved, alias).to_string(),
            visible
        );
    }
    let mut masked = gap;
    masked.path = "certs/prod server.pem".into();
    let message = ToolError::PartialRead(masked).to_string();
    assert!(message.contains("continue with the same path you used, offset 12, column 3"));
    assert!(!message.contains("fs_read({"));
}
