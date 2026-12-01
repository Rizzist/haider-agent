use serde_json::Value;

/// Independent source arithmetic at the final text boundary. Test captures
/// use unique nonempty source lines; generated labels contribute no bytes.
pub fn assert_source_counts(raw: &str, view: &str) {
    let entries = view
        .match_indices("\n{\"haider_elision_v1\":")
        .filter_map(|(start, _)| {
            let end = view[start + 1..].find('\n')? + start + 1;
            let value: Value = serde_json::from_str(&view[start + 1..end]).ok()?;
            Some((start, end + 1, value["haider_elision_v1"].clone()))
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        let source_view = view
            .strip_prefix("[stdout]\n")
            .or_else(|| view.strip_prefix("[stderr]\n"))
            .unwrap_or(view)
            .replace("\n[stdout]\n", "")
            .replace("\n[stderr]\n", "");
        assert!(
            view.contains(raw) || source_view.contains(raw),
            "a changed source requires a disclosure"
        );
        return;
    }
    assert_eq!(entries.len(), 1, "one source disclosure: {view}");
    let (start, end, marker) = &entries[0];
    assert_eq!(marker["omitted_bytes_exact"], true, "exact bytes: {marker}");
    assert_eq!(marker["omitted_lines_exact"], true, "exact lines: {marker}");
    let head = marker["retained_head_bytes"].as_u64().expect("head") as usize;
    let tail = marker["retained_tail_bytes"].as_u64().expect("tail") as usize;
    let selected_head = &view[start - head..*start];
    let selected_tail = &view[*end..end + tail];
    let literal_head = if raw.contains(selected_head) {
        selected_head
    } else {
        selected_head
            .strip_prefix("[stdout]\n")
            .or_else(|| selected_head.strip_prefix("[stderr]\n"))
            .unwrap_or(selected_head)
    };
    let head = literal_head.len();
    let (retained_bytes, retained_lines) =
        if raw.contains(literal_head) && raw.contains(selected_tail) && head + tail <= raw.len() {
            let source_head = raw.find(literal_head).expect("source head");
            let source_tail = raw.rfind(selected_tail).expect("source tail");
            assert!(
                source_head + head <= source_tail,
                "distinct source fragments"
            );
            let mut offset = 0;
            let lines = raw
                .split_inclusive('\n')
                .filter(|line| {
                    let retained = offset < source_head + head && offset + line.len() > source_head
                        || offset < source_tail + tail && offset + line.len() > source_tail;
                    offset += line.len();
                    retained
                })
                .count();
            (head + tail, lines)
        } else {
            fn without_ansi(text: &str) -> String {
                let mut result = String::new();
                let mut characters = text.chars().peekable();
                while let Some(character) = characters.next() {
                    if character != '\x1b' {
                        result.push(character);
                        continue;
                    }
                    match characters.next() {
                        Some('[') => {
                            for code in characters.by_ref() {
                                if ('@'..='~').contains(&code) {
                                    break;
                                }
                            }
                        }
                        Some(']') => {
                            while let Some(code) = characters.next() {
                                if code == '\x07'
                                    || code == '\x1b' && characters.next_if_eq(&'\\').is_some()
                                {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                result
            }
            let rows = raw.split_inclusive('\n').collect::<Vec<_>>();
            let normalized = rows.iter().map(|row| without_ansi(row)).collect::<Vec<_>>();
            let mut starts = Vec::new();
            let mut offset = 0;
            for row in &rows {
                starts.push(offset);
                offset += row.len();
            }
            let mut used = std::collections::HashSet::new();
            let mut intervals = Vec::new();
            for (part, prefix) in [(selected_head, true), (selected_tail, false)] {
                let pieces = part.split_inclusive('\n').collect::<Vec<_>>();
                for (index, piece) in pieces.iter().enumerate() {
                    let body = piece
                        .strip_suffix('\n')
                        .unwrap_or(piece)
                        .trim_end_matches('\r');
                    let repeated = body.split_once(" [repeated ").map(|(body, _)| body);
                    let before_gap = pieces.get(index + 1).is_some_and(|line| {
                        line.trim() == "[... output omitted; page with task_output ...]"
                    });
                    let after_gap = index > 0
                        && pieces[index - 1].trim()
                            == "[... output omitted; page with task_output ...]";
                    let excerpt = [
                        " [... failure body shortened ...] ",
                        " [... diagnostic line shortened ...] ",
                    ]
                    .iter()
                    .find_map(|marker| body.split_once(marker));
                    let mut matched = None;
                    for (n, row) in rows.iter().enumerate() {
                        let original = row.strip_suffix('\n').unwrap_or(row).trim_end_matches('\r');
                        let canonical = normalized[n]
                            .strip_suffix('\n')
                            .unwrap_or(&normalized[n])
                            .trim_end_matches('\r');
                        let source = if body == original || repeated == Some(original) {
                            original
                        } else {
                            canonical
                        };
                        let fragments = if body == source || repeated == Some(source) {
                            Some(vec![0..source.len()])
                        } else if let Some((head, tail)) = excerpt {
                            (source.len() >= head.len() + tail.len()
                                && source.starts_with(head)
                                && source.ends_with(tail))
                            .then(|| vec![0..head.len(), source.len() - tail.len()..source.len()])
                        } else if !body.is_empty()
                            && (before_gap || prefix && index + 1 == pieces.len())
                            && source.starts_with(body)
                        {
                            Some(vec![0..body.len()])
                        } else if !body.is_empty()
                            && (after_gap || !prefix && index == 0)
                            && source.ends_with(body)
                        {
                            Some(vec![source.len() - body.len()..source.len()])
                        } else {
                            None
                        };
                        if let Some(fragments) = fragments {
                            // Prefer distinct copies when an original row repeats.
                            if !used.contains(&n) || matched.is_none() {
                                matched = Some((n, fragments));
                                if !used.contains(&n) {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some((n, fragments)) = matched {
                        used.insert(n);
                        for fragment in fragments {
                            intervals.push(starts[n] + fragment.start..starts[n] + fragment.end);
                        }
                        if piece.ends_with("\r\n") && rows[n].ends_with("\r\n") {
                            intervals
                                .push(starts[n] + rows[n].len() - 2..starts[n] + rows[n].len() - 1);
                        }
                        if piece.ends_with('\n') && rows[n].ends_with('\n') && !before_gap {
                            intervals
                                .push(starts[n] + rows[n].len() - 1..starts[n] + rows[n].len());
                        }
                    }
                }
            }
            intervals.sort_by_key(|range| range.start);
            let mut bytes = 0;
            let mut end = 0;
            for range in intervals {
                bytes += range.end.saturating_sub(end.max(range.start));
                end = end.max(range.end);
            }
            (bytes, used.len())
        };
    assert_eq!(
        marker["omitted_bytes"].as_u64(),
        Some((raw.len() - retained_bytes) as u64),
        "original source minus retained source bytes: {marker}"
    );
    assert_eq!(
        marker["omitted_lines"].as_u64(),
        Some((raw.split_inclusive('\n').count() - retained_lines) as u64),
        "original source minus retained source lines: {marker}"
    );
}

#[allow(dead_code)]
pub fn samples() -> Vec<(haider_tools::OutputAdapter, String)> {
    let rows = (0..1800)
        .map(|i| {
            format!(
                "ordinary row {i:04} with original source details {}\n",
                "data ".repeat(8)
            )
        })
        .collect::<String>();
    vec![
        (haider_tools::OutputAdapter::Generic, rows),
        (haider_tools::OutputAdapter::Generic, "ordinary source value ".repeat(6000) + "\n"),
        (haider_tools::OutputAdapter::Generic, (0..20).map(|i| format!("row {i:02} {}\n", "\t".repeat(2200))).collect()),
        (haider_tools::OutputAdapter::RustCompiler, (0..1800).map(|i| format!("error[E0308]: mismatch {i}\n --> src/value_{i}.rs:1:1\n   | ^^^ source {i}\n\n")).collect()),
        (haider_tools::OutputAdapter::Test, "running 3000 tests\n".to_owned() + &(0..3000).map(|i| format!("test value_{i} ... ok\n")).collect::<String>() + "test result: ok. 3000 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"),
        (haider_tools::OutputAdapter::GithubJson, serde_json::to_string(&(0..500).map(|i| serde_json::json!({"title":format!("title {i}"),"url":format!("https://example.invalid/{i}"),"body":"details".repeat(80)})).collect::<Vec<_>>()).expect("json") + "\n"),
        (haider_tools::OutputAdapter::Git, "diff --git a/file b/file\n".to_owned() + &(0..4000).map(|i| format!("+source addition {i}\n")).collect::<String>()),
        (haider_tools::OutputAdapter::PackageManager, (0..3000).map(|i| format!("Downloading package-{i} 1.0.0\n")).collect()),
        (haider_tools::OutputAdapter::StackTrace, "Caused by: original failure\n".to_owned() + &(0..2000).map(|i| format!("    at package.frame_{i}(source.rs:{i})\n")).collect::<String>()),
        (haider_tools::OutputAdapter::Directory, (0..4000).map(|i| format!("src/generated/value_{i}.rs\n")).collect()),
    ]
}
