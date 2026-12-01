//! Source accounting belongs to the selected source, never to a rendered marker.
use haider_protocol::context::{ElidedText, OutputSavings, provider_request_text_projection_bytes};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// One verbatim fragment of a source line in a generated presentation.
#[derive(Clone, Debug)]
pub struct OutputSourceSpan {
    pub range: Range<usize>,
    pub line: usize,
    /// Stable byte identities within this source selection, used to avoid
    /// counting a source fragment twice when a presentation repeats it.
    pub origin: Range<usize>,
}

/// Counts and provenance for a presentation. Generated labels and summaries
/// have no spans. Line numbers identify original lines, including partial ones.
#[derive(Clone, Debug)]
pub struct OutputSource {
    pub bytes: usize,
    pub lines: usize,
    pub spans: Vec<OutputSourceSpan>,
    pub exact: bool,
}

impl OutputSource {
    /// Match complete renderer-selected lines to distinct original lines.
    /// Normalized CRLF/ANSI bytes are omitted; generated summaries do not
    /// count as retained source. This does not parse or trust printed markers.
    #[must_use]
    pub fn selected_lines(source: &str, selected: &str) -> Self {
        struct Line<'a> {
            body: std::borrow::Cow<'a, str>,
            start: usize,
            newline: bool,
            carriage: bool,
        }
        let mut exact = true;
        if source.as_bytes().contains(&0x1b) {
            exact = crate::shell::strip_ansi(source)
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                == source.bytes().filter(|&b| b == b'\n').count();
        }
        let mut offset = 0;
        let rows = source
            .split_inclusive('\n')
            .map(|text| {
                let raw = text.strip_suffix('\n').unwrap_or(text);
                let carriage = raw.ends_with('\r');
                let raw = if carriage { &raw[..raw.len() - 1] } else { raw };
                let body = if raw.as_bytes().contains(&0x1b) {
                    std::borrow::Cow::Owned(crate::shell::strip_ansi(raw))
                } else {
                    std::borrow::Cow::Borrowed(raw)
                };
                if raw.as_bytes().contains(&0x1b) {
                    let mut original = raw.chars();
                    exact &= body
                        .chars()
                        .all(|wanted| original.by_ref().any(|character| character == wanted));
                }
                let row = Line {
                    body,
                    start: offset,
                    newline: text.ends_with('\n'),
                    carriage,
                };
                offset += text.len();
                row
            })
            .collect::<Vec<_>>();
        let mut by_body = HashMap::<&str, Vec<usize>>::new();
        for (n, row) in rows.iter().enumerate() {
            by_body.entry(&row.body).or_default().push(n);
        }
        let mut spans = Vec::new();
        let mut visits = HashMap::<&str, usize>::new();
        let mut touched = HashSet::new();
        let mut offset = 0;
        let selected_rows = selected.split_inclusive('\n').collect::<Vec<_>>();
        let boundary =
            |text: &str| text.trim() == "[... output omitted; page with task_output ...]";
        for (n, text) in selected_rows.iter().enumerate() {
            let displayed = text.strip_suffix('\n').unwrap_or(text);
            let body = displayed.strip_suffix('\r').unwrap_or(displayed);
            let before_cut = selected_rows.get(n + 1).is_some_and(|text| boundary(text));
            let after_cut = n > 0 && boundary(selected_rows[n - 1]);
            let key = if by_body.contains_key(body) {
                body
            } else {
                body.rsplit_once(" [repeated ")
                    .filter(|(_, count)| {
                        count.strip_suffix("×]").is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                        })
                    })
                    .map_or(body, |(source, _)| source)
            };
            let mut chosen = None;
            let mut pieces = Vec::<(Range<usize>, Range<usize>)>::new();
            if let Some(indices) = by_body.get(key) {
                let visit = visits.entry(key).or_default();
                while *visit < indices.len() && touched.contains(&indices[*visit]) {
                    *visit += 1;
                }
                let row = indices.get(*visit).copied().unwrap_or(indices[0]);
                *visit = visit.saturating_add(1);
                chosen = Some(row);
                pieces.push((0..key.len(), 0..key.len()));
            } else if let Some((head, tail, marker)) = [
                " [... failure body shortened ...] ",
                " [... diagnostic line shortened ...] ",
            ]
            .iter()
            .find_map(|marker| {
                body.split_once(marker)
                    .map(|(head, tail)| (head, tail, *marker))
            }) {
                if !head.is_empty() || !tail.is_empty() {
                    let candidates = rows
                        .iter()
                        .enumerate()
                        .filter_map(|(n, row)| {
                            (row.body.len() >= head.len() + tail.len()
                                && row.body.starts_with(head)
                                && row.body.ends_with(tail))
                            .then_some(n)
                        })
                        .collect::<Vec<_>>();
                    chosen = candidates
                        .iter()
                        .copied()
                        .find(|row| !touched.contains(row))
                        .or_else(|| candidates.first().copied());
                    if let Some(row) = chosen {
                        pieces.push((0..head.len(), 0..head.len()));
                        pieces.push((
                            head.len() + marker.len()..body.len(),
                            rows[row].body.len() - tail.len()..rows[row].body.len(),
                        ));
                    }
                }
            } else if !body.is_empty() && (before_cut || after_cut) {
                let candidates = rows
                    .iter()
                    .enumerate()
                    .filter_map(|(n, row)| {
                        (if before_cut {
                            row.body.starts_with(body)
                        } else {
                            row.body.ends_with(body)
                        })
                        .then_some(n)
                    })
                    .collect::<Vec<_>>();
                chosen = candidates
                    .iter()
                    .copied()
                    .find(|row| !touched.contains(row))
                    .or_else(|| candidates.first().copied());
                if let Some(row) = chosen {
                    let start = if before_cut {
                        0
                    } else {
                        rows[row].body.len() - body.len()
                    };
                    pieces.push((0..body.len(), start..start + body.len()));
                }
            }
            if let Some(row) = chosen {
                let before = spans.len();
                for (display, original) in pieces {
                    if !display.is_empty() {
                        spans.push(OutputSourceSpan {
                            range: offset + display.start..offset + display.end,
                            line: row,
                            origin: rows[row].start + original.start
                                ..rows[row].start + original.end,
                        });
                    }
                }
                let body_end = rows[row].start + rows[row].body.len();
                if rows[row].carriage && text.ends_with("\r\n") {
                    spans.push(OutputSourceSpan {
                        range: offset + text.len() - 2..offset + text.len() - 1,
                        line: row,
                        origin: body_end..body_end + 1,
                    });
                }
                // The separator immediately before an internal disclosure is
                // generated. It cannot become an original source newline.
                if rows[row].newline && text.ends_with('\n') && !before_cut {
                    let start = body_end + usize::from(rows[row].carriage);
                    spans.push(OutputSourceSpan {
                        range: offset + text.len() - 1..offset + text.len(),
                        line: row,
                        origin: start..start + 1,
                    });
                }
                if spans.len() > before {
                    touched.insert(row);
                }
            }
            offset += text.len();
        }
        Self {
            bytes: source.len(),
            lines: rows.len(),
            spans,
            exact,
        }
    }

    /// Carry source identities through a semantic selection of this view.
    /// Generated stream labels and summaries stay outside the source spans.
    #[must_use]
    pub fn reselect(&self, previous: &str, selected: &str) -> Self {
        let selection = Self::selected_lines(previous, selected);
        let mut spans = Vec::new();
        for fragment in selection.spans {
            for source in &self.spans {
                let start = fragment.origin.start.max(source.range.start);
                let end = fragment.origin.end.min(source.range.end);
                if start < end {
                    spans.push(OutputSourceSpan {
                        range: fragment.range.start + start - fragment.origin.start
                            ..fragment.range.start + end - fragment.origin.start,
                        origin: source.origin.start + start - source.range.start
                            ..source.origin.start + end - source.range.start,
                        line: source.line,
                    });
                }
            }
        }
        Self {
            bytes: self.bytes,
            lines: self.lines,
            spans,
            exact: self.exact && selection.exact && !previous.as_bytes().contains(&0x1b),
        }
    }

    /// Decode observed bytes while keeping replacement characters outside the
    /// source spans. A split UTF-8 character must never become retained bytes.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> (String, Self) {
        let mut text = String::new();
        let mut spans = Vec::new();
        let mut unread = bytes;
        let mut line = 0;
        while !unread.is_empty() {
            let (valid, invalid) = match std::str::from_utf8(unread) {
                Ok(_) => (unread.len(), 0),
                Err(error) => (
                    error.valid_up_to(),
                    error
                        .error_len()
                        .unwrap_or(unread.len() - error.valid_up_to()),
                ),
            };
            let prefix = String::from_utf8_lossy(&unread[..valid]);
            let mut original = bytes.len() - unread.len();
            for part in prefix.split_inclusive('\n') {
                let start = text.len();
                text.push_str(part);
                spans.push(OutputSourceSpan {
                    range: start..text.len(),
                    line,
                    origin: original..original + part.len(),
                });
                original += part.len();
                line += usize::from(part.ends_with('\n'));
            }
            if invalid > 0 {
                text.push('\u{fffd}');
            }
            unread = &unread[valid + invalid..];
        }
        let source = Self {
            bytes: bytes.len(),
            lines: bytes.iter().filter(|&&byte| byte == b'\n').count()
                + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n")),
            spans,
            exact: true,
        };
        (text, source)
    }

    /// All source bytes, with no normalization, are available for reselection.
    #[must_use]
    pub fn complete(source: &str) -> Self {
        let mut offset = 0;
        let spans = source
            .split_inclusive('\n')
            .enumerate()
            .map(|(line, text)| {
                let range = offset..offset + text.len();
                offset = range.end;
                OutputSourceSpan {
                    origin: range.clone(),
                    range,
                    line,
                }
            })
            .collect();
        Self {
            bytes: source.len(),
            lines: source.split_inclusive('\n').count(),
            spans,
            exact: true,
        }
    }

    /// Cap a selection using its source spans. Every candidate is rendered
    /// afresh, so a removed disclosure is never counted as retained source.
    #[must_use]
    pub fn cap(&self, selected: &str, max_bytes: usize, scope: &str, split: bool) -> ElidedText {
        let render = |limit: usize| {
            let mut marker_len = 0;
            let mut result = String::new();
            let mut savings = OutputSavings::from_provider_request_bytes(
                scope,
                provider_request_text_projection_bytes(selected),
                2,
                self.bytes,
                self.exact,
            );
            for _ in 0..32 {
                let budget = limit.saturating_sub(marker_len).min(selected.len());
                let mut head = if split || budget < selected.len() {
                    budget / 4
                } else {
                    budget
                };
                while head > 0 && !selected.is_char_boundary(head) {
                    head -= 1;
                }
                let mut tail = selected
                    .len()
                    .saturating_sub(budget.saturating_sub(head))
                    .max(head);
                while tail < selected.len() && !selected.is_char_boundary(tail) {
                    tail += 1;
                }
                let mut origins = Vec::new();
                let mut retained_lines = std::collections::HashSet::new();
                for span in &self.spans {
                    for keep in [0..head, tail..selected.len()] {
                        let start = span.range.start.max(keep.start);
                        let end = span.range.end.min(keep.end);
                        if start < end {
                            origins.push(
                                span.origin.start + start - span.range.start
                                    ..span.origin.start + end - span.range.start,
                            );
                            retained_lines.insert(span.line);
                        }
                    }
                }
                origins.sort_unstable_by_key(|range| range.start);
                let mut retained = 0usize;
                let mut end = 0;
                for range in origins {
                    retained += range.end.saturating_sub(range.start.max(end));
                    end = end.max(range.end);
                }
                savings.omitted_bytes = self.bytes.saturating_sub(retained) as u64;
                savings.retained_head_bytes = Some(head as u64);
                savings.retained_tail_bytes = Some((selected.len() - tail) as u64);
                let marker = format!(
                    "\n{}\n",
                    serde_json::json!({"haider_elision_v1": {
                        "scope": scope, "omitted_bytes": savings.omitted_bytes,
                        "omitted_bytes_exact": self.exact,
                        "omitted_lines": self.lines.saturating_sub(retained_lines.len()),
                        "omitted_lines_exact": self.exact,
                        "retained_head_bytes": head, "retained_tail_bytes": selected.len() - tail,
                    }})
                );
                result = format!("{}{}{}", &selected[..head], marker, &selected[tail..]);
                if marker.len() == marker_len {
                    break;
                }
                marker_len = marker.len();
            }
            savings.output_bytes = provider_request_text_projection_bytes(&result) as u64;
            let cost = OutputSavings::from_provider_request_bytes(
                scope,
                provider_request_text_projection_bytes(selected),
                savings.output_bytes as usize,
                savings.omitted_bytes as usize,
                self.exact,
            );
            savings.estimated_tokens_before = cost.estimated_tokens_before;
            savings.estimated_tokens_after = cost.estimated_tokens_after;
            savings.estimated_tokens_saved = cost.estimated_tokens_saved;
            savings.estimated_net_tokens_saved = cost.estimated_net_tokens_saved;
            ElidedText {
                text: result,
                savings,
            }
        };
        let full = render(max_bytes.saturating_sub(2));
        if provider_request_text_projection_bytes(&full.text) <= max_bytes {
            return full;
        }
        let mut best = render(0);
        if provider_request_text_projection_bytes(&best.text) > max_bytes {
            best.text.clear();
            return best;
        }
        let mut low = 0;
        let mut high = max_bytes.saturating_sub(2);
        while low < high {
            let limit = low + (high - low).div_ceil(2);
            let candidate = render(limit);
            if provider_request_text_projection_bytes(&candidate.text) <= max_bytes {
                low = limit;
                best = candidate;
            } else {
                high = limit - 1;
            }
        }
        best
    }
}

/// Old last-resort renderer cuts carry no source map. Re-select those rare
/// views from the original capture instead of treating the old marker as data.
pub(crate) fn has_generated_disclosure(source: &str, selected: &str) -> bool {
    if !selected.contains("rust_output_byte_cap") {
        return false;
    }
    selected.lines().any(|line| {
        line.starts_with("{\"haider_elision_v1\":")
            && line.contains("\"scope\":\"rust_output_byte_cap\"")
            && !source
                .lines()
                .any(|original| crate::shell::strip_ansi(original) == line)
    })
}
