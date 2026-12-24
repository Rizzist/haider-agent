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
async fn generated_skill_pages_count_only_unmasked_original_characters() {
    // Build the expected stream from the input pieces, without using the
    // redactor, its ranges, the producer's slicing or its continuation text.
    let mut seed = 0x19730u64;
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((seed >> 32) as usize) % n
    };
    let secret = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijk";
    let marker = "[REDACTED:high_entropy]";
    let long = "界 ".repeat(1024);
    let literals = [
        "",
        "   ",
        "\t\u{2003}",
        "🌿é",
        "右",
        "[REDACTED:example]",
        marker,
        "[File preview truncated; sample]",
        "[haider:truncated tutorial]",
        "Read this",
        &long,
    ];
    let mut outcomes = [0; 2];
    for case in 0..512 {
        let line_count = 1 + pick(7);
        let mut original = String::new();
        let mut lines = vec![];
        for line in 0..line_count {
            let row_start = original.len();
            let mut cells = vec![];
            for _ in 0..1 + pick(4) {
                let hidden = pick(4) == 0;
                let piece = if hidden {
                    secret
                } else {
                    literals[pick(literals.len())]
                };
                original.push_str(piece);
                let rendered = if hidden { marker } else { piece };
                cells.extend(rendered.chars().map(|c| (c, !hidden && !c.is_whitespace())));
                original.push(' ');
                cells.push((' ', false));
            }
            // A standalone base64-shaped value also masks the padding
            // around it. Each uncovered run is a separate replacement.
            let raw = &original[row_start..];
            if raw.trim_matches([' ', '\t']) == secret {
                let count =
                    1 + usize::from(!raw.starts_with(secret)) + usize::from(!raw.ends_with(secret));
                cells = marker.repeat(count).chars().map(|ch| (ch, false)).collect();
            }
            if line + 1 != line_count || pick(2) == 0 {
                original.push('\n');
                cells.push(('\n', false));
            }
            lines.push(cells);
        }
        let offset = 1 + pick(line_count + 1);
        let limit = 1 + pick(5);
        let column = match pick(4) {
            0 => 1,
            1 => 1 + pick(lines.get(offset - 1).map_or(1, |row| row.len() + 3)),
            _ => 1 + pick(32),
        };
        let budget = if pick(5) == 0 { pick(8192) } else { pick(73) };
        let mut left = budget;
        let mut visible = false;
        let mut expected = String::new();
        'page: for (i, row) in lines.iter().enumerate().skip(offset - 1).take(limit) {
            let label = format!("{}: ", i + 1);
            let skip = if i + 1 == offset { column - 1 } else { 0 };
            let first = row.get(skip).map_or(0, |(ch, _)| ch.len_utf8());
            if left < label.len() + first {
                break;
            }
            left -= label.len();
            expected.push_str(&label);
            for &(ch, source) in row.iter().skip(skip) {
                if left < ch.len_utf8() {
                    break 'page;
                }
                left -= ch.len_utf8();
                visible |= source;
                expected.push(ch);
            }
        }
        let result = bounded_file_read(
            original,
            &FsRead::new("skills/random/SKILL.md")
                .with_line_range(Some(offset), Some(limit))
                .with_column(Some(column)),
            ResultBounds {
                max_preview_bytes: budget,
            },
            &mut Capture::default(),
        )
        .await
        .expect("page");
        let body = result
            .payload_text()
            .split_once("\n[File preview truncated; continue with fs_read(")
            .map_or(result.payload_text(), |(text, _)| text);
        assert_eq!(
            body, expected,
            "case {case}, {offset}/{limit}/{column}/{budget}"
        );
        assert!(!result.preview.contains(secret));
        let wire = serde_json::to_value(result).expect("wire");
        assert_eq!(
            wire["visible_file_content"], visible,
            "case {case}, {offset}/{limit}/{column}/{budget}"
        );
        outcomes[usize::from(visible)] += 1;
    }
    let [masked_or_blank, visible] = outcomes;
    assert!(masked_or_blank > 100 && visible > 100, "{outcomes:?}");
}
